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

// After a reboot the server prepares its template while customers already create.
#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn a_create_takes_the_room_of_a_template_that_is_being_built() {
    let fixture = Fixture::from_env();
    let mut vmm = fixture.open_with_density(8);
    Arc::get_mut(&mut vmm).unwrap().logical_cpus = 2;
    let (mut profile, initial) = profile_and_config(&vmm);
    profile.admission.max_per_node = 8_u32.try_into().unwrap();
    set_pool(&mut profile, 1);
    let config = profile_machine_config(&profile, initial.image);
    hash_image_first(&vmm, &config);
    let live = Uuid::new_v4();
    vmm.create(live, &config).unwrap();
    vmm.start(live).unwrap();
    let cancelled = AtomicBool::new(false);
    let check =
        |seconds: u64| CreateCheck::new(&cancelled, crate::create_clock_us() + seconds * 1_000_000);
    let failures = || vmm.warm_pool_health()[&profile.id].consecutive_failures;

    // A build that stops when it is told to gives its room to the customer.
    let (building, ready) = mpsc::channel();
    let node = Arc::downgrade(&vmm);
    *vmm.warm.before_template_capture.lock().unwrap() = Some(Box::new(move || {
        building.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline
            && node
                .upgrade()
                .is_some_and(|node| !node.warm.template_cancelled.load(Ordering::Acquire))
        {
            thread::sleep(Duration::from_millis(5));
        }
    }));
    vmm.prepare_warm_profiles(std::slice::from_ref(&profile))
        .unwrap();
    ready.recv_timeout(Duration::from_secs(30)).unwrap();
    let customer = Uuid::new_v4();
    vmm.create_checked(customer, &config, check(14)).unwrap();
    vmm.start(customer).unwrap();
    assert_eq!(failures(), 0);

    // Now the server really is full, and says so at once.
    let started = Instant::now();
    let full = vmm.create_checked(Uuid::new_v4(), &config, check(14));
    assert!(
        matches!(full, Err(VmmError::HostCapacity { .. })),
        "{full:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(5));

    // A build that cannot stop in time: the customer hears "busy", not "full", and
    // early enough to ask again.
    let (waiting, release) = hold(&vmm.warm.before_template_capture);
    vmm.delete(customer).unwrap();
    waiting.recv_timeout(Duration::from_secs(60)).unwrap();
    let started = Instant::now();
    let busy = vmm.create_checked(Uuid::new_v4(), &config, check(4));
    assert!(matches!(busy, Err(VmmError::RoomBusy)), "{busy:?}");
    assert!(started.elapsed() < Duration::from_secs(4));
    release.send(()).unwrap();

    // The template is built once there is room.
    let slot = vmm.warm.slot(&profile.id).unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while slot.preparing.load(Ordering::Acquire) {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(20));
    }
    vmm.shutdown_warm_pool().unwrap();
    vmm.delete(live).unwrap();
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
    sleep_when_ready(&vmm, sleeper, background_sleep_policy());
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

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn a_second_template_can_use_the_only_idle_cpu_slot() {
    let fixture = Fixture::from_env();
    let mut vmm = fixture.open_with_density(8);
    Arc::get_mut(&mut vmm).unwrap().logical_cpus = 2;
    let (mut first, initial) = profile_and_config(&vmm);
    set_pool(&mut first, 2);
    let mut second = first.clone();
    second.id = "agent-other".into();
    set_pool(&mut second, 1);

    let customer = Uuid::new_v4();
    let config = profile_machine_config(&first, initial.image.clone());
    let second_config = profile_machine_config(&second, initial.image);
    vmm.create(customer, &config).unwrap();
    vmm.start(customer).unwrap();
    let first_pool = pool_for(&vmm, &first, 2);
    assert!(matches!(
        refill_one(&vmm, &first_pool, false).unwrap(),
        Refill::Added
    ));
    let original_spare = idle(&vmm);
    assert_eq!(original_spare.len(), 1);

    let second_slot = vmm.warm.slot(&second.id).unwrap();
    vmm.prepare_warm_profiles(&[first, second.clone()]).unwrap();
    wait_for(|| !second_slot.preparing.load(Ordering::Acquire));
    assert!(original_spare.is_disjoint(&idle(&vmm)));
    let id = start(&vmm, &second, &second_config);
    vmm.delete(id).unwrap();
    vmm.delete(customer).unwrap();
    vmm.shutdown_warm_pool().unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn a_full_recovered_pool_can_rebuild_its_template() {
    const TEST: &str =
        "firecracker::warm::metal_tests::admission::a_full_recovered_pool_can_rebuild_its_template";
    const CHILD: &str = "PP_FULL_IDLE_POOL_CHILD";
    let fixture = Fixture::from_env();
    let marker = fixture.directory.join("idle-pool-ready");
    let open = || {
        let mut vmm = fixture.open_with_density(8);
        Arc::get_mut(&mut vmm).unwrap().logical_cpus = 3;
        vmm
    };
    let profile = |vmm: &Firecracker| {
        let (mut profile, initial) = profile_and_config(vmm);
        profile.admission.max_per_node = 8_u32.try_into().unwrap();
        set_pool(&mut profile, 3);
        let config = profile_machine_config(&profile, initial.image);
        (profile, config)
    };

    if env::var_os(CHILD).is_some() {
        let vmm = open();
        let (profile, _) = profile(&vmm);
        vmm.prepare_warm_profiles(&[profile]).unwrap();
        wait_for(|| idle(&vmm).len() == 3);
        fs::write(&marker, "").unwrap();
        loop {
            thread::park();
        }
    }

    let mut child = CrashChild(
        Command::new(env::current_exe().unwrap())
            .args(["--ignored", "--exact", TEST])
            .env(CHILD, "1")
            .spawn()
            .unwrap(),
    );
    wait_for(|| {
        assert!(child.0.try_wait().unwrap().is_none());
        marker.exists()
    });
    child.kill();

    let vmm = open();
    let (profile, config) = profile(&vmm);
    let recovered = idle(&vmm);
    assert_eq!(recovered.len(), 3);
    let slot = vmm.warm.slot(&profile.id).unwrap();
    vmm.prepare_warm_profiles(std::slice::from_ref(&profile))
        .unwrap();
    wait_for(|| !slot.preparing.load(Ordering::Acquire));
    assert!(!recovered.is_subset(&idle(&vmm)));
    let guests: Vec<_> = (0..3).map(|_| start(&vmm, &profile, &config)).collect();
    for id in guests {
        vmm.delete(id).unwrap();
    }
    vmm.shutdown_warm_pool().unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn profile_slot_pressure_keeps_other_pools_intact() {
    let fixture = Fixture::from_env();
    let vmm = fixture.open_with_density(8);
    let (profile, initial) = profile_and_config(&vmm);
    let mut other = profile.clone();
    other.id = "agent-other".into();
    other.admission.max_per_node = 4_u32.try_into().unwrap();
    let pool = pool_for(&vmm, &profile, 2);
    let other_pool = pool_for(&vmm, &other, 2);
    for _ in 0..2 {
        assert!(matches!(
            refill_one(&vmm, &other_pool, false).unwrap(),
            Refill::Added
        ));
    }
    let unrelated = idle(&vmm);
    let config = profile_machine_config(&profile, initial.image);
    let first = start(&vmm, &profile, &config);
    let (waiting, publish) = hold(&pool.slot.before_refill_publish);
    let second = thread::scope(|scope| {
        let refill = scope.spawn(|| refill_one(&vmm, &pool, false).unwrap());
        waiting.recv_timeout(Duration::from_secs(20)).unwrap();
        let create = scope.spawn(|| start(&vmm, &profile, &config));
        wait_for(|| vmm.warm.demand.load(Ordering::Acquire) != 0);
        publish.send(()).unwrap();
        assert!(matches!(refill.join().unwrap(), Refill::Added));
        create.join().unwrap()
    });
    assert_ne!(vmm.machine(second).unwrap().record.id, second);
    assert_eq!(unrelated, idle(&vmm));
    for id in [first, second] {
        vmm.delete(id).unwrap();
    }
    vmm.shutdown_warm_pool().unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn refill_leaves_reclaimed_capacity_to_the_template() {
    let fixture = Fixture::from_env();
    let mut vmm = fixture.open_with_density(8);
    Arc::get_mut(&mut vmm).unwrap().logical_cpus = 2;
    let (mut first, initial) = profile_and_config(&vmm);
    set_pool(&mut first, 2);
    let mut second = first.clone();
    second.id = "agent-other".into();
    set_pool(&mut second, 1);
    let config = profile_machine_config(&first, initial.image);
    let customer = Uuid::new_v4();
    vmm.create(customer, &config).unwrap();
    vmm.start(customer).unwrap();
    let pool = pool_for(&vmm, &first, 2);
    assert!(matches!(
        refill_one(&vmm, &pool, false).unwrap(),
        Refill::Added
    ));

    let (refill_waiting, refill_release) = hold(&vmm.warm.before_refill_reserve);
    let (evicted, template_release) = hold(&vmm.warm.after_spare_eviction);
    thread::scope(|scope| {
        let refill = scope.spawn(|| refill_one(&vmm, &pool, false).unwrap());
        refill_waiting
            .recv_timeout(Duration::from_secs(20))
            .unwrap();
        let template = scope.spawn(|| vmm.warm.prepare_profile(&vmm, &second, false).unwrap());
        evicted.recv_timeout(Duration::from_secs(20)).unwrap();
        refill_release.send(()).unwrap();
        let result = refill.join().unwrap();
        let after_refill = idle(&vmm);
        template_release.send(()).unwrap();
        template.join().unwrap();
        assert!(matches!(result, Refill::Deferred));
        assert!(after_refill.is_empty());
    });

    vmm.prepare_warm_profiles(&[first, second]).unwrap();
    wait_for(|| idle(&vmm).len() == 1);
    let spare = idle(&vmm);
    let completed = vmm.warm.background.lock().unwrap().completed;
    wait_for(|| vmm.warm.background.lock().unwrap().completed >= completed + 6);
    assert_eq!(spare, idle(&vmm));
    vmm.shutdown_warm_pool().unwrap();
    vmm.delete(customer).unwrap();
}

/// The pool asks again four times a second for as long as the server is full.
#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn a_refill_without_room_leaves_no_line_in_the_log() {
    use tracing_subscriber::layer::{Context, Layer, SubscriberExt};

    #[derive(Clone, Default)]
    struct Lines(Arc<AtomicUsize>);
    impl<S: tracing::Subscriber> Layer<S> for Lines {
        fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
            if *event.metadata().level() <= tracing::Level::INFO {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    let fixture = Fixture::from_env();
    let mut vmm = fixture.open_with_density(8);
    Arc::get_mut(&mut vmm).unwrap().logical_cpus = 2;
    let (mut profile, _) = profile_and_config(&vmm);
    profile.admission.max_per_node = 8_u32.try_into().unwrap();
    let pool = pool_for(&vmm, &profile, 8);
    let lines = Lines::default();
    let subscriber = tracing_subscriber::registry().with(lines.clone());
    tracing::subscriber::with_default(subscriber, || {
        while let Refill::Added = refill_one(&vmm, &pool, false).unwrap() {}
        let added = idle(&vmm).len();
        assert!(added > 0 && lines.0.load(Ordering::Relaxed) > 0);
        lines.0.store(0, Ordering::Relaxed);
        let refill = refill_one(&vmm, &pool, false).unwrap();
        assert!(matches!(refill, Refill::NoRoom(_)));
        assert_eq!(lines.0.load(Ordering::Relaxed), 0);
        // As soon as there is room, the next try takes it.
        let spare = *idle(&vmm).iter().next().unwrap();
        vmm.delete(spare).unwrap();
        let refill = refill_one(&vmm, &pool, false).unwrap();
        assert!(matches!(refill, Refill::Added));
        assert_eq!(idle(&vmm).len(), added);
    });
    vmm.shutdown_warm_pool().unwrap();
}
