use super::*;
use crate::firecracker::{WAKE_RESERVED_SLOTS, available_disk_mib, disk_mib};
use std::sync::mpsc;

fn hold(hook: &TestHook) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (entered, waiting) = mpsc::channel();
    let (release, proceed) = mpsc::channel();
    *hook.lock().unwrap() = Some(Box::new(move || {
        entered.send(()).unwrap();
        proceed.recv_timeout(Duration::from_secs(60)).unwrap();
    }));
    (waiting, release)
}

fn set_pool(profile: &mut Profile, target: u16) {
    let StartMode::Warm { pool_size, .. } = &mut profile.start else {
        unreachable!();
    };
    *pool_size = serde_json::from_value(json!(target)).unwrap();
}

fn pool_for(vmm: &Firecracker, profile: &Profile, target: usize) -> PoolProfile {
    PoolProfile {
        id: profile.id.clone(),
        slot: vmm.warm.prepare_profile(vmm, profile, false).unwrap(),
        target,
    }
}

fn idle(vmm: &Firecracker) -> HashSet<Uuid> {
    vmm.machines()
        .unwrap()
        .iter()
        .filter_map(|(&id, vm)| vm.evictable(id).then_some(id))
        .collect()
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn overlapping_creates_allow_refill_and_a_second_template() {
    let fixture = Fixture::from_env();
    let vmm = fixture.open_with_density(8);
    let (mut profile, initial) = profile_and_config(&vmm);
    profile.admission.max_per_node = 8_u32.try_into().unwrap();
    set_pool(&mut profile, 2);
    let config = profile_machine_config(&profile, initial.image);
    let pool = pool_for(&vmm, &profile, 2);
    assert!(matches!(
        refill_one(&vmm, &pool, false).unwrap(),
        Refill::Added
    ));
    let original = *idle(&vmm).iter().next().unwrap();
    let mut other = profile.clone();
    other.id = "agent-other".into();
    set_pool(&mut other, 1);
    let other_slot = vmm.warm.slot(&other.id).unwrap();
    let (waiting, release) = hold(&vmm.warm.before_clone_warmup);
    thread::scope(|scope| {
        let guest = scope.spawn(|| start(&vmm, &profile, &config));
        waiting.recv_timeout(Duration::from_secs(30)).unwrap();
        vmm.prepare_warm_profiles(&[profile.clone(), other])
            .unwrap();
        wait_for(|| {
            !other_slot.preparing.load(Ordering::Acquire)
                && pool.slot.cache.lock().unwrap().pool.len() == pool.target
        });
        let next = start(&vmm, &profile, &config);
        let next_jail = vmm.machine(next).unwrap().record.id;
        release.send(()).unwrap();
        let first = guest.join().unwrap();
        assert_eq!(vmm.machine(first).unwrap().record.id, original);
        assert_ne!(next_jail, next);
        for id in [first, next] {
            vmm.delete(id).unwrap();
        }
    });
    vmm.shutdown_warm_pool().unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn a_running_template_neither_delays_eviction_nor_hides_an_impossible_request() {
    let fixture = Fixture::from_env();
    let mut vmm = fixture.open_with_density(8);
    Arc::get_mut(&mut vmm).unwrap().logical_cpus = 4;
    let (mut profile, initial) = profile_and_config(&vmm);
    profile.admission.max_per_node = 8_u32.try_into().unwrap();
    let config = profile_machine_config(&profile, initial.image);
    let pool = pool_for(&vmm, &profile, 1);
    let mut live: Vec<_> = (0..2).map(|_| start(&vmm, &profile, &config)).collect();
    assert!(matches!(
        refill_one(&vmm, &pool, false).unwrap(),
        Refill::Added
    ));
    let mut other = profile;
    other.id = "agent-other".into();
    let (waiting, release) = hold(&vmm.warm.before_template_capture);
    vmm.prepare_warm_profiles(&[other]).unwrap();
    waiting.recv_timeout(Duration::from_secs(30)).unwrap();
    let cancelled = AtomicBool::new(false);
    let check = || CreateCheck::new(&cancelled, crate::create_clock_us() + 5_000_000);
    let id = Uuid::new_v4();

    let mut huge = config.clone();
    huge.resources.memory_mb = 900_000_u32.try_into().unwrap();
    let spares = idle(&vmm);
    let impossible = vmm.create_checked(Uuid::new_v4(), &huge, check());
    let after_impossible = idle(&vmm);

    // Two customers, one idle spare and one template already share four CPUs.
    let admitted = vmm.create_checked(id, &config, check());
    let after_admission = idle(&vmm);
    if admitted.is_ok() {
        live.push(id);
    }
    vmm.stop_warm_refill();
    release.send(()).unwrap();
    vmm.shutdown_warm_pool().unwrap();
    for id in live {
        vmm.delete(id).unwrap();
    }
    assert!(
        matches!(impossible, Err(VmmError::HostCapacity { .. })),
        "{impossible:?}"
    );
    assert_eq!(spares, after_impossible);
    admitted.unwrap();
    assert!(after_admission.is_empty());
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn wake_reserved_slot_refusal_keeps_the_idle_pool() {
    let fixture = Fixture::from_env();
    let mut vmm = fixture.open_with_density(3);
    Arc::get_mut(&mut vmm).unwrap().set_sleep_options(true, 1);
    let (mut profile, initial) = profile_and_config(&vmm);
    profile.admission.max_per_node = 10_u32.try_into().unwrap();
    let config = profile_machine_config(&profile, initial.image);
    let sleeper = Uuid::new_v4();
    setup_sleep_guest(&vmm, sleeper);
    sleep_when_ready(&vmm, sleeper, sleep_policy());
    let pool = pool_for(&vmm, &profile, 4);
    for _ in 0..pool.target {
        assert!(matches!(
            refill_one(&vmm, &pool, false).unwrap(),
            Refill::Added
        ));
    }
    let live: Vec<_> = (0..2).map(|_| start(&vmm, &profile, &config)).collect();
    let spares = idle(&vmm);
    assert_eq!(spares.len(), 2);
    let StartMode::Warm { warmup, .. } = &profile.start else {
        unreachable!();
    };
    let result = vmm.start_warm(
        Uuid::new_v4(),
        &profile.id,
        warmup,
        &config,
        CreateCheck::default(),
    );
    assert!(
        matches!(
            result,
            Err(VmmError::HostCapacity {
                resource: WAKE_RESERVED_SLOTS,
                limit: 3,
                current: 2
            })
        ),
        "{result:?}"
    );
    assert_eq!(idle(&vmm), spares);
    for id in live.into_iter().chain([sleeper]) {
        vmm.delete(id).unwrap();
    }
    vmm.shutdown_warm_pool().unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn snapshot_can_reclaim_disk_while_the_pool_refills() {
    let fixture = Fixture::from_env();
    let mut vmm = fixture.open_with_density(12);
    let (mut profile, initial) = profile_and_config(&vmm);
    profile.admission.max_per_node = 12_u32.try_into().unwrap();
    set_pool(&mut profile, 5);
    let config = profile_machine_config(&profile, initial.image);
    let unit = u64::from(config.resources.disk_mb.get());
    let mut large = config.clone();
    large.resources.disk_mb = u32::try_from(unit * 4).unwrap().try_into().unwrap();
    let free = available_disk_mib(&vmm.jails, 0, 0).unwrap();
    Arc::get_mut(&mut vmm).unwrap().limits.disk_reserve_mib = free - (unit * 9 + 700);
    let id = Uuid::new_v4();
    vmm.create(id, &large).unwrap();
    vmm.start(id).unwrap();
    let slot = vmm.warm.slot(&profile.id).unwrap();
    vmm.prepare_warm_profiles(&[profile]).unwrap();
    wait_for(|| {
        slot.cache
            .try_lock()
            .is_ok_and(|cache| cache.pool.len() == 5)
    });
    vmm.pause(id).unwrap();
    let snapshot = vmm.snapshot(id).unwrap();
    fs::remove_dir_all(vmm.snapshots.join(snapshot.id.to_string())).unwrap();
    vmm.resume(id).unwrap();
    vmm.delete(id).unwrap();
    vmm.shutdown_warm_pool().unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn template_capture_reclaims_disk_without_waiting_on_itself() {
    let fixture = Fixture::from_env();
    let mut vmm = fixture.open_with_density(8);
    let (mut profile, initial) = profile_and_config(&vmm);
    profile.admission.max_per_node = 8_u32.try_into().unwrap();
    let config = profile_machine_config(&profile, initial.image);
    let pool = pool_for(&vmm, &profile, 2);
    for _ in 0..2 {
        assert!(matches!(
            refill_one(&vmm, &pool, false).unwrap(),
            Refill::Added
        ));
    }
    let before = idle(&vmm);
    let free = available_disk_mib(&vmm.jails, 0, 0).unwrap();
    Arc::get_mut(&mut vmm).unwrap().limits.disk_reserve_mib =
        free - (3 * disk_mib(&config.resources) + 400);
    profile.id = "agent-other".into();
    set_pool(&mut profile, 1);
    let slot = vmm.warm.slot(&profile.id).unwrap();
    vmm.prepare_warm_profiles(&[profile]).unwrap();
    wait_for(|| !slot.preparing.load(Ordering::Acquire));
    assert!(!before.is_subset(&idle(&vmm)));
    vmm.shutdown_warm_pool().unwrap();
}
