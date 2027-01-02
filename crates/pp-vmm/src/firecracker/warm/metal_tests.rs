mod admission;
mod amx;
mod copy;
mod crowd;
mod disk_sleep;
mod on_wake;
mod placement;
mod reboot;
mod record_recovery;
mod resleep;
mod start_request;
mod write_sizes;

use super::*;
use crate::firecracker::{
    DiskBudget, HostLimits, MIB, WARM_PROFILE_SLOTS,
    host::{LaunchCredits, available_disk_mib, cgroup_root, remove_cgroup_at},
    rootfs,
};
use crate::{LeaseStatus, VmLease};
use std::{
    collections::HashSet,
    env,
    fs::OpenOptions,
    num::{NonZeroU16, NonZeroU32, NonZeroUsize},
    process::{Child, Command},
};

struct Fixture {
    directory: PathBuf,
    sandbox: PathBuf,
    jailer: PathBuf,
    firecracker: PathBuf,
}

impl Fixture {
    fn from_env() -> Self {
        let directory =
            PathBuf::from(env::var_os("PP_WARM_POOL_TEST_DIR").expect("dedicated test directory"));
        Self {
            sandbox: directory.join("s"),
            directory,
            jailer: PathBuf::from(env::var_os("PP_WARM_POOL_TEST_JAILER").expect("test jailer")),
            firecracker: PathBuf::from(
                env::var_os("PP_WARM_POOL_TEST_FIRECRACKER").expect("test Firecracker"),
            ),
        }
    }

    fn open(&self) -> Arc<Firecracker> {
        self.open_with_density(2)
    }

    fn open_with_density(&self, density: u32) -> Arc<Firecracker> {
        self.open_with_disk_limits(density, None)
    }

    fn open_with_disk_limits(&self, density: u32, iops: Option<u32>) -> Arc<Firecracker> {
        let database = self.directory.join("db");
        fs::create_dir_all(&database).unwrap();
        Arc::new(
            Firecracker::open(
                &self.directory.join("assets"),
                &self.directory.join("state"),
                &self.sandbox,
                &database,
                &self.jailer,
                &self.firecracker,
                HostLimits {
                    max_sandboxes: NonZeroU32::new(density).unwrap(),
                    oversubscription: Default::default(),
                    memory_reserve_mib: 0,
                    disk_reserve_mib: 0,
                    disk_budget: DiskBudget {
                        bandwidth_mib_per_sec: NonZeroU32::new(500).unwrap(),
                        read_mib_per_sec: None,
                        write_mib_per_sec: None,
                        read_iops: iops,
                        write_iops: iops,
                        burst_credit_mib: 3_072,
                        peak_mib_per_sec: None,
                        ops_per_sec: None,
                        active_sandboxes: NonZeroU32::new(density).unwrap(),
                        max_weight_vcpus: NonZeroU16::MIN,
                    },
                    network_setup_concurrency: NonZeroUsize::new(2).unwrap(),
                },
            )
            .unwrap(),
        )
    }

    fn jails(&self) -> PathBuf {
        self.sandbox.join("jails").join(
            self.firecracker
                .canonicalize()
                .unwrap()
                .file_name()
                .unwrap(),
        )
    }
}

struct CrashChild(Child);

impl CrashChild {
    fn kill(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Drop for CrashChild {
    fn drop(&mut self) {
        self.kill();
    }
}

// A debug build needs more than 30 seconds to hash the published 4 GiB image
// before it can prepare the first template.
fn wait_for(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(90);
    while !condition() {
        assert!(Instant::now() < deadline, "test condition timed out");
        thread::sleep(Duration::from_millis(20));
    }
}

// Keeps the time to hash the image out of the time a test waits for a template.
fn hash_image_first(vmm: &Firecracker, config: &MachineConfig) {
    let configured = vmm.configure_warm_root(config.clone()).unwrap();
    vmm.verified_bases
        .open(
            Path::new(&configured.image.image_ref),
            configured.image.rootfs_sha256.as_deref().unwrap(),
            CreateCheck::default(),
        )
        .unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn warm_create_cold_boots_while_template_preparation_is_blocked() {
    let fixture = Fixture::from_env();
    let vmm = fixture.open();
    let (profile, config) = profile_and_config(&vmm);
    hash_image_first(&vmm, &config);
    let slot = vmm.warm.slot(&profile.id).unwrap();
    let held = slot.cache.lock().unwrap();
    vmm.prepare_warm_profiles(std::slice::from_ref(&profile))
        .unwrap();
    let id = Uuid::new_v4();
    let deadline = crate::create_clock_us() + 15_000_000;
    let cancelled = AtomicBool::new(false);
    let StartMode::Warm { warmup, .. } = &profile.start else {
        unreachable!()
    };
    vmm.start_warm(
        id,
        &profile.id,
        warmup,
        &config,
        CreateCheck::new(&cancelled, deadline),
    )
    .unwrap();
    assert_eq!(vmm.machine(id).unwrap().record.id, id);
    assert_eq!(
        exec(&vmm, id, "cat /root/warmup-id").trim(),
        id.simple().to_string()
    );
    assert!(held.base.is_none());
    drop(held);
    vmm.delete(id).unwrap();
    wait_for(|| !slot.cache.lock().unwrap().pool.is_empty());
    vmm.shutdown_warm_pool().unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn a_template_whose_files_changed_is_rebuilt_in_the_background() {
    let fixture = Fixture::from_env();
    let vmm = fixture.open_with_density(4);
    let (mut profile, _) = profile_and_config(&vmm);
    profile.admission.max_per_node = 4_u32.try_into().unwrap();
    let StartMode::Warm { pool_size, warmup } = &mut profile.start else {
        unreachable!()
    };
    *pool_size = Some(1);
    let warmup = warmup.clone();
    let config = profile_machine_config(&profile, vmm.prepare_image(&profile.guest).unwrap());
    hash_image_first(&vmm, &config);
    let create = || {
        let id = Uuid::new_v4();
        let cancelled = AtomicBool::new(false);
        let deadline = crate::create_clock_us() + 15_000_000;
        let check = CreateCheck::new(&cancelled, deadline);
        vmm.start_warm(id, &profile.id, &warmup, &config, check)
            .unwrap();
        assert_eq!(exec(&vmm, id, "printf works"), "works");
        // A clone keeps the ID that it was prepared under.
        let warm = vmm.machine(id).unwrap().record.id != id;
        vmm.delete(id).unwrap();
        warm
    };
    let status = || vmm.warm_pool_health()[&profile.id].status;
    let slot = vmm.warm.slot(&profile.id).unwrap();
    let filled =
        || !slot.preparing.load(Ordering::Acquire) && slot.cache.lock().unwrap().pool.len() == 1;
    vmm.prepare_warm_profiles(std::slice::from_ref(&profile))
        .unwrap();
    wait_for(filled);
    assert_eq!(status(), WarmPoolStatus::Ready);

    // The file is the same again, but nobody can know that.
    let kernel = PathBuf::from(&config.image.kernel_ref);
    let away = kernel.with_extension("away");
    fs::rename(&kernel, &away).unwrap();
    fs::rename(&away, &kernel).unwrap();
    let (building, started) = std::sync::mpsc::channel();
    let (resume, blocked) = std::sync::mpsc::channel::<()>();
    *vmm.warm.before_template_capture.lock().unwrap() = Some(Box::new(move || {
        building.send(()).unwrap();
        let _ = blocked.recv_timeout(Duration::from_secs(60));
    }));
    assert!(!create());
    assert_eq!(status(), WarmPoolStatus::Preparing);
    // A build that hangs holds up nobody.
    started.recv_timeout(Duration::from_secs(30)).unwrap();
    thread::scope(|scope| {
        let creates = [scope.spawn(create), scope.spawn(create)];
        for create in creates {
            assert!(!create.join().unwrap());
        }
    });
    assert_eq!(status(), WarmPoolStatus::Preparing);

    // It fails, and the next try works.
    let template = vmm.warm.background.lock().unwrap().machine.unwrap();
    vmm.stop_template(template).unwrap();
    resume.send(()).unwrap();
    wait_for(|| status() == WarmPoolStatus::Failing);
    assert!(!create());
    wait_for(filled);
    assert_eq!(status(), WarmPoolStatus::Ready);
    assert!(create());
    vmm.shutdown_warm_pool().unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn retained_hold_allows_real_warm_template_cleanup_and_node_restart() {
    let fixture = Fixture::from_env();
    let hold = "PP_ADDITIONAL_RETAINED_CUTOVER_HOLD";
    if env::var_os("PP_WARM_POOL_RETAINED_HOLD_CHILD").is_none() {
        let marker = tempfile::NamedTempFile::new_in(&fixture.directory).unwrap();
        let status = Command::new(env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "firecracker::warm::metal_tests::retained_hold_allows_real_warm_template_cleanup_and_node_restart",
            ])
            .env("PP_WARM_POOL_RETAINED_HOLD_CHILD", "1")
            .env(hold, marker.path())
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }

    assert!(crate::retained_cutover_held());
    let vmm = fixture.open();
    let (profile, _) = profile_and_config(&vmm);
    let slot = vmm.warm.prepare_profile(&vmm, &profile, false).unwrap();
    assert!(slot.cache.lock().unwrap().base.is_some());
    assert!(vmm.machines().unwrap().is_empty());
    assert_eq!(fs::read_dir(fixture.jails()).unwrap().count(), 0);
    vmm.shutdown_warm_pool().unwrap();
    drop(vmm);

    let vmm = fixture.open();
    let (profile, config) = profile_and_config(&vmm);
    vmm.prepare_warm_profiles(&[]).unwrap();
    let id = start(&vmm, &profile, &config);
    assert_eq!(vmm.inventory().unwrap(), vec![id]);
    vmm.delete(id).unwrap();
    assert!(vmm.inventory().unwrap().is_empty());
    assert_eq!(fs::read_dir(fixture.jails()).unwrap().count(), 0);
    vmm.shutdown_warm_pool().unwrap();
}

fn profile_and_config(vmm: &Firecracker) -> (Profile, MachineConfig) {
    let mut profile = pp_profile::built_in_profiles().unwrap().remove(0);
    profile.resources.memory_mb = 256_u32.try_into().unwrap();
    let image = vmm.prepare_image(&profile.guest).unwrap();
    let image_mib = fs::metadata(&image.image_ref)
        .unwrap()
        .len()
        .div_ceil(1024 * 1024);
    profile.resources.disk_mb = u32::try_from(image_mib.max(256))
        .unwrap()
        .try_into()
        .unwrap();
    profile.resources.disk_io = Some(pp_profile::DiskIo {
        peak_mib_per_sec: NonZeroU32::new(300),
        ..pp_profile::DiskIo::default()
    });
    profile.admission.max_per_node = 2_u32.try_into().unwrap();
    profile.egress.allowlist = vec![pp_profile::EgressRule {
        host: "1.1.1.1/32".into(),
        port: 443_u16.try_into().unwrap(),
    }];
    profile.start = StartMode::Warm {
        pool_size: None,
        warmup: vec![vec![
            "/bin/sh".into(),
            "-ec".into(),
            "cat /etc/machine-id > /root/warmup-id".into(),
        ]],
    };
    let config = profile_machine_config(&profile, image);
    (profile, config)
}

fn start(vmm: &Firecracker, profile: &Profile, config: &MachineConfig) -> Uuid {
    let id = Uuid::new_v4();
    let StartMode::Warm { warmup, .. } = &profile.start else {
        unreachable!()
    };
    vmm.start_warm(id, &profile.id, warmup, config, CreateCheck::default())
        .unwrap();
    id
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn sequential_warm_creates_keep_all_three_memory_slots_during_refill() {
    full_capacity_during_refill(3, 1024, Some(5727), false);
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn concurrent_warm_creates_keep_all_seven_memory_slots_during_refill() {
    full_capacity_during_refill(7, 256, Some(6900), true);
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn concurrent_warm_creates_keep_all_cpu_slots_during_refill() {
    full_capacity_during_refill(6, 256, None, true);
}

fn full_capacity_during_refill(width: u32, guest_mib: u32, memory_limit: Option<u64>, burst: bool) {
    use crate::firecracker::memory_mib;
    use std::sync::{Barrier, mpsc};

    let fixture = Fixture::from_env();
    let mut vmm = fixture.open_with_density(width + 1);
    let host = Arc::get_mut(&mut vmm).unwrap();
    if let Some(limit) = memory_limit {
        // Exercise the commitment ceiling with real guests and live headroom.
        assert!(host.host_memory().unwrap().total >= limit);
        host.memory_ceiling_mib = Some(limit);
    } else {
        host.logical_cpus = u64::from(width);
    }
    let (mut profile, initial) = profile_and_config(&vmm);
    profile.resources.memory_mb = guest_mib.try_into().unwrap();
    profile.admission.max_per_node = (width + 1).try_into().unwrap();
    let config = profile_machine_config(&profile, initial.image);
    let (bottleneck, limit, committed) = if let Some(limit) = memory_limit {
        let charge = memory_mib(&config.resources);
        assert_eq!(limit / charge, u64::from(width));
        ("memory", limit, charge * u64::from(width))
    } else {
        assert_eq!(config.resources.vcpu.get(), 1);
        ("vCPU", u64::from(width), u64::from(width))
    };
    let assert_host_full = |error| {
        assert!(
            matches!(
                error,
                VmmError::HostCapacity {
                    resource,
                    limit: actual,
                    current,
                } if resource == bottleneck && u64::from(actual) == limit && u64::from(current) == committed
            ),
            "{error:?}"
        );
    };
    let StartMode::Warm { warmup, .. } = &profile.start else {
        unreachable!()
    };
    let pool = PoolProfile {
        id: profile.id.clone(),
        slot: vmm.warm.prepare_profile(&vmm, &profile, false).unwrap(),
        target: 2,
    };
    let mut spare_profile = profile.clone();
    spare_profile.id = "agent-spare".into();
    let other_pool = PoolProfile {
        id: spare_profile.id.clone(),
        slot: vmm
            .warm
            .prepare_profile(&vmm, &spare_profile, false)
            .unwrap(),
        target: 2,
    };
    let rounds = env::var("PP_WARM_POOL_TEST_ROUNDS").map_or(2, |value| value.parse().unwrap());
    for round in 0..rounds {
        let pool = if round % 2 == 0 { &pool } else { &other_pool };
        let overflow = burst && round % 2 == 1;
        let mut guests: Vec<_> = if burst {
            Vec::new()
        } else {
            (1..width).map(|_| start(&vmm, &profile, &config)).collect()
        };
        let (restored, ready) = mpsc::channel();
        let (publish, release) = mpsc::channel();
        *pool.slot.before_refill_publish.lock().unwrap() = Some(Box::new(move || {
            restored.send(()).unwrap();
            release.recv_timeout(Duration::from_secs(30)).unwrap();
        }));
        let count = if burst {
            width + u32::from(overflow)
        } else {
            1
        };
        let barrier = Barrier::new(count as usize + 1);
        thread::scope(|scope| {
            let refill = scope.spawn(|| refill_one(&vmm, pool, false).unwrap());
            ready.recv_timeout(Duration::from_secs(20)).unwrap();
            let jobs: Vec<_> = (0..count)
                .map(|_| {
                    scope.spawn(|| {
                        let id = Uuid::new_v4();
                        barrier.wait();
                        let result = vmm.start_warm(
                            id,
                            &profile.id,
                            warmup,
                            &config,
                            CreateCheck::default(),
                        );
                        (id, result)
                    })
                })
                .collect();
            barrier.wait();
            // The last customer must reach a full host with one unpublished spare.
            wait_for(|| vmm.machines().unwrap().len() == width as usize);
            thread::sleep(Duration::from_millis(300));
            publish.send(()).unwrap();
            assert!(matches!(refill.join().unwrap(), Refill::Added));
            let mut rejected = 0;
            for job in jobs {
                let (id, result) = job.join().unwrap();
                match result {
                    Ok(()) => guests.push(id),
                    Err(error) if overflow => {
                        assert_host_full(error);
                        rejected += 1;
                    }
                    Err(error) => panic!("create failed: {error:?}"),
                }
            }
            assert_eq!(rejected, u32::from(overflow));
        });
        assert_eq!(guests.len(), width as usize);
        assert_host_full(
            vmm.start_warm(
                Uuid::new_v4(),
                &profile.id,
                warmup,
                &config,
                CreateCheck::default(),
            )
            .unwrap_err(),
        );
        for id in guests {
            assert_eq!(
                exec(&vmm, id, "cat /root/warmup-id").trim(),
                id.simple().to_string()
            );
            vmm.delete(id).unwrap();
        }
        assert!(vmm.inventory().unwrap().is_empty());
    }
    vmm.shutdown_warm_pool().unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn a_charged_template_yields_the_last_memory_slot() {
    use crate::firecracker::memory_mib;
    use std::sync::mpsc;

    let fixture = Fixture::from_env();
    let mut vmm = fixture.open_with_density(3);
    let (mut profile, initial) = profile_and_config(&vmm);
    profile.resources.memory_mb = 1024_u32.try_into().unwrap();
    let config = profile_machine_config(&profile, initial.image);
    let host = Arc::get_mut(&mut vmm).unwrap();
    let charge = memory_mib(&config.resources);
    assert!(host.host_memory().unwrap().total >= charge * 3 - 1);
    host.memory_ceiling_mib = Some(charge * 3 - 1);
    hash_image_first(&vmm, &config);
    let existing = Uuid::new_v4();
    vmm.create(existing, &config).unwrap();
    vmm.start(existing).unwrap();
    let (allocated, ready) = mpsc::channel();
    let (capture, release) = mpsc::channel();
    *vmm.warm.before_template_capture.lock().unwrap() = Some(Box::new(move || {
        allocated.send(()).unwrap();
        release.recv_timeout(Duration::from_secs(30)).unwrap();
    }));
    vmm.prepare_warm_profiles(std::slice::from_ref(&profile))
        .unwrap();
    ready.recv_timeout(Duration::from_secs(20)).unwrap();
    let StartMode::Warm { warmup, .. } = &profile.start else {
        unreachable!()
    };
    let cancelled = AtomicBool::new(false);
    let early = Uuid::new_v4();
    let check = CreateCheck::new(&cancelled, crate::create_clock_us() + 250_000);
    // The template stops, but its room comes too late. That is not a full server.
    let busy = vmm.start_warm(early, &profile.id, warmup, &config, check);
    assert!(matches!(busy, Err(VmmError::RoomBusy)), "{busy:?}");
    assert!(matches!(vmm.machine(early), Err(VmmError::NotFound(_))));
    thread::scope(|scope| {
        let cancelled_create = scope.spawn(|| {
            vmm.start_warm(
                Uuid::new_v4(),
                &profile.id,
                warmup,
                &config,
                CreateCheck::cancellable(&cancelled),
            )
        });
        wait_for(|| vmm.warm.demand.load(Ordering::Acquire) != 0);
        cancelled.store(true, Ordering::Release);
        assert!(matches!(
            cancelled_create.join().unwrap(),
            Err(VmmError::Driver(message)) if message.contains("cancelled")
        ));
    });
    let id = thread::scope(|scope| {
        let launch = scope.spawn(|| start(&vmm, &profile, &config));
        wait_for(|| vmm.warm.demand.load(Ordering::Acquire) != 0);
        capture.send(()).unwrap();
        launch.join().unwrap()
    });
    assert_eq!(
        exec(&vmm, id, "cat /root/warmup-id").trim(),
        id.simple().to_string()
    );
    vmm.delete(id).unwrap();
    vmm.shutdown_warm_pool().unwrap();
    vmm.delete(existing).unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn concurrent_warm_launches_can_persist_ownership_independently() {
    use std::sync::mpsc;

    let fixture = Fixture::from_env();
    let vmm = fixture.open();
    let (profile, config) = profile_and_config(&vmm);
    let StartMode::Warm { warmup, .. } = &profile.start else {
        unreachable!()
    };
    let pool = PoolProfile {
        id: profile.id.clone(),
        slot: vmm.warm.prepare_profile(&vmm, &profile, false).unwrap(),
        target: 2,
    };
    for _ in 0..2 {
        assert!(matches!(
            refill_one(&vmm, &pool, false).unwrap(),
            Refill::Added
        ));
    }
    let physical = *pool.slot.cache.lock().unwrap().pool.last().unwrap();
    let first_machine = vmm.machine(physical).unwrap();
    let lifecycle = first_machine.lifecycle.lock().unwrap();
    let first = Uuid::new_v4();
    let second = Uuid::new_v4();
    let launch = |id| vmm.start_warm(id, &profile.id, warmup, &config, CreateCheck::default());
    let (completed, done) = mpsc::channel();

    let (claimed, first_result, overlap) = thread::scope(|scope| {
        let first_worker = scope.spawn(|| launch(first));
        // The first launch has claimed the newest pool entry and cannot persist
        // while this test holds its lifecycle lock. Do not start the second
        // request before the first reaches that point.
        let deadline = Instant::now() + Duration::from_secs(5);
        let claimed = loop {
            if vmm.machine(first).is_ok() {
                break true;
            }
            if first_worker.is_finished() || Instant::now() >= deadline {
                break false;
            }
            thread::sleep(Duration::from_millis(1));
        };
        let second_worker = scope.spawn(move || completed.send(launch(second)).unwrap());
        let overlap = done.recv_timeout(Duration::from_secs(5));
        drop(lifecycle);
        let first_result = first_worker.join().unwrap();
        second_worker.join().unwrap();
        (claimed, first_result, overlap)
    });
    let first_physical = vmm.machine(first).map(|machine| machine.record.id);
    let second_physical = vmm.machine(second).map(|machine| machine.record.id);
    let first_cleanup = vmm.delete(first);
    let second_cleanup = vmm.delete(second);
    first_result.unwrap();
    assert!(claimed, "first launch did not claim its warm VM");
    overlap
        .expect("second launch must complete while the first cannot persist")
        .unwrap();
    assert_eq!(first_physical.unwrap(), physical);
    assert_ne!(second_physical.unwrap(), physical);
    first_cleanup.unwrap();
    second_cleanup.unwrap();
}

/// `refill_one` hides the reason, so ask for the same sandbox once more. Eight
/// sandboxes reserve about 33 GB, so a shared test drive can run out.
fn refill_refusal(vmm: &Firecracker, pool: &PoolProfile) -> String {
    let free = available_disk_mib(&vmm.jails, 0, 0);
    let Some(base) = pool.slot.cache.lock().unwrap().base.clone() else {
        return format!("There is no template. Free disk: {free:?} MiB.");
    };
    let again = vmm.restore_at(
        Uuid::new_v4(),
        &base.config,
        SnapshotFiles::Template(&base.directory, &pool.id, None),
        true,
        CreateCheck::default(),
    );
    format!(
        "Free disk: {free:?} MiB. A second try: {:?}.",
        again.map(|_| "it worked")
    )
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn concurrent_pool_adoption_stress() {
    fn count(name: &str, default: usize) -> usize {
        env::var(name).map_or(default, |value| value.parse().unwrap())
    }

    let width = count("PP_WARM_POOL_TEST_WIDTH", 8);
    let rounds = count("PP_WARM_POOL_TEST_ROUNDS", 200);
    assert!((1..=32).contains(&width) && rounds > 0);
    let fixture = Fixture::from_env();
    let vmm = fixture.open_with_density(width as u32);
    let (mut profile, config) = profile_and_config(&vmm);
    profile.admission.max_per_node = NonZeroU32::new(width as u32).unwrap();
    let config = profile_machine_config(&profile, config.image);
    let StartMode::Warm { warmup, .. } = &profile.start else {
        unreachable!()
    };
    let pool = PoolProfile {
        id: profile.id.clone(),
        slot: vmm.warm.prepare_profile(&vmm, &profile, false).unwrap(),
        target: width,
    };
    // Says why a clone was discarded. Each start runs on its own thread.
    let warnings = tracing::Dispatch::new(
        tracing_subscriber::fmt()
            .with_writer(std::io::stderr)
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .finish(),
    );
    let mut failures = 0;
    let mut latencies = Vec::with_capacity(rounds * width);
    for round in 1..=rounds {
        for slot in 1..=width {
            assert!(
                matches!(refill_one(&vmm, &pool, false).unwrap(), Refill::Added),
                "round {round}: prepared sandbox {slot} of {width} was refused. {}",
                refill_refusal(&vmm, &pool)
            );
        }
        let pooled: HashSet<_> = pool
            .slot
            .cache
            .lock()
            .unwrap()
            .pool
            .iter()
            .copied()
            .collect();
        let barrier = std::sync::Barrier::new(width);
        let results = thread::scope(|scope| {
            let jobs: Vec<_> = (0..width)
                .map(|_| {
                    scope.spawn(|| {
                        let id = Uuid::new_v4();
                        barrier.wait();
                        let started = Instant::now();
                        let result = tracing::dispatcher::with_default(&warnings, || {
                            vmm.start_warm(id, &profile.id, warmup, &config, CreateCheck::default())
                        });
                        (id, started.elapsed(), result)
                    })
                })
                .collect();
            jobs.into_iter()
                .map(|job| job.join().unwrap())
                .collect::<Vec<_>>()
        });
        for (id, elapsed, result) in results {
            match result {
                Ok(()) if pooled.contains(&vmm.machine(id).unwrap().record.id) => {
                    latencies.push(elapsed);
                }
                Ok(()) => {
                    failures += 1;
                    eprintln!("round {round} sandbox {id} replaced its pooled clone ({elapsed:?})");
                }
                Err(error) => {
                    failures += 1;
                    eprintln!("round {round} sandbox {id} failed after {elapsed:?}: {error}");
                }
            }
            vmm.delete(id).unwrap();
        }
        assert!(vmm.inventory().unwrap().is_empty());
        if round % 10 == 0 {
            println!("completed {round}/{rounds} rounds with {failures} failures");
        }
    }
    latencies.sort_unstable();
    if !latencies.is_empty() {
        let percentile = |p: usize| latencies[(latencies.len() * p).div_ceil(100) - 1];
        println!(
            "burst create p50={:?} p95={:?} p99={:?}",
            percentile(50),
            percentile(95),
            percentile(99)
        );
    }
    assert_eq!(
        failures,
        0,
        "{failures}/{} pooled clone failures",
        rounds * width
    );
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn failed_guest_initialization_discards_clone_and_serves_create() {
    let fixture = Fixture::from_env();
    let vmm = fixture.open();
    let (profile, config) = profile_and_config(&vmm);
    let pool = PoolProfile {
        id: profile.id.clone(),
        slot: vmm.warm.prepare_profile(&vmm, &profile, false).unwrap(),
        target: 2,
    };
    for replace_from_pool in [true, false] {
        // Allow exactly one full grant, and refill slowly enough that a
        // discarded VM receiving a grant would deprive its replacement.
        let budget = DiskBudget {
            burst_credit_mib: 1_536,
            bandwidth_mib_per_sec: NonZeroU32::MIN,
            ..vmm.limits.disk_budget
        };
        *vmm.launch_credits.lock().unwrap() = LaunchCredits::new(&budget, Instant::now());
        if replace_from_pool {
            assert!(matches!(
                refill_one(&vmm, &pool, false).unwrap(),
                Refill::Added
            ));
        }
        let replacement = pool.slot.cache.lock().unwrap().pool.last().copied();
        assert!(matches!(
            refill_one(&vmm, &pool, false).unwrap(),
            Refill::Added
        ));
        let poisoned = *pool.slot.cache.lock().unwrap().pool.last().unwrap();
        let machine = vmm.machine(poisoned).unwrap();
        machine
            .api("PATCH", "/vm", json!({"state":"Resumed"}))
            .unwrap();
        let reply = retry(Duration::from_secs(3), Duration::from_millis(5), |_| {
            machine.guest(
                Request::InitializeClone {
                    machine_id: "invalid".into(),
                    seed: [7; 32],
                    unix_ns: unix_time_ns()?,
                    nonce: Some(Uuid::new_v4().simple().to_string()),
                },
                Duration::from_millis(250),
                None,
            )
        })
        .unwrap();
        assert!(matches!(
            reply,
            Reply::CloneInitFailed(pp_guest::CloneInitStage::Identity)
        ));
        assert!(matches!(
            vmm.guest(
                poisoned,
                Request::exec(pp_api::ExecRequest {
                    argv: vec!["true".into()],
                    timeout_ms: None,
                })
            ),
            Err(VmmError::InvalidState { .. })
        ));
        assert!(!namespace_has_egress(&machine));
        assert_eq!(machine.disk_rate_limit().unwrap().refillable_credit_mib, 0);
        machine
            .api("PATCH", "/vm", json!({"state":"Paused"}))
            .unwrap();
        let id = start(&vmm, &profile, &config);
        assert!(!machine.directory.exists());
        assert!(!machine.alive().unwrap());
        assert!(!machine.record.network.path().exists());
        assert!(!cgroup_root().join(poisoned.to_string()).exists());
        let adopted = vmm.machine(id).unwrap();
        assert_eq!(adopted.record.id, replacement.unwrap_or(id));
        assert_eq!(
            adopted.disk_rate_limit().unwrap().refillable_credit_mib,
            3_072
        );
        assert!(namespace_has_egress(&adopted));
        assert!(matches!(
            adopted
                .guest(
                    Request::ConfirmClone {
                        machine_id: id.simple().to_string()
                    },
                    Duration::from_millis(250),
                    None,
                )
                .unwrap(),
            Reply::Invalid
        ));
        assert_eq!(
            exec(&vmm, id, "cat /etc/machine-id; cat /root/warmup-id"),
            format!("{0}\n{0}\n", id.simple())
        );
        vmm.delete(id).unwrap();
        assert!(vmm.inventory().unwrap().is_empty());
    }
}

fn exec(vmm: &Firecracker, id: Uuid, command: &str) -> String {
    exec_with_timeout(vmm, id, command, 2_000)
}

fn exec_with_timeout(vmm: &Firecracker, id: Uuid, command: &str, timeout_ms: u32) -> String {
    let request = Request::exec(pp_api::ExecRequest {
        argv: vec!["/bin/sh".into(), "-ec".into(), command.into()],
        timeout_ms: Some(timeout_ms),
    });
    let Reply::Exec(reply) = vmm.guest(id, request).unwrap() else {
        panic!("expected an exec reply");
    };
    assert_eq!(reply.result.exit_code, 0, "{}", reply.result.stderr);
    reply.result.stdout
}

/// Uses the same isolated fixture as the warm pool test.
#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn disk_credits_burst_then_return_to_the_sustained_share() {
    let fixture = Fixture::from_env();
    // Leave enough physical IOPS for the guest bandwidth bucket to set the pace.
    let vmm = fixture.open_with_disk_limits(4, Some(12_000));
    let (_, mut config) = profile_and_config(&vmm);
    config.resources.disk_mb = NonZeroU32::new(4_096).unwrap();
    config.resources.disk_io = None;
    config.max_per_node = NonZeroU32::new(4);
    let id = Uuid::new_v4();
    vmm.create(id, &config).unwrap();
    vmm.start(id).unwrap();
    assert_disk_burst_and_sustained_share(&vmm, id);
    vmm.delete(id).unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn adopted_clone_uses_customer_disk_budget_after_template_prefetch() {
    let fixture = Fixture::from_env();
    let vmm = fixture.open_with_disk_limits(4, Some(12_000));
    let (mut profile, mut config) = profile_and_config(&vmm);
    // The two warm-clone drives split this sustained rate. Writes to the
    // private upper drive should settle near 125 MiB/s.
    config.resources.disk_mb = NonZeroU32::new(4_096).unwrap();
    config.resources.disk_io = Some(pp_profile::DiskIo {
        bandwidth_mib_per_sec: NonZeroU32::new(250),
        peak_mib_per_sec: NonZeroU32::new(300),
        ..pp_profile::DiskIo::default()
    });
    profile.resources = config.resources.clone();
    profile.start = StartMode::Warm {
        pool_size: Some(1),
        warmup: vec![vec!["node".into(), "-v".into()]],
    };
    vmm.prepare_warm_profiles(std::slice::from_ref(&profile))
        .unwrap();
    let slot = vmm.warm.slot(&profile.id).unwrap();
    wait_for(|| !slot.cache.lock().unwrap().pool.is_empty());
    let pooled = slot.cache.lock().unwrap().pool[0];
    assert_eq!(
        vmm.machine(pooled)
            .unwrap()
            .disk_rate_limit()
            .unwrap()
            .refillable_credit_mib,
        0
    );
    let limits = cgroup_root().join(pooled.to_string()).join("io.max");
    let before = fs::read_to_string(&limits).unwrap();
    assert!(before.contains("rbps=314572800 wbps=314572800"));
    let id = start(&vmm, &profile, &config);
    let machine = vmm.machine(id).unwrap();
    assert_eq!(machine.record.id, pooled);
    assert_eq!(fs::read_to_string(limits).unwrap(), before);
    assert_eq!(
        machine.disk_rate_limit().unwrap().refillable_credit_mib,
        3_072
    );
    assert!(exec(&vmm, id, "node -v").starts_with('v'));
    assert_disk_burst_and_sustained_share(&vmm, id);
    vmm.delete(id).unwrap();
    vmm.shutdown_warm_pool().unwrap();
}

fn assert_disk_burst_and_sustained_share(vmm: &Firecracker, id: Uuid) {
    // Keep the virtio queue busy with concurrent direct writes. Reuse the
    // same 2 GiB of extents and use one flush after the measured windows.
    let output = exec_with_timeout(
        vmm,
        id,
        r#"
            write_window() {
                start=$(date +%s%N)
                pids=
                for stream in 1 2 3 4; do
                    dd if=/dev/zero of="/root/disk-credits-$stream" bs=1M count=512 \
                        oflag=direct conv=notrunc status=none &
                    pids="$pids $!"
                done
                for pid in $pids; do wait "$pid"; done
                end=$(date +%s%N)
                printf '%s\n' "$((end - start))"
            }
            for segment in 1 2 3 4 5 6; do write_window; done
            sync
        "#,
        165_000,
    );
    let elapsed = output
        .lines()
        .map(|line| line.parse::<u64>().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(elapsed.len(), 6);
    let rate =
        |windows: &[u64]| 2_048.0 * windows.len() as f64 * 1e9 / windows.iter().sum::<u64>() as f64;
    let rates = elapsed
        .iter()
        .map(|ns| rate(std::slice::from_ref(ns)))
        .collect::<Vec<_>>();
    // At twice the sustained rate, spending the 3 GiB grant takes 6 GiB
    // of writes. Measure sustained throughput after those first three windows.
    let sustained = rate(&elapsed[3..]);
    println!("2 GiB write windows (MiB/s): {rates:.1?}");
    assert!(rates[0] > 175.0, "initial write should spend credits");
    assert!(
        (110.0..=140.0).contains(&sustained),
        "sustained writes should converge to 125 MiB/s, measured {sustained:.1} MiB/s"
    );
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn manual_snapshot_restore_accounts_for_saved_credits() {
    let fixture = Fixture::from_env();
    let vmm = fixture.open_with_density(4);
    let (_, config) = profile_and_config(&vmm);
    let original = Uuid::new_v4();
    vmm.create(original, &config).unwrap();
    vmm.start(original).unwrap();
    exec(
        &vmm,
        original,
        "printf snapshot > /root/snapshot-marker; sync",
    );
    vmm.pause(original).unwrap();
    let snapshot = vmm.snapshot(original).unwrap();
    vmm.delete(original).unwrap();

    for expected in [3_072, 0] {
        if expected == 0 {
            let no_credits = DiskBudget {
                burst_credit_mib: 0,
                ..vmm.limits.disk_budget
            };
            *vmm.launch_credits.lock().unwrap() = LaunchCredits::new(&no_credits, Instant::now());
        }
        let restored = Uuid::new_v4();
        vmm.restore(restored, &snapshot).unwrap();
        let limit = vmm.machine(restored).unwrap().disk_rate_limit().unwrap();
        assert_eq!(limit.refillable_credit_mib, expected);
        vmm.resume(restored).unwrap();
        assert_eq!(
            exec(&vmm, restored, "cat /root/snapshot-marker"),
            "snapshot"
        );
        vmm.delete(restored).unwrap();
    }
}

fn namespace_has_egress(vm: &Machine) -> bool {
    let namespace = vm.record.network.path();
    let output = Command::new("ip")
        .args(["netns", "exec"])
        .arg(namespace.file_name().unwrap())
        .args(["nft", "list", "chain", "inet", "paperplanes", "egress"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .contains("1.1.1.1")
}

/// Run as root in a dedicated Linux network and mount namespace on a KVM host.
/// The fixture has assets/ with linux-x86_64.vmlinux and a protocol-4 agent
/// rootfs alias to an immutable base image under s/base-images/. The empty
/// sandbox filesystem s/ must be mounted separately from the fixture directory.
#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn warm_pool_clone_isolation_refill_and_crash_recovery() {
    let fixture = Fixture::from_env();
    let ready = fixture.directory.join("child-ready");
    if env::var_os("PP_WARM_POOL_CRASH_CHILD").is_some() {
        let vmm = fixture.open();
        let (profile, config) = profile_and_config(&vmm);
        vmm.prepare_warm_profiles(std::slice::from_ref(&profile))
            .unwrap();
        let slot = vmm.warm.slot(&profile.id).unwrap();
        wait_for(|| slot.cache.lock().unwrap().pool.len() == 2);
        start(&vmm, &profile, &config);
        fs::write(ready, b"ready").unwrap();
        loop {
            thread::park();
        }
    }

    let mut child = CrashChild(Command::new(env::current_exe().unwrap())
        .args(["--ignored", "--exact", "firecracker::warm::metal_tests::warm_pool_clone_isolation_refill_and_crash_recovery"])
        .env("PP_WARM_POOL_CRASH_CHILD", "1")
        .spawn().unwrap());
    wait_for(|| {
        assert!(
            child.0.try_wait().unwrap().is_none(),
            "crash fixture child exited"
        );
        ready.exists()
    });
    let jails = fixture.jails();
    let crashed_vms = fs::read_dir(&jails)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect::<Vec<_>>();
    assert_eq!(crashed_vms.len(), 2);
    let interrupted = jails.join(Uuid::new_v4().to_string());
    fs::create_dir(&interrupted).unwrap();
    fs::write(interrupted.join("vm.tmp"), b"{").unwrap();
    child.kill();
    // Existing VMMs survive a same-boot node crash. Lose them separately
    // here to exercise cleanup of departed VMMs and incomplete jail records.
    for vm in crashed_vms {
        remove_cgroup_at(&cgroup_root().join(vm)).unwrap();
    }

    let vmm = fixture.open();
    assert_eq!(fs::read_dir(&jails).unwrap().count(), 0);
    assert!(vmm.inventory().unwrap().is_empty());

    let (profile, config) = profile_and_config(&vmm);
    let cold = Uuid::new_v4();
    let mut cold_config = config.clone();
    cold_config.image.agent_protocol = 0;
    vmm.create(cold, &cold_config).unwrap();
    vmm.start(cold).unwrap();
    let cold_hostname = exec(&vmm, cold, "hostname; getent ahostsv4 \"$(hostname)\"");
    let mut cold_lines = cold_hostname.lines();
    assert_eq!(cold_lines.next(), Some("paperplanes"));
    assert_eq!(
        cold_lines
            .next()
            .unwrap()
            .split_whitespace()
            .collect::<Vec<_>>(),
        ["127.0.1.1", "STREAM", "paperplanes"]
    );
    vmm.pause(cold).unwrap();
    let snapshot = vmm.snapshot(cold).unwrap();
    let restored = Uuid::new_v4();
    vmm.restore(restored, &snapshot).unwrap();
    vmm.resume(restored).unwrap();
    assert_eq!(exec(&vmm, restored, "hostname"), "paperplanes\n");
    vmm.delete(restored).unwrap();
    vmm.delete(cold).unwrap();
    let mut legacy = config.clone();
    legacy.image.agent_protocol = pp_guest::CLONE_PROTOCOL - 1;
    assert!(
        vmm.start_warm(
            Uuid::new_v4(),
            &profile.id,
            &[],
            &legacy,
            CreateCheck::default()
        )
        .is_err()
    );
    assert_eq!(fs::read_dir(&jails).unwrap().count(), 0);

    vmm.prepare_warm_profiles(std::slice::from_ref(&profile))
        .unwrap();
    let slot = vmm.warm.slot(&profile.id).unwrap();
    wait_for(|| slot.cache.lock().unwrap().pool.len() == 2);
    let initial: HashSet<_> = slot.cache.lock().unwrap().pool.iter().copied().collect();
    assert_eq!(initial.len(), 2);
    for &idle in &initial {
        assert!(vmm.guest(idle, Request::Health).is_err());
        assert!(!namespace_has_egress(&vmm.machine(idle).unwrap()));
    }
    let (first, second) = thread::scope(|scope| {
        let first = scope.spawn(|| start(&vmm, &profile, &config));
        let second = scope.spawn(|| start(&vmm, &profile, &config));
        (first.join().unwrap(), second.join().unwrap())
    });
    assert!(slot.cache.lock().unwrap().pool.is_empty());
    let first_host = vmm.machine(first).unwrap().record.id;
    let second_host = vmm.machine(second).unwrap().record.id;
    assert!(namespace_has_egress(&vmm.machine(first).unwrap()));
    assert!(namespace_has_egress(&vmm.machine(second).unwrap()));
    assert_eq!(HashSet::from([first_host, second_host]), initial);
    for id in [first_host, second_host] {
        let limits = fs::read_to_string(cgroup_root().join(id.to_string()).join("io.max")).unwrap();
        assert!(limits.contains("rbps=314572800 wbps=314572800"), "{limits}");
    }
    assert_eq!(
        vmm.inventory().unwrap().into_iter().collect::<HashSet<_>>(),
        HashSet::from([first, second])
    );

    let identity_and_entropy = |id: Uuid| {
        let output = exec(
            &vmm,
            id,
            "cmp /etc/machine-id /root/warmup-id; cmp /etc/machine-id /var/lib/dbus/machine-id; cat /etc/machine-id; hostname; getent ahostsv4 \"$(hostname)\" | grep STREAM; date +%s; cat /proc/sys/kernel/random/boot_id; od -An -N32 -tx1 /dev/urandom",
        );
        let mut lines = output.lines();
        let identity = id.simple().to_string();
        assert_eq!(lines.next(), Some(identity.as_str()));
        assert_eq!(lines.next(), Some(format!("pp-{identity}").as_str()));
        assert_eq!(
            lines.next().unwrap().split_whitespace().collect::<Vec<_>>(),
            ["127.0.1.1", "STREAM", &format!("pp-{identity}")]
        );
        let guest_seconds = lines.next().unwrap().parse::<u64>().unwrap();
        assert!((unix_time_ns().unwrap() / 1_000_000_000).abs_diff(guest_seconds) < 5);
        let boot_id = lines.next().unwrap().parse::<Uuid>().unwrap();
        let bytes = lines.flat_map(str::split_whitespace).collect::<Vec<_>>();
        assert_eq!(bytes.len(), 32);
        (boot_id, bytes.join(""))
    };
    let (first_boot, first_bytes) = identity_and_entropy(first);
    let (second_boot, second_bytes) = identity_and_entropy(second);
    assert_ne!(first_boot, second_boot);
    assert_ne!(first_bytes, second_bytes);
    assert_ne!(
        vmm.machine(first).unwrap().record.network.path(),
        vmm.machine(second).unwrap().record.network.path()
    );
    exec(&vmm, first, "printf first > /root/first-clone");
    exec(
        &vmm,
        second,
        "test ! -e /root/first-clone; printf second > /root/second-clone",
    );
    assert!(!slot.cache.lock().unwrap().can_refill(2, 2, 2));
    assert!(matches!(
        vmm.start_warm(
            Uuid::new_v4(),
            &profile.id,
            &[],
            &config,
            CreateCheck::default()
        ),
        Err(VmmError::HostCapacity {
            resource: WARM_PROFILE_SLOTS,
            limit: 2,
            current: 2
        })
    ));
    assert_eq!(fs::read_dir(&jails).unwrap().count(), 2);
    vmm.delete(first).unwrap();

    wait_for(|| slot.cache.lock().unwrap().pool.len() == 1);
    let replacement_host = slot.cache.lock().unwrap().pool[0];
    assert!(!initial.contains(&replacement_host));
    let replacement = start(&vmm, &profile, &config);
    assert_eq!(
        vmm.machine(replacement).unwrap().record.id,
        replacement_host
    );
    assert_ne!(
        identity_and_entropy(second),
        identity_and_entropy(replacement)
    );
    exec(
        &vmm,
        replacement,
        "test ! -e /root/first-clone && test ! -e /root/second-clone",
    );
    vmm.delete(second).unwrap();
    wait_for(|| slot.cache.lock().unwrap().pool.len() == 1);
    vmm.shutdown_warm_pool().unwrap();
    assert_eq!(fs::read_dir(&jails).unwrap().count(), 1);
    assert_eq!(vmm.inventory().unwrap(), vec![replacement]);
    vmm.delete(replacement).unwrap();
    assert!(vmm.inventory().unwrap().is_empty());
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn full_warm_profile_keeps_admitting_after_node_sigkill() {
    use std::sync::mpsc;

    const TEST: &str =
        "firecracker::warm::metal_tests::full_warm_profile_keeps_admitting_after_node_sigkill";
    let fixture = Fixture::from_env();
    let ready = fixture.directory.join("full-pool-ready.json");
    let profile = |vmm: &Firecracker| {
        let (mut profile, config) = profile_and_config(vmm);
        profile.admission.max_per_node = NonZeroU32::new(4).unwrap();
        let config = profile_machine_config(&profile, config.image);
        (profile, config)
    };
    let slots = |vmm: &Firecracker| {
        vmm.machines()
            .unwrap()
            .values()
            .filter(|vm| vm.warm_profile.as_deref() == Some("agent"))
            .map(|vm| vm.record.slot)
            .collect::<HashSet<_>>()
    };
    let customer_identity = |vmm: &Firecracker, id| {
        let instance = vmm.machine(id).unwrap().record.id;
        let pid = fs::read_to_string(
            cgroup_root()
                .join(instance.to_string())
                .join("cgroup.procs"),
        )
        .unwrap()
        .trim()
        .parse::<u32>()
        .unwrap();
        (
            instance,
            pid,
            exec(vmm, id, "cat /proc/sys/kernel/random/boot_id"),
        )
    };

    if env::var_os("PP_FULL_WARM_POOL_CHILD").is_some() {
        let vmm = fixture.open_with_density(4);
        let (profile, config) = profile(&vmm);
        vmm.prepare_warm_profiles(std::slice::from_ref(&profile))
            .unwrap();
        let slot = vmm.warm.slot(&profile.id).unwrap();
        wait_for(|| slot.cache.lock().unwrap().pool.len() == 4);
        let customers = [
            start(&vmm, &profile, &config),
            start(&vmm, &profile, &config),
        ];
        let identities = customers.map(|id| customer_identity(&vmm, id));
        let idle = slot.cache.lock().unwrap().pool.clone();
        assert_eq!(idle.len(), 2);
        assert_eq!(slots(&vmm).len(), 4);
        super::super::write_json(&ready, &(customers, identities, idle, slots(&vmm))).unwrap();
        loop {
            thread::park();
        }
    }

    let mut child = CrashChild(
        Command::new(env::current_exe().unwrap())
            .args(["--ignored", "--exact", TEST])
            .env("PP_FULL_WARM_POOL_CHILD", "1")
            .spawn()
            .unwrap(),
    );
    wait_for(|| {
        assert!(child.0.try_wait().unwrap().is_none());
        ready.exists()
    });
    type CustomerIdentity = (Uuid, u32, String);
    let (customers, identities, idle, before): (
        [Uuid; 2],
        [CustomerIdentity; 2],
        Vec<Uuid>,
        HashSet<u16>,
    ) = super::super::read_json(&ready).unwrap();
    child.kill();

    let vmm = fixture.open_with_density(4);
    let (profile, config) = profile(&vmm);
    assert_eq!(slots(&vmm), before);
    let block_once = |hook: &TestHook| {
        let (entered, waiting) = mpsc::channel();
        let (resume, blocked) = mpsc::channel();
        *hook.lock().unwrap() = Some(Box::new(move || {
            entered.send(()).unwrap();
            blocked.recv_timeout(Duration::from_secs(60)).unwrap();
        }));
        (waiting, resume)
    };
    let slot = vmm.warm.slot(&profile.id).unwrap();
    let (template_waiting, resume_template) = block_once(&slot.before_recovered_template);
    vmm.prepare_warm_profiles(std::slice::from_ref(&profile))
        .unwrap();
    template_waiting
        .recv_timeout(Duration::from_secs(20))
        .unwrap();
    {
        let cache = slot.cache.lock().unwrap();
        assert!(slot.preparing.load(Ordering::Acquire));
        assert!(cache.base.is_none());
        assert_eq!(
            cache.pool.iter().copied().collect::<HashSet<_>>(),
            idle.iter().copied().collect()
        );
    }
    for (id, identity) in customers.iter().zip(&identities) {
        assert_eq!(customer_identity(&vmm, *id), *identity);
    }

    // Both creates must use the original clones while the worker is blocked.
    let customer = start(&vmm, &profile, &config);
    let temporary = start(&vmm, &profile, &config);
    for id in [customer, temporary] {
        assert!(idle.contains(&vmm.machine(id).unwrap().record.id));
    }
    vmm.delete(temporary).unwrap();
    assert_eq!(slots(&vmm).len(), before.len() - 1);

    // With the recovered spares consumed, admit the next customer while
    // template preparation is still blocked.
    let probe = start(&vmm, &profile, &config);
    assert_eq!(vmm.machine(probe).unwrap().record.id, probe);
    assert_eq!(exec(&vmm, probe, "printf recovered"), "recovered");
    assert_eq!(slots(&vmm).len(), before.len());
    vmm.delete(probe).unwrap();
    resume_template.send(()).unwrap();

    for _ in 0..2 {
        let probe = start(&vmm, &profile, &config);
        assert_eq!(exec(&vmm, probe, "printf recovered"), "recovered");
        assert_eq!(slots(&vmm).len(), before.len());
        vmm.delete(probe).unwrap();
    }
    wait_for(|| {
        !slot.preparing.load(Ordering::Acquire) && slot.cache.lock().unwrap().pool.len() == 1
    });
    assert_eq!(slots(&vmm).len(), before.len());
    vmm.shutdown_warm_pool().unwrap();
    for id in customers.into_iter().chain([customer]) {
        vmm.delete(id).unwrap();
    }
}

/// The default that customers get. Use it unless the guest keeps a program running.
fn sleep_policy() -> pp_profile::SleepPolicy {
    pp_profile::SleepPolicy {
        enabled: true,
        idle_seconds: NonZeroU32::MIN,
        allow_background: false,
        allow_connections: false,
        max_sleep_seconds: NonZeroU32::new(900).unwrap(),
    }
}

// Work that just finished, such as an on_wake command, can hold the sandbox for an
// instant longer. Callers ask again then.
fn wake_when_ready(node: &Firecracker, id: Uuid, memory_loss: bool) -> Result<bool, VmmError> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match node.wake(id, memory_loss) {
            Err(VmmError::SleepBusy) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(20));
            }
            result => return result,
        }
    }
}

fn background_sleep_policy() -> pp_profile::SleepPolicy {
    pp_profile::SleepPolicy {
        allow_background: true,
        ..sleep_policy()
    }
}

fn sleep_when_ready(node: &Firecracker, id: Uuid, policy: pp_profile::SleepPolicy) {
    let subscriber = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .finish();
    tracing::subscriber::with_default(subscriber, || {
        // Allow for one capture that uses its whole pause budget and rolls back.
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            match node.sleep(id, policy) {
                Ok(()) => return,
                Err(
                    VmmError::SleepBusy
                    | VmmError::SleepStorageBusy
                    | VmmError::IdleSleepRefused(_),
                ) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(250));
                }
                Err(error) => panic!(
                    "sleep failed for {id}: {error:?}; last guest activity: {:?}",
                    node.sandbox_activity(id),
                ),
            }
        }
    });
}

fn sleep_enabled_fixture(fixture: &Fixture) -> Arc<Firecracker> {
    let mut vmm = fixture.open();
    Arc::get_mut(&mut vmm).unwrap().set_sleep_options(true, 1);
    vmm
}

fn setup_sleep_guest(vmm: &Firecracker, id: Uuid) {
    let (profile, config) = profile_and_config(vmm);
    let StartMode::Warm { warmup, .. } = &profile.start else {
        unreachable!()
    };
    vmm.start_warm(id, &profile.id, warmup, &config, CreateCheck::default())
        .unwrap();
    exec(
        vmm,
        id,
        "cat /etc/machine-id >/root/before-sleep; echo present >/dev/shm/sleep-marker; (sleep 120) </dev/null >/dev/null 2>&1 & echo $! >/root/sleep-pid",
    );
    eprintln!(
        "Guest VMGenID driver bound: {}",
        vmm.sandbox_activity(id).unwrap().vmgenid
    );
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn hosted_sleep_cutover_preserves_memory_across_runtime_binaries() {
    sleep_cutover_fixture(
        "firecracker::warm::metal_tests::hosted_sleep_cutover_preserves_memory_across_runtime_binaries",
        false,
    );
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn hosted_sleep_cutover_rolls_back_after_candidate_exits() {
    sleep_cutover_fixture(
        "firecracker::warm::metal_tests::hosted_sleep_cutover_rolls_back_after_candidate_exits",
        true,
    );
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn sleeping_lease_expiry_waits_for_held_cutover_to_finish() {
    sleep_cutover_fixture(
        "firecracker::warm::metal_tests::sleeping_lease_expiry_waits_for_held_cutover_to_finish",
        false,
    );
}

fn sleep_cutover_fixture(test: &str, rollback: bool) {
    use std::os::unix::fs::MetadataExt;

    let fixture = Fixture::from_env();
    let expiring = test.ends_with("sleeping_lease_expiry_waits_for_held_cutover_to_finish");
    if let Ok(step) = env::var("PP_SLEEP_CUTOVER_TEST_STEP") {
        let id: Uuid = env::var("PP_SLEEP_CUTOVER_TEST_ID")
            .unwrap()
            .parse()
            .unwrap();
        let vmm = sleep_enabled_fixture(&fixture);
        match step.as_str() {
            "park" => {
                setup_sleep_guest(&vmm, id);
                vmm.install_hosted_lease(id, if expiring { 60 } else { 240 }, 300)
                    .unwrap();
                sleep_when_ready(&vmm, id, background_sleep_policy());
            }
            "park-executor" => {
                setup_sleep_guest(&vmm, id);
                vmm.install_hosted_lease(id, 3600, 3600).unwrap();
                let mut policy = background_sleep_policy();
                policy.max_sleep_seconds = NonZeroU32::new(3600).unwrap();
                sleep_when_ready(&vmm, id, policy);
            }
            // Leaves an image that started as a copy, for an older reader.
            "park-resleep" => {
                setup_sleep_guest(&vmm, id);
                vmm.install_hosted_lease(id, 3600, 3600).unwrap();
                let mut policy = background_sleep_policy();
                policy.max_sleep_seconds = NonZeroU32::new(3600).unwrap();
                sleep_when_ready(&vmm, id, policy);
                assert!(vmm.wake(id, false).unwrap());
                exec(&vmm, id, "echo again >/dev/shm/second-sleep");
                sleep_when_ready(&vmm, id, policy);
                assert_eq!(
                    crate::firecracker::sleep::LAST_CAPTURE.with(|value| value.take()),
                    Some(crate::firecracker::sleep::Capture::OnBase)
                );
            }
            "confirm-executor" => {
                assert!(!crate::retained_cutover_held());
                assert!(vmm.sandbox_power(id).unwrap().waiting_for_boot_confirmation);
                assert!(matches!(
                    vmm.wake(id, true),
                    Err(VmmError::BootConfirmationRequired)
                ));
                assert!(!vmm.machine(id).unwrap().alive().unwrap());
            }
            "held-executor" => {
                assert!(crate::retained_cutover_held());
                assert_eq!(
                    vmm.sandbox_power(id).unwrap().power,
                    pp_api::power::SleepState::Asleep
                );
                assert!(matches!(vmm.wake(id, true), Err(VmmError::SleepBusy)));
            }
            "held" | "held-rollback" => {
                assert!(crate::retained_cutover_held());
                assert_eq!(
                    vmm.sandbox_power(id).unwrap().power,
                    pp_api::power::SleepState::Asleep
                );
                assert!(matches!(vmm.wake(id, true), Err(VmmError::SleepBusy)));
                let vm = vmm.machine(id).unwrap();
                assert!(!vm.alive().unwrap());
                assert!(matches!(
                    vmm.set_hosted_lease(
                        id,
                        VmLease {
                            revision: 2,
                            expires_at_ms: 1
                        }
                    ),
                    Err(VmmError::SleepBusy)
                ));
                assert!(vmm.delete(id).is_err());
                if expiring {
                    let (_lease, boot_deadline) = crate::firecracker::retained::saved_lease(
                        &vm.directory,
                        crate::machine_boot_id().unwrap(),
                    )
                    .unwrap()
                    .unwrap();
                    while crate::firecracker::leases::boot_millis().unwrap() < boot_deadline {
                        thread::sleep(Duration::from_millis(100));
                        assert!(vmm.expire_sleep(&vm).unwrap());
                    }
                    assert!(vmm.expire_sleep(&vm).unwrap());
                    assert!(!vm.alive().unwrap());
                }
                if step == "held" && rollback {
                    std::process::exit(72);
                }
            }
            "unhold" if expiring => {
                assert!(vmm.wake(id, true).is_err());
                let vm = vmm.machine(id).unwrap();
                assert!(!vm.alive().unwrap());
                assert!(!vmm.expire_sleep(&vm).unwrap());
                assert!(matches!(
                    vmm.hosted_lease_status(id).unwrap(),
                    LeaseStatus::Retired { expired: true, .. }
                ));
                vmm.delete(id).unwrap();
            }
            "unhold" => {
                assert!(vmm.wake(id, false).unwrap());
                assert_eq!(vmm.sandbox_power(id).unwrap().boot, 1);
                exec(
                    &vmm,
                    id,
                    "cmp /etc/machine-id /root/before-sleep && grep -qx present /dev/shm/sleep-marker",
                );
                vmm.delete(id).unwrap();
            }
            _ => panic!("unknown sleep cutover fixture step"),
        }
        return;
    }

    let dir = tempfile::tempdir_in(&fixture.directory).unwrap();
    let previous = env::current_exe().unwrap();
    let candidate = env::var_os("PP_SLEEP_CUTOVER_PEER_TEST_BINARY")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let candidate = dir.path().join("candidate-test-binary");
            fs::copy(&previous, &candidate).unwrap();
            candidate
        });
    let previous_inode = fs::metadata(&previous).unwrap();
    let candidate_inode = fs::metadata(&candidate).unwrap();
    assert_ne!(
        (previous_inode.dev(), previous_inode.ino()),
        (candidate_inode.dev(), candidate_inode.ino())
    );

    let marker = dir.path().join("retained-cutover.json");
    let id = Uuid::new_v4();
    let run = |program: &Path, step: &str| {
        Command::new(program)
            .args(["--ignored", "--exact", test, "--nocapture"])
            .env("PP_SLEEP_CUTOVER_TEST_STEP", step)
            .env("PP_SLEEP_CUTOVER_TEST_ID", id.to_string())
            .env("PP_ADDITIONAL_RETAINED_CUTOVER_HOLD", &marker)
            .status()
            .unwrap()
    };
    assert!(run(&previous, "park").success());
    let verify = || {
        crate::firecracker::verify_sleep_cutover(&fixture.sandbox, &fixture.firecracker, true)
            .unwrap()
    };
    let before = verify();
    let sleepers: serde_json::Value = serde_json::from_str(&before).unwrap();
    assert_eq!(sleepers.as_object().unwrap().len(), 1);
    fs::write(
        &marker,
        serde_json::to_vec(&serde_json::json!({
            "operation": Uuid::new_v4(),
            "sleepers": sleepers,
        }))
        .unwrap(),
    )
    .unwrap();

    let held = run(&candidate, "held");
    if rollback {
        assert_eq!(held.code(), Some(72));
        // The original runtime can recover the same held checkpoint before
        // the executor publishes rollback or admits a guest wake.
        assert!(run(&previous, "held-rollback").success());
        fs::rename(&marker, dir.path().join("held-proven")).unwrap();
        assert_eq!(verify(), before);
    } else {
        assert!(held.success());
        fs::remove_file(&marker).unwrap();
    }
    assert_eq!(verify(), before);
    assert!(run(if rollback { &previous } else { &candidate }, "unhold").success());
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn sleep_image_preserves_memory_patterns_across_three_wakes() {
    let fixture = Fixture::from_env();
    let vmm = sleep_enabled_fixture(&fixture);
    let _subscriber = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(std::io::stderr)
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .finish(),
    );

    for (memory_mib, warm, patterns) in [
        (1024, false, false),
        (2048, false, true),
        (1024, true, true),
    ] {
        let (mut profile, mut config) = profile_and_config(&vmm);
        profile.resources.memory_mb = NonZeroU32::new(memory_mib).unwrap();
        config.resources.memory_mb = profile.resources.memory_mb;
        let id = if warm {
            let StartMode::Warm { warmup, .. } = &mut profile.start else {
                unreachable!()
            };
            warmup.push(vec![
                "/bin/sh".into(),
                "-ec".into(),
                "dd if=/dev/urandom of=/dev/shm/template-memory bs=1M count=8 status=none; sha256sum /dev/shm/template-memory >/root/template-memory.sha".into(),
            ]);
            let pool = PoolProfile {
                id: profile.id.clone(),
                slot: vmm.warm.prepare_profile(&vmm, &profile, false).unwrap(),
                target: 1,
            };
            assert!(matches!(
                refill_one(&vmm, &pool, false).unwrap(),
                Refill::Added
            ));
            let id = Uuid::new_v4();
            let StartMode::Warm { warmup, .. } = &profile.start else {
                unreachable!()
            };
            vmm.start_warm(id, &profile.id, warmup, &config, CreateCheck::default())
                .unwrap();
            id
        } else {
            let id = Uuid::new_v4();
            vmm.create(id, &config).unwrap();
            vmm.start(id).unwrap();
            id
        };
        let vm = vmm.machine(id).unwrap();
        assert_eq!(vm.anonymous_sleep_memory.load(Ordering::Acquire), !warm);
        if patterns {
            exec_with_timeout(
                &vmm,
                id,
                r#"
cat >/dev/shm/check-memory.py <<'PY'
import hashlib
import mmap
import os
import signal

mib = 1024 * 1024
zero = mmap.mmap(-1, 16 * mib, flags=mmap.MAP_PRIVATE)
zero[:] = bytes(len(zero))
random = mmap.mmap(-1, 64 * mib, flags=mmap.MAP_PRIVATE)
random[:] = os.urandom(len(random))
sparse = mmap.mmap(-1, 128 * mib, flags=mmap.MAP_PRIVATE)
for pos in range(0, len(sparse), 2 * mib):
    sparse[pos:pos + 4096] = os.urandom(4096)
cleared = mmap.mmap(-1, 16 * mib, flags=mmap.MAP_PRIVATE)
cleared[:] = os.urandom(len(cleared))
cleared[:] = bytes(len(cleared))

def verify(signal_number, frame):
    with open('/dev/shm/memory-digest.tmp', 'w') as out:
        for region in (zero, random, sparse, cleared):
            print(hashlib.sha256(region).hexdigest(), file=out)
    os.replace('/dev/shm/memory-digest.tmp', '/dev/shm/memory-digest')

signal.signal(signal.SIGUSR1, verify)
verify(None, None)
while True:
    signal.pause()
PY
nohup python3 /dev/shm/check-memory.py >/dev/shm/memory-log 2>&1 </dev/null &
echo $! >/dev/shm/memory-pid
while ! test -s /dev/shm/memory-digest; do
    kill -0 "$(cat /dev/shm/memory-pid)" || { cat /dev/shm/memory-log; exit 1; }
    sleep 0.1
done
mv /dev/shm/memory-digest /dev/shm/memory-expected
"#,
                20_000,
            );
        }
        for cycle in 1..=if patterns { 3 } else { 2 } {
            sleep_when_ready(&vmm, id, background_sleep_policy());
            let stat = fs::metadata(vm.root().join("sleep-memory")).unwrap();
            assert_eq!(stat.len(), u64::from(memory_mib) * MIB);
            assert!(stat.blocks() * 512 < stat.len());
            eprintln!(
                "sleep memory allocation: warm={warm} patterns={patterns} cycle={cycle} logical={} stored={}",
                stat.len(),
                stat.blocks() * 512
            );
            if !patterns && cycle == 2 {
                // Both release tags used the same format-1 whole-file digest.
                crate::firecracker::sleep::write_format_one_for_test(&vm);
            }
            assert!(vmm.wake(id, false).unwrap());
            assert_eq!(vmm.sandbox_power(id).unwrap().boot, 1);
            assert!(!vm.anonymous_sleep_memory.load(Ordering::Acquire));
            if warm {
                exec(&vmm, id, "sha256sum -c /root/template-memory.sha");
            }
            if patterns {
                exec_with_timeout(
                    &vmm,
                    id,
                    r#"
test ! -e /dev/shm/memory-digest
kill -USR1 "$(cat /dev/shm/memory-pid)"
while ! test -s /dev/shm/memory-digest; do sleep 0.1; done
cmp /dev/shm/memory-digest /dev/shm/memory-expected
rm /dev/shm/memory-digest
"#,
                    20_000,
                );
            }
        }
        vmm.delete(id).unwrap();
    }
}

// Compares every page of a paused guest with its new sleep image. Returns how
// many of the pages hold data. Reading guest memory caches the holes of a base.
fn assert_image_matches_guest(vm: &Machine) -> u64 {
    use std::os::unix::fs::FileExt;

    let memory_mib = vm.record.config.resources.memory_mb.get();
    let image = fs::File::open(vm.root().join("sleep-memory")).unwrap();
    let processes = cgroup_root()
        .join(vm.record.id.to_string())
        .join("cgroup.procs");
    let processes = fs::read_to_string(processes).unwrap();
    let pid = processes.lines().next().unwrap();
    let maps = fs::read_to_string(format!("/proc/{pid}/maps")).unwrap();
    let memory = fs::File::open(format!("/proc/{pid}/mem")).unwrap();
    let total = u64::from(memory_mib) * MIB;
    let low = total.min(3072 * MIB);
    let (mut offset, mut data_pages) = (0, 0);
    for len in [low, total - low].into_iter().filter(|len| *len > 0) {
        // Linux may merge the two slots into one mapping. The first slot is
        // mapped first, so it then has the higher host address.
        let start = maps
            .lines()
            .find_map(|line| {
                let (start, end) = line.split_whitespace().next()?.split_once('-')?;
                let start = u64::from_str_radix(start, 16).ok()?;
                let end = u64::from_str_radix(end, 16).ok()?;
                match end - start {
                    size if size == len => Some(start),
                    size if size == total && offset == 0 => Some(end - low),
                    size if size == total => Some(start),
                    _ => None,
                }
            })
            .unwrap_or_else(|| panic!("no {len} byte mapping\n{maps}"));
        let (mut source, mut saved) = (vec![0; MIB as usize], vec![0; MIB as usize]);
        for at in (0..len).step_by(MIB as usize) {
            memory.read_exact_at(&mut source, start + at).unwrap();
            image.read_exact_at(&mut saved, offset + at).unwrap();
            for (page, (source, saved)) in source.chunks(4096).zip(saved.chunks(4096)).enumerate() {
                assert!(
                    source == saved,
                    "{memory_mib} MiB guest differs at {}",
                    offset + at + page as u64 * 4096
                );
                data_pages += u64::from(source.iter().any(|byte| *byte != 0));
            }
        }
        offset += len;
    }
    data_pages
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn sleep_image_matches_source_memory_when_a_slot_ends_untouched() {
    use crate::firecracker::sleep::{Capture, HOLD_SAVED_SOURCE, LAST_CAPTURE};

    let fixture = Fixture::from_env();
    let vmm = sleep_enabled_fixture(&fixture);
    // The kernel never touches the reserved 2 MiB. Above 3 GiB it ends the
    // first of two memory slots, which Firecracker 1.14.1 saves incorrectly.
    for (memory_mib, reserved, capture) in [
        (1024, "memmap=2M$1022M", Capture::Fresh),
        (3584, "memmap=2M$3070M", Capture::Full),
    ] {
        let (_, mut config) = profile_and_config(&vmm);
        config.resources.memory_mb = NonZeroU32::new(memory_mib).unwrap();
        config.image.kernel_args.push(reserved.into());
        let id = Uuid::new_v4();
        vmm.create(id, &config).unwrap();
        vmm.start(id).unwrap();
        let vm = vmm.machine(id).unwrap();
        exec(&vmm, id, "grep -q memmap=2M /proc/cmdline");

        HOLD_SAVED_SOURCE.with(|value| value.set(true));
        let deadline = Instant::now() + Duration::from_secs(60);
        while let Err(
            VmmError::SleepBusy | VmmError::SleepStorageBusy | VmmError::IdleSleepRefused(_),
        ) = vmm.sleep(id, sleep_policy())
        {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(250));
        }
        HOLD_SAVED_SOURCE.with(|value| value.set(false));
        assert_eq!(LAST_CAPTURE.with(|value| value.take()), Some(capture));

        assert!(assert_image_matches_guest(&vm) > 1000);
        drop(vm);
        let _ = vmm.delete(id);
    }
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn sleep_image_capture_guards_hold_across_restart_and_swap() {
    use crate::firecracker::sleep::{
        CAPTURE_TIME_USED, CHANGE_LOADED_IMAGE, Capture, HOLD_SAVED_SOURCE, LAST_CAPTURE,
        PAUSE_SAVE_TEST, SaveTestGate,
    };
    use pp_api::power::{IdleSleepRefusal, SleepState};

    let captured = || LAST_CAPTURE.with(|value| value.take());
    let fixture = Fixture::from_env();
    let node = sleep_enabled_fixture(&fixture);
    let warm = Uuid::new_v4();
    setup_sleep_guest(&node, warm);
    let cold = Uuid::new_v4();
    let (_, config) = profile_and_config(&node);
    node.create(cold, &config).unwrap();
    node.start(cold).unwrap();
    exec(&node, cold, "echo present >/dev/shm/sleep-marker");
    let marker = "grep -qx present /dev/shm/sleep-marker";

    // A capture that runs out of time leaves the guest running.
    CAPTURE_TIME_USED.with(|value| value.set(Duration::from_secs(600)));
    let slow = node.sleep(cold, background_sleep_policy());
    CAPTURE_TIME_USED.with(|value| value.set(Duration::ZERO));
    assert!(matches!(slow, Err(VmmError::SleepStorageBusy)), "{slow:?}");
    assert_eq!(node.power(cold).unwrap().power, SleepState::Awake);
    exec(&node, cold, marker);

    // A disk slower than the pause budget may use the time its lease leaves.
    node.install_hosted_lease(cold, 600, 660).unwrap();
    CAPTURE_TIME_USED.with(|value| value.set(Duration::from_secs(60)));
    sleep_when_ready(&node, cold, background_sleep_policy());
    CAPTURE_TIME_USED.with(|value| value.set(Duration::ZERO));
    assert!(node.wake(cold, false).unwrap());
    exec(&node, cold, marker);
    node.delete(cold).unwrap();
    let cold = Uuid::new_v4();
    node.create(cold, &config).unwrap();
    node.start(cold).unwrap();
    exec(&node, cold, "echo present >/dev/shm/sleep-marker");

    // An automatic sleep also stops at its cutoff, long before the lease ends.
    node.install_hosted_lease(cold, 600, 660).unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    let refused = loop {
        let attempt = crate::IdleSleepAttempt {
            number: crate::create_clock_us(),
            lease_cutoff_ms: Some(crate::unix_millis().unwrap() + 80_000),
        };
        captured();
        CAPTURE_TIME_USED.with(|value| value.set(Duration::from_secs(70)));
        let result = node.idle_sleep(cold, background_sleep_policy(), attempt);
        CAPTURE_TIME_USED.with(|value| value.set(Duration::ZERO));
        // Only an attempt that reached the capture tests the cutoff.
        if captured().is_some() || Instant::now() > deadline {
            break result;
        }
        thread::sleep(Duration::from_millis(250));
    };
    assert!(
        matches!(
            refused,
            Err(VmmError::IdleSleepRefused(
                pp_api::power::IdleSleepRefusal::CaptureFailed
            ))
        ),
        "{refused:?}"
    );
    assert_eq!(node.power(cold).unwrap().power, SleepState::Awake);
    exec(&node, cold, marker);
    node.delete(cold).unwrap();
    let cold = Uuid::new_v4();
    node.create(cold, &config).unwrap();
    node.start(cold).unwrap();
    exec(&node, cold, "echo present >/dev/shm/sleep-marker");

    // Swap allowed after launch means a missing page may hold data.
    let vm = node.machine(cold).unwrap();
    let limit = cgroup_root()
        .join(vm.record.id.to_string())
        .join("memory.swap.max");
    fs::write(&limit, "max").unwrap();
    captured();
    sleep_when_ready(&node, cold, background_sleep_policy());
    assert_eq!(captured(), Some(Capture::Full));
    assert!(node.wake(cold, true).unwrap());
    exec(&node, cold, marker);
    node.delete(cold).unwrap();

    // A save interrupted by a request still lowers the speed estimate, and
    // swap allowed during a save makes its image unusable.
    let cold = Uuid::new_v4();
    node.create(cold, &config).unwrap();
    node.start(cold).unwrap();
    exec(&node, cold, "echo present >/dev/shm/sleep-marker");
    let vm = node.machine(cold).unwrap();
    let rate = || node.sleep_writer.lock().unwrap().rate(1040, Instant::now());
    let limit = cgroup_root()
        .join(vm.record.id.to_string())
        .join("memory.swap.max");
    for swap in [true, false] {
        assert_eq!(rate(), 125);
        let (entered, saving) = std::sync::mpsc::channel();
        let (release, proceed) = std::sync::mpsc::channel();
        let attempt = crate::IdleSleepAttempt {
            number: crate::create_clock_us(),
            lease_cutoff_ms: None,
        };
        thread::scope(|scope| {
            let capture = scope.spawn(|| {
                PAUSE_SAVE_TEST.with(|slot| {
                    *slot.borrow_mut() = Some(SaveTestGate {
                        entered,
                        release: proceed,
                    })
                });
                // Only an attempt that reaches the save tests this.
                let deadline = Instant::now() + Duration::from_secs(35);
                loop {
                    let result = node.idle_sleep(cold, background_sleep_policy(), attempt);
                    let busy = matches!(
                        result,
                        Err(VmmError::IdleSleepRefused(IdleSleepRefusal::CpuBusy))
                    );
                    if !busy || Instant::now() > deadline {
                        break result;
                    }
                    thread::sleep(Duration::from_millis(250));
                }
            });
            saving.recv_timeout(Duration::from_secs(40)).unwrap();
            if swap {
                fs::write(&limit, "max").unwrap();
            } else {
                thread::sleep(Duration::from_secs(5));
                node.cancel_idle_sleep(cold, attempt.number).unwrap();
            }
            release.send(()).unwrap();
            assert!(capture.join().unwrap().is_err());
        });
        fs::write(&limit, "0").unwrap();
        assert_eq!(node.power(cold).unwrap().power, SleepState::Awake);
        exec(&node, cold, marker);
    }
    assert!(rate() < 125, "the slow save was not measured");

    // The whole guest size is reserved while its memory is being saved.
    let before = node.snapshot_disk_mib.load(Ordering::Acquire);
    let (entered, saving) = std::sync::mpsc::channel();
    let (release, proceed) = std::sync::mpsc::channel();
    thread::scope(|scope| {
        let capture = scope.spawn(|| {
            PAUSE_SAVE_TEST.with(|slot| {
                *slot.borrow_mut() = Some(SaveTestGate {
                    entered,
                    release: proceed,
                })
            });
            sleep_when_ready(&node, cold, background_sleep_policy());
            captured()
        });
        saving.recv_timeout(Duration::from_secs(40)).unwrap();
        let reserved = node.snapshot_disk_mib.load(Ordering::Acquire) - before;
        // The previous release can start this sandbox if the host stops now.
        let journal = fs::read(vm.directory.join("sleep.json")).unwrap();
        let journal: serde_json::Value = serde_json::from_slice(&journal).unwrap();
        assert_eq!(journal["phase"], "capturing");
        assert_eq!(journal["compatibility"]["checkpoint_format"], 1);
        release.send(()).unwrap();
        assert_eq!(
            reserved,
            u64::from(config.resources.memory_mb.get()) + 16,
            "sleep must reserve the full guest size"
        );
        assert_eq!(capture.join().unwrap(), Some(Capture::Fresh));
    });
    let first_image = vm.sleep_image_mib.load(Ordering::Acquire);
    assert!(first_image < u64::from(config.resources.memory_mb.get()));

    // An image changed while it loads is refused and never resumed.
    CHANGE_LOADED_IMAGE.with(|value| value.set(true));
    let changed = node.wake(cold, false);
    CHANGE_LOADED_IMAGE.with(|value| value.set(false));
    assert!(changed.is_err(), "{changed:?}");
    assert!(!vm.alive().unwrap());
    assert_eq!(node.power(cold).unwrap().power, SleepState::Asleep);
    // Only its timestamp changed, so the next full check accepts it.
    assert!(node.wake(cold, false).unwrap());
    exec(&node, cold, marker);

    // The live VM still maps the first image while the second one exists.
    HOLD_SAVED_SOURCE.with(|value| value.set(true));
    let deadline = Instant::now() + Duration::from_secs(60);
    while let Err(
        VmmError::SleepBusy | VmmError::SleepStorageBusy | VmmError::IdleSleepRefused(_),
    ) = node.sleep(cold, background_sleep_policy())
    {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(250));
    }
    HOLD_SAVED_SOURCE.with(|value| value.set(false));
    let second_image = fs::metadata(vm.root().join("sleep-memory"))
        .unwrap()
        .blocks()
        * 512
        / MIB;
    assert!(
        vm.sleep_image_mib.load(Ordering::Acquire) >= first_image + second_image,
        "the mapped image must stay charged until its VM exits"
    );
    drop(vm);
    let _ = node.delete(cold);

    // A clone found again after a restart has memory only in its template.
    drop(node);
    let node = sleep_enabled_fixture(&fixture);
    let vm = node.machine(warm).unwrap();
    assert!(vm.alive().unwrap());
    captured();
    sleep_when_ready(&node, warm, background_sleep_policy());
    assert_eq!(captured(), Some(Capture::Full));
    assert!(node.wake(warm, false).unwrap());
    exec(&node, warm, marker);
    exec(&node, warm, "cmp /etc/machine-id /root/before-sleep");
    node.delete(warm).unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn sleep_image_refuses_zero_data_written_into_a_hole() {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::FileExt;

    let fixture = Fixture::from_env();
    let vmm = sleep_enabled_fixture(&fixture);
    let (_, config) = profile_and_config(&vmm);
    let id = Uuid::new_v4();
    vmm.create(id, &config).unwrap();
    vmm.start(id).unwrap();
    let vm = vmm.machine(id).unwrap();
    sleep_when_ready(&vmm, id, sleep_policy());
    let file = OpenOptions::new()
        .write(true)
        .open(vm.root().join("sleep-memory"))
        .unwrap();
    // SAFETY: the open descriptor refers to the regular memory image.
    let hole = unsafe { libc::lseek(file.as_raw_fd(), 0, libc::SEEK_HOLE) };
    assert!(hole >= 0 && (hole as u64) + 4096 <= file.metadata().unwrap().len());
    file.write_all_at(&[0; 4096], hole as u64).unwrap();
    file.sync_all().unwrap();
    assert!(matches!(
        vmm.wake(id, false),
        Err(VmmError::WakeMemoryLossRequired)
    ));
    assert!(!vm.alive().unwrap());
    vmm.delete(id).unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn a_sleeper_survives_a_restart_with_sleep_off() {
    let fixture = Fixture::from_env();
    let vmm = sleep_enabled_fixture(&fixture);
    let id = Uuid::new_v4();
    setup_sleep_guest(&vmm, id);
    sleep_when_ready(&vmm, id, background_sleep_policy());
    drop(vmm);

    let mut vmm = fixture.open();
    Arc::get_mut(&mut vmm).unwrap().set_sleep_options(false, 1);
    // The server asks this before it offers a request the way to wake a sandbox.
    assert!(vmm.sleep_available());
    let asleep = pp_api::power::SleepState::Asleep;
    assert_eq!(vmm.sandbox_power(id).unwrap().power, asleep);
    assert_eq!(vmm.power_inventory().unwrap().sleeping[&id], asleep);
    assert!(vmm.wake(id, false).unwrap());
    assert_eq!(
        exec(&vmm, id, "cat /dev/shm/sleep-marker").trim(),
        "present"
    );
    assert!(!vmm.sleep_available());
    assert!(vmm.sleep(id, sleep_policy()).is_err());
    vmm.delete(id).unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn sleep_wake_preserves_memory_identity_and_disk() {
    let fixture = Fixture::from_env();
    let vmm = sleep_enabled_fixture(&fixture);
    let id = Uuid::new_v4();
    setup_sleep_guest(&vmm, id);
    let vm = vmm.machine(id).unwrap();
    let started = vmm.install_hosted_lease(id, 180, 240).unwrap();
    assert!(matches!(
        vmm.sleep(
            id,
            pp_profile::SleepPolicy {
                enabled: false,
                ..background_sleep_policy()
            }
        ),
        Err(VmmError::SleepBusy)
    ));
    let (entered, saving) = std::sync::mpsc::channel();
    let (release, proceed) = std::sync::mpsc::channel();
    thread::scope(|scope| {
        let save = scope.spawn(|| {
            crate::firecracker::sleep::PAUSE_SAVE_TEST.with(|gate| {
                *gate.borrow_mut() = Some(crate::firecracker::sleep::SaveTestGate {
                    entered,
                    release: proceed,
                });
            });
            vmm.sleep(id, background_sleep_policy())
        });
        saving.recv_timeout(Duration::from_secs(20)).unwrap();
        let (reply, renewed) = std::sync::mpsc::channel();
        let renew_vmm = Arc::clone(&vmm);
        scope.spawn(move || {
            let _ = reply.send(renew_vmm.set_hosted_lease(
                id,
                VmLease {
                    revision: 2,
                    expires_at_ms: started + 200_000,
                },
            ));
        });
        let result = renewed.recv_timeout(Duration::from_secs(3));
        release.send(()).unwrap();
        assert!(matches!(result, Ok(Ok(true))));
        assert!(matches!(save.join().unwrap(), Err(VmmError::SleepBusy)));
    });
    let original = fs::metadata(vm.root().join(rootfs::UPPER)).unwrap().ino();
    let disk_reservation = vm.reserved_disk_mib.load(Ordering::Acquire);
    thread::scope(|scope| {
        let other_capture = vmm.sleep_writer.lock().unwrap();
        let explicit = scope.spawn(|| vmm.sleep(id, background_sleep_policy()));
        wait_for(|| vmm.sandbox_power(id).unwrap().power == pp_api::power::SleepState::Sleeping);
        // Both activity samples finish before this competing capture releases
        // the writer. Explicit sleep must wait instead of refusing.
        thread::sleep(Duration::from_secs(2));
        assert!(!explicit.is_finished());
        drop(other_capture);
        explicit.join().unwrap().unwrap();
    });
    assert!(vmm.wake(id, false).unwrap());
    // The first command after every rolled-back capture must reach the guest.
    for attempt in 0..12 {
        let result = loop {
            crate::firecracker::sleep::FAIL_SLEEP_SAVE.with(|inject| inject.set(true));
            let result = vmm.sleep(id, background_sleep_policy());
            crate::firecracker::sleep::FAIL_SLEEP_SAVE.with(|inject| inject.set(false));
            exec(&vmm, id, "echo ran >>/dev/shm/after-rollback");
            if !matches!(
                result,
                Err(VmmError::SleepBusy | VmmError::IdleSleepRefused(_))
            ) {
                break result;
            }
        };
        assert!(
            matches!(result, Err(VmmError::SleepStorageBusy)),
            "{attempt}: {result:?}"
        );
        assert_eq!(
            vmm.sandbox_power(id).unwrap().power,
            pp_api::power::SleepState::Awake
        );
    }
    exec(&vmm, id, "grep -qx present /dev/shm/sleep-marker");
    assert!(matches!(
        vmm.sleep(id, sleep_policy()),
        Err(VmmError::IdleSleepRefused(
            pp_api::power::IdleSleepRefusal::Background
        ))
    ));
    thread::scope(|scope| {
        let capture = scope.spawn(|| vmm.sleep(id, background_sleep_policy()));
        wait_for(|| vmm.sandbox_power(id).unwrap().power == pp_api::power::SleepState::Sleeping);
        assert!(matches!(vmm.wake(id, false), Err(VmmError::SleepBusy)));
        assert!(matches!(capture.join().unwrap(), Err(VmmError::SleepBusy)));
    });
    assert!(vm.alive().unwrap());
    for _ in 0..2 {
        sleep_when_ready(&vmm, id, background_sleep_policy());
        assert!(!vm.alive().unwrap());
        assert_eq!(
            vm.reserved_disk_mib.load(Ordering::Acquire),
            disk_reservation
        );
        assert!(vm.sleep_image_mib.load(Ordering::Acquire) > 0);
        assert_eq!(
            vmm.sandbox_power(id).unwrap().power,
            pp_api::power::SleepState::Asleep
        );
        assert_eq!(
            fs::metadata(vm.root().join("sleep-memory"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert!(!vmm.inventory().unwrap().contains(&id));
        thread::scope(|scope| {
            let wake = scope.spawn(|| vmm.wake(id, false));
            wait_for(|| vmm.sandbox_power(id).unwrap().power == pp_api::power::SleepState::Waking);
            assert!(matches!(vmm.wake(id, false), Err(VmmError::SleepBusy)));
            assert!(wake.join().unwrap().unwrap());
        });
        let now = crate::unix_millis().unwrap() / 1000;
        let guest_now: u64 = exec(&vmm, id, "date +%s").trim().parse().unwrap();
        assert!(guest_now.abs_diff(now) < 5, "guest clock was not corrected");
        assert_eq!(vmm.sandbox_power(id).unwrap().boot, 1);
        assert!(!vm.root().join("sleep-memory").exists());
        assert!(!vm.root().join("sleep-vmstate").exists());
        assert_eq!(
            fs::metadata(vm.root().join(rootfs::UPPER)).unwrap().ino(),
            original
        );
        exec(
            &vmm,
            id,
            "cmp /etc/machine-id /root/before-sleep && grep -qx present /dev/shm/sleep-marker && kill -0 $(cat /root/sleep-pid)",
        );
    }
    vmm.delete(id).unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn idle_sleep_refuses_disk_pressure_and_aborts_for_a_waiting_request() {
    use pp_api::power::{IdleSleepRefusal, SleepState};
    let fixture = Fixture::from_env();
    let vmm = sleep_enabled_fixture(&fixture);
    let id = Uuid::new_v4();
    setup_sleep_guest(&vmm, id);
    let attempt = || crate::IdleSleepAttempt {
        number: crate::create_clock_us(),
        lease_cutoff_ms: None,
    };

    vmm.snapshot_disk_mib.store(u64::MAX / 2, Ordering::Release);
    assert!(matches!(
        vmm.idle_sleep(id, background_sleep_policy(), attempt()),
        Err(VmmError::IdleSleepRefused(IdleSleepRefusal::DiskSpace))
    ));
    vmm.snapshot_disk_mib.store(0, Ordering::Release);
    assert_eq!(vmm.power(id).unwrap().power, SleepState::Awake);
    assert!(!crate::firecracker::sleep::has_marker(&vmm.machine(id).unwrap().directory).unwrap());

    use crate::firecracker::sleep::{
        FAIL_IDLE_DIGEST, PAUSE_COMMIT_TEST, PAUSE_SAVE_TEST, STALE_IDLE_REPORT, SaveTestGate,
    };
    // The first seconds after a boot can look busy.
    let quiet = |mut sleep: Box<dyn FnMut() -> Result<(), VmmError> + '_>| {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            match sleep() {
                Err(VmmError::IdleSleepRefused(IdleSleepRefusal::CpuBusy))
                    if Instant::now() < deadline =>
                {
                    thread::sleep(Duration::from_millis(250));
                }
                result => return result,
            }
        }
    };
    let stale = quiet(Box::new(|| {
        STALE_IDLE_REPORT.with(|value| value.set(true));
        let stale = vmm.idle_sleep(id, background_sleep_policy(), attempt());
        STALE_IDLE_REPORT.with(|value| value.set(false));
        stale
    }));
    assert!(matches!(
        stale,
        Err(VmmError::IdleSleepRefused(
            IdleSleepRefusal::ActivityUnknown
        ))
    ));

    for before_commit in [false, true] {
        let (entered, capture_paused) = std::sync::mpsc::channel();
        let (release, proceed) = std::sync::mpsc::channel();
        // Every try is a new attempt, so the test cancels the one at the gate.
        let running = std::sync::atomic::AtomicU64::new(0);
        thread::scope(|scope| {
            let capture = scope.spawn(|| {
                let gate = SaveTestGate {
                    entered,
                    release: proceed,
                };
                if before_commit {
                    PAUSE_COMMIT_TEST.with(|slot| *slot.borrow_mut() = Some(gate));
                } else {
                    FAIL_IDLE_DIGEST.with(|value| value.set(true));
                    PAUSE_SAVE_TEST.with(|slot| *slot.borrow_mut() = Some(gate));
                }
                quiet(Box::new(|| {
                    let attempt = attempt();
                    running.store(attempt.number, Ordering::Release);
                    vmm.idle_sleep(id, background_sleep_policy(), attempt)
                }))
            });
            if let Err(error) = capture_paused.recv_timeout(Duration::from_secs(70)) {
                drop(release);
                let result = capture.join().unwrap();
                panic!("sleep did not reach the pause gate: {error}; result: {result:?}");
            }
            vmm.cancel_idle_sleep(id, running.load(Ordering::Acquire))
                .unwrap();
            release.send(()).unwrap();
            assert!(matches!(
                capture.join().unwrap(),
                Err(VmmError::IdleSleepRefused(IdleSleepRefusal::Request))
            ));
        });
        assert_eq!(vmm.power(id).unwrap().power, SleepState::Awake);
    }

    exec(&vmm, id, "grep -qx present /dev/shm/sleep-marker");
    let (entered, saving) = std::sync::mpsc::channel();
    let (release, proceed) = std::sync::mpsc::channel();
    thread::scope(|scope| {
        let capture = scope.spawn(|| {
            PAUSE_SAVE_TEST.with(|slot| {
                *slot.borrow_mut() = Some(SaveTestGate {
                    entered,
                    release: proceed,
                })
            });
            quiet(Box::new(|| {
                vmm.idle_sleep(id, background_sleep_policy(), attempt())
            }))
        });
        if let Err(error) = saving.recv_timeout(Duration::from_secs(70)) {
            drop(release);
            let result = capture.join().unwrap();
            panic!("sleep did not reach the save gate: {error}; result: {result:?}");
        }
        // Another sandbox starts waking after this capture has paused.
        vmm.wake_queue.lock().unwrap().active = 1;
        release.send(()).unwrap();
        let result = capture.join().unwrap();
        vmm.wake_queue.lock().unwrap().active = 0;
        result.unwrap();
    });
    assert_eq!(vmm.power(id).unwrap().power, SleepState::Asleep);
    assert!(vmm.wake(id, false).unwrap());
    exec(&vmm, id, "grep -qx present /dev/shm/sleep-marker");
    vmm.delete(id).unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn sleep_wake_activity_sampling_does_not_delay_requests() {
    let fixture = Fixture::from_env();
    let vmm = sleep_enabled_fixture(&fixture);
    let id = Uuid::new_v4();
    setup_sleep_guest(&vmm, id);
    thread::scope(|scope| {
        let sampling = scope.spawn(|| vmm.sandbox_activity(id).unwrap());
        thread::sleep(Duration::from_millis(100));
        assert_eq!(exec(&vmm, id, "printf ready"), "ready");
        assert!(!sampling.is_finished(), "exec waited for the CPU sample");
        assert!(sampling.join().unwrap().cpu_busy_percent.is_some());
    });
    vmm.delete(id).unwrap();
}

// Run with a guest image from a release that has no sleep messages.
#[test]
#[ignore = "requires KVM and a guest image from runtime alpha.23"]
fn older_guest_without_sleep_support_stays_awake() {
    let fixture = Fixture::from_env();
    let vmm = sleep_enabled_fixture(&fixture);
    let id = Uuid::new_v4();
    let (profile, config) = profile_and_config(&vmm);
    let StartMode::Warm { warmup, .. } = &profile.start else {
        unreachable!()
    };
    vmm.start_warm(id, &profile.id, warmup, &config, CreateCheck::default())
        .unwrap();
    vmm.install_hosted_lease(id, 180, 240).unwrap();
    for _ in 0..3 {
        assert!(matches!(
            vmm.sleep(id, background_sleep_policy()),
            Err(VmmError::SleepUnavailable)
        ));
        assert!(matches!(
            vmm.sandbox_activity(id),
            Err(VmmError::SleepUnavailable)
        ));
        assert_eq!(exec(&vmm, id, "printf awake"), "awake");
    }
    assert!(vmm.machine(id).unwrap().sleep_state().is_none());
    vmm.delete(id).unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn sleep_wake_recovers_at_durable_boundaries() {
    const CASE: &str = "firecracker::warm::metal_tests::sleep_wake_recovers_at_durable_boundaries";
    let fixture = Fixture::from_env();
    if let Ok(id) = env::var("PP_SLEEP_TEST_ID") {
        let id = id.parse().unwrap();
        let vmm = sleep_enabled_fixture(&fixture);
        let _reaper = vmm.start_exit_reaper().unwrap();
        setup_sleep_guest(&vmm, id);
        if !matches!(
            env::var("PP_SLEEP_TEST_FAULT").as_deref(),
            Ok("paused" | "sparsified" | "commit_abort")
        ) {
            vmm.install_hosted_lease(id, 180, 240).unwrap();
        }
        sleep_when_ready(&vmm, id, background_sleep_policy());
        vmm.wake(id, false).unwrap();
        panic!("fault was not reached");
    }
    for (point, power) in [
        ("paused", pp_api::power::SleepState::Awake),
        ("sparsified", pp_api::power::SleepState::Awake),
        ("commit_abort", pp_api::power::SleepState::Awake),
        ("saved", pp_api::power::SleepState::Asleep),
        ("loaded", pp_api::power::SleepState::Asleep),
        ("consumed_names_present", pp_api::power::SleepState::Asleep),
        ("consumed", pp_api::power::SleepState::Failed),
        ("resumed", pp_api::power::SleepState::Failed),
    ] {
        let id = Uuid::new_v4();
        let status = Command::new(env::current_exe().unwrap())
            .args(["--ignored", "--exact", CASE, "--nocapture"])
            .env("PP_SLEEP_TEST_FAULT", point)
            .env("PP_SLEEP_TEST_ID", id.to_string())
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(72), "{point}");
        if power == pp_api::power::SleepState::Awake {
            // The previous release can start this sandbox from its disk.
            let journal = fs::read_dir(fixture.jails())
                .unwrap()
                .find_map(|entry| fs::read(entry.unwrap().path().join("sleep.json")).ok())
                .expect("sleep journal");
            let journal: serde_json::Value = serde_json::from_slice(&journal).unwrap();
            assert_eq!(journal["phase"], "capturing", "{point}");
            assert_eq!(journal["compatibility"]["checkpoint_format"], 1, "{point}");
        }
        let vmm = sleep_enabled_fixture(&fixture);
        let _reaper = vmm.start_exit_reaper().unwrap();
        assert_eq!(vmm.sandbox_power(id).unwrap().power, power, "{point}");
        match power {
            pp_api::power::SleepState::Asleep => assert!(vmm.wake(id, false).unwrap()),
            pp_api::power::SleepState::Failed => {
                let vm = vmm.machine(id).unwrap();
                assert!(!vm.alive().unwrap(), "{point}");
                assert!(!vm.root().join("sleep-memory").exists());
                assert!(!vm.root().join("sleep-vmstate").exists());
                assert!(matches!(
                    vmm.wake(id, false),
                    Err(VmmError::WakeMemoryLossRequired)
                ));
                assert!(!vmm.wake(id, true).unwrap());
                assert_eq!(vmm.sandbox_power(id).unwrap().boot, 2);
            }
            pp_api::power::SleepState::Awake => {}
            _ => unreachable!(),
        }
        exec(&vmm, id, "cmp /etc/machine-id /root/before-sleep");
        vmm.delete(id).unwrap();
    }
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn sleep_wake_controls_cannot_resume_committed_source() {
    let fixture = Fixture::from_env();
    let vmm = sleep_enabled_fixture(&fixture);
    let id = Uuid::new_v4();
    setup_sleep_guest(&vmm, id);
    vmm.install_hosted_lease(id, 180, 240).unwrap();
    let vm = vmm.machine(id).unwrap();

    crate::firecracker::sleep::HOLD_SAVED_SOURCE.with(|held| held.set(true));
    let capture = vmm.sleep(id, background_sleep_policy());
    crate::firecracker::sleep::HOLD_SAVED_SOURCE.with(|held| held.set(false));
    assert!(
        matches!(capture, Err(VmmError::Driver(message)) if message == "injected sleep teardown failure")
    );
    assert!(vm.alive().unwrap());
    assert!(crate::firecracker::sleep::has_marker(&vm.directory).unwrap());

    for (label, result) in [
        ("start", vmm.start_checked(id, CreateCheck::default())),
        ("pause", vmm.pause(id)),
        ("resume", vmm.resume(id)),
        ("snapshot", vmm.snapshot(id).map(drop)),
        ("backup capture", vmm.capture_disk(id).map(drop)),
        ("guest", vmm.guest(id, pp_guest::Request::Health).map(drop)),
        (
            "attach watchdog",
            vmm.install_hosted_lease(id, 30, 60).map(drop),
        ),
        ("wake while the source lives", vmm.wake(id, false).map(drop)),
    ] {
        assert!(result.is_err(), "{label} reached a committed source");
        assert_eq!(
            vm.state(CreateCheck::default(), Duration::from_secs(3))
                .unwrap(),
            "Paused"
        );
    }
    for (method, path) in [
        ("PATCH", "/vm"),
        ("PUT", "/snapshot/create"),
        ("PUT", "/snapshot/load"),
        ("PUT", "/actions"),
    ] {
        assert_eq!(
            vm.api(method, path, serde_json::Value::Null)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    fs::write(vm.directory.join("backup-pause.json"), b"null").unwrap();
    let failed = AtomicBool::new(false);
    assert!(
        crate::firecracker::backup::recover_capture_pause(
            id,
            &vm.directory,
            vm.uid(),
            "Paused",
            &failed
        )
        .unwrap()
    );
    assert_eq!(
        vm.state(CreateCheck::default(), Duration::from_secs(3))
            .unwrap(),
        "Paused"
    );
    fs::remove_file(vm.directory.join("backup-pause.json")).unwrap();

    vmm.expire_sleep(&vm).unwrap();
    assert!(!vm.alive().unwrap());
    assert_eq!(
        vmm.sandbox_power(id).unwrap().power,
        pp_api::power::SleepState::Asleep
    );
    let _reaper = vmm.start_exit_reaper().unwrap();
    let old_epoch = vmm.sandbox_power(id).unwrap().parked_at_ms.unwrap();
    crate::firecracker::sleep::FAIL_SLEEP_VERIFY.with(|fail| fail.set(true));
    assert!(matches!(vmm.wake(id, true), Err(VmmError::SleepBusy)));
    crate::firecracker::sleep::FAIL_SLEEP_VERIFY.with(|fail| fail.set(false));
    assert_eq!(
        vmm.sandbox_power(id).unwrap().power,
        pp_api::power::SleepState::Asleep
    );
    assert!(vm.root().join("sleep-memory").exists());
    crate::firecracker::sleep::DROP_WAKE_ACK.with(|drop| drop.set(true));
    assert!(matches!(vmm.wake(id, false), Err(VmmError::SleepBusy)));
    crate::firecracker::sleep::DROP_WAKE_ACK.with(|drop| drop.set(false));
    assert!(vm.alive().unwrap());
    vm.terminate().unwrap();
    // The reaper may be retiring the same VM, so a wake can be asked to retry.
    let deadline = Instant::now() + Duration::from_secs(10);
    let wake = loop {
        match vmm.wake(id, false) {
            Err(VmmError::SleepBusy) if Instant::now() < deadline => {
                eprintln!("wake raced the reaper");
                thread::sleep(Duration::from_millis(20));
            }
            result => break result,
        }
    };
    assert!(
        matches!(wake, Err(VmmError::WakeMemoryLossRequired)),
        "{wake:?}"
    );
    assert!(vmm.sandbox_power(id).unwrap().parked_at_ms.unwrap() > old_epoch);
    assert!(!vm.alive().unwrap());
    assert!(!vm.root().join("sleep-memory").exists());
    assert!(matches!(
        vmm.wake(id, false),
        Err(VmmError::WakeMemoryLossRequired)
    ));
    assert!(!vmm.wake(id, true).unwrap());
    assert_eq!(vmm.sandbox_power(id).unwrap().boot, 2);
    vmm.delete(id).unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn sleep_wake_expires_hosted_lease_and_retries_retirement() {
    let fixture = Fixture::from_env();
    let vmm = sleep_enabled_fixture(&fixture);
    let id = Uuid::new_v4();
    setup_sleep_guest(&vmm, id);
    let started = vmm.install_hosted_lease(id, 60, 90).unwrap();
    sleep_when_ready(&vmm, id, background_sleep_policy());
    let vm = vmm.machine(id).unwrap();
    let inode = fs::metadata(vm.root().join(rootfs::UPPER)).unwrap().ino();
    if env::var_os("PP_SLEEP_XFS").is_some() {
        let (_disk, layout, _) = vmm.capture_disk(id).unwrap();
        assert!(layout.bytes > 0);
    }
    let lease = VmLease {
        revision: 2,
        expires_at_ms: started + 18_000,
    };
    assert!(vmm.set_hosted_lease(id, lease).unwrap());
    while crate::unix_millis().unwrap() < lease.expires_at_ms {
        thread::sleep(Duration::from_millis(50));
    }
    // The lease ends the sandbox even before the reaper retires it.
    assert!(matches!(vmm.wake(id, true), Err(VmmError::NotFound(_))));
    assert!(!vm.alive().unwrap());
    let archive = vmm.retained_dir.join(id.to_string());
    fs::create_dir(&archive).unwrap();
    fs::write(archive.join("block-retirement"), "fixture").unwrap();
    assert!(vmm.expire_sleep(&vm).is_err());
    assert!(vm.removing.load(Ordering::Acquire));
    fs::remove_dir_all(&archive).unwrap();
    vmm.expire_sleep(&vm).unwrap();
    assert!(matches!(
        vmm.hosted_lease_status(id).unwrap(),
        LeaseStatus::Retired { expired: true, lease: Some(current) } if current == lease
    ));
    assert!(!archive.join("root/sleep-memory").exists());
    assert_eq!(
        fs::metadata(archive.join("root").join(rootfs::UPPER))
            .unwrap()
            .ino(),
        inode
    );
    if env::var_os("PP_SLEEP_XFS").is_some() {
        let (_disk, layout, _) = vmm.capture_disk(id).unwrap();
        assert!(layout.bytes > 0);
    }
    assert!(vmm.release_hosted_disk(id).unwrap());
    assert!(!archive.exists());
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn sleep_wake_renewed_hosted_lease_survives_node_exit() {
    const CASE: &str =
        "firecracker::warm::metal_tests::sleep_wake_renewed_hosted_lease_survives_node_exit";
    let fixture = Fixture::from_env();
    if let Ok(id) = env::var("PP_SLEEP_RENEW_TEST_ID") {
        let id = id.parse().unwrap();
        let vmm = sleep_enabled_fixture(&fixture);
        setup_sleep_guest(&vmm, id);
        let started = vmm.install_hosted_lease(id, 40, 180).unwrap();
        sleep_when_ready(&vmm, id, background_sleep_policy());
        assert!(vmm.wake(id, false).unwrap());
        let lease = VmLease {
            revision: 2,
            expires_at_ms: started + 170_000,
        };
        assert!(vmm.set_hosted_lease(id, lease).unwrap());
        while crate::unix_millis().unwrap() < started + 40_000 {
            thread::sleep(Duration::from_millis(50));
        }
        std::process::exit(72);
    }
    let id = Uuid::new_v4();
    let status = Command::new(env::current_exe().unwrap())
        .args(["--ignored", "--exact", CASE, "--nocapture"])
        .env("PP_SLEEP_RENEW_TEST_ID", id.to_string())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(72));
    let vmm = sleep_enabled_fixture(&fixture);
    assert!(matches!(
        vmm.hosted_lease_status(id).unwrap(),
        LeaseStatus::Retired {
            expired: false,
            lease: Some(VmLease { revision: 2, .. })
        }
    ));
    assert!(
        vmm.retained_dir
            .join(id.to_string())
            .join("root")
            .join(rootfs::UPPER)
            .is_file()
    );
    assert!(vmm.release_hosted_disk(id).unwrap());
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn sleep_wake_renews_a_lease_while_the_image_is_verified() {
    use crate::firecracker::sleep::SLOW_SLEEP_VERIFY;
    let fixture = Fixture::from_env();
    let vmm = sleep_enabled_fixture(&fixture);
    let id = Uuid::new_v4();
    setup_sleep_guest(&vmm, id);
    let started = vmm.install_hosted_lease(id, 60, 180).unwrap();
    sleep_when_ready(&vmm, id, background_sleep_policy());
    let lease = VmLease {
        revision: 2,
        expires_at_ms: started + 170_000,
    };
    thread::scope(|scope| {
        let wake = scope.spawn(|| {
            SLOW_SLEEP_VERIFY.with(|delay| delay.set(Duration::from_secs(5)));
            let woke = vmm.wake(id, false);
            SLOW_SLEEP_VERIFY.with(|delay| delay.set(Duration::ZERO));
            woke
        });
        thread::sleep(Duration::from_secs(1));
        let renewed = Instant::now();
        assert!(vmm.set_hosted_lease(id, lease).unwrap());
        assert!(renewed.elapsed() < Duration::from_secs(1));
        assert!(wake.join().unwrap().unwrap());
    });
    // The running VM enforces the renewed lease, not the one it slept with.
    assert_eq!(vmm.leases.current(id).unwrap().unwrap().0, lease);
    vmm.delete(id).unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn sleep_wake_unreadable_image_starts_from_disk() {
    use crate::firecracker::sleep::FAIL_SLEEP_VERIFY;
    let fixture = Fixture::from_env();
    let vmm = sleep_enabled_fixture(&fixture);
    let _reaper = vmm.start_exit_reaper().unwrap();
    let id = Uuid::new_v4();
    setup_sleep_guest(&vmm, id);
    vmm.install_hosted_lease(id, 120, 180).unwrap();
    sleep_when_ready(&vmm, id, background_sleep_policy());
    FAIL_SLEEP_VERIFY.with(|fail| fail.set(true));
    let started = Instant::now();
    let restored = loop {
        match vmm.wake(id, true) {
            Err(VmmError::SleepBusy) => {
                assert!(started.elapsed() < Duration::from_secs(30));
                thread::sleep(Duration::from_millis(200));
            }
            result => break result.unwrap(),
        }
    };
    FAIL_SLEEP_VERIFY.with(|fail| fail.set(false));
    assert!(!restored);
    assert!(started.elapsed() >= Duration::from_secs(20));

    // The next image starts with a new clock, so one read error is retried.
    sleep_when_ready(&vmm, id, background_sleep_policy());
    FAIL_SLEEP_VERIFY.with(|fail| fail.set(true));
    assert!(matches!(vmm.wake(id, true), Err(VmmError::SleepBusy)));
    FAIL_SLEEP_VERIFY.with(|fail| fail.set(false));
    assert!(vmm.wake(id, true).unwrap());
    vmm.delete(id).unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn sleep_wake_refuses_an_incompatible_or_expired_image() {
    let fixture = Fixture::from_env();
    let vmm = sleep_enabled_fixture(&fixture);
    let _reaper = vmm.start_exit_reaper().unwrap();
    let id = Uuid::new_v4();
    setup_sleep_guest(&vmm, id);
    for (field, value) in [
        (
            "/compatibility/host_kernel",
            serde_json::json!("another kernel"),
        ),
        ("/asleep_until_ms", serde_json::json!(1)),
    ] {
        sleep_when_ready(&vmm, id, background_sleep_policy());
        let path = vmm.machine(id).unwrap().directory.join("sleep.json");
        let mut journal: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        *journal.pointer_mut(field).unwrap() = value;
        fs::write(&path, serde_json::to_vec(&journal).unwrap()).unwrap();
        assert!(matches!(
            vmm.wake(id, false),
            Err(VmmError::WakeMemoryLossRequired)
        ));
        assert!(!vmm.wake(id, true).unwrap());
    }
    vmm.delete(id).unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn sleep_wake_after_a_host_reboot_needs_confirmation() {
    let fixture = Fixture::from_env();
    let vmm = sleep_enabled_fixture(&fixture);
    let _reaper = vmm.start_exit_reaper().unwrap();
    for hosted in [false, true] {
        let id = Uuid::new_v4();
        setup_sleep_guest(&vmm, id);
        if hosted {
            vmm.install_hosted_lease(id, 120, 180).unwrap();
        }
        sleep_when_ready(&vmm, id, background_sleep_policy());
        reboot::pretend_reboot(&vmm, id);
        if hosted {
            for allow_memory_loss in [false, true] {
                assert!(matches!(
                    vmm.wake(id, allow_memory_loss),
                    Err(VmmError::BootConfirmationRequired)
                ));
            }
        } else {
            assert!(!vmm.keep_sleeping_placement(id, reboot::first()).unwrap());
            assert!(matches!(
                vmm.wake(id, false),
                Err(VmmError::WakeMemoryLossRequired)
            ));
            assert!(!vmm.wake(id, true).unwrap());
            sleep_when_ready(&vmm, id, background_sleep_policy());
            assert!(vmm.wake(id, false).unwrap());
        }
        vmm.delete(id).unwrap();
    }
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn sleep_wake_bounds_hosted_cold_start_retries() {
    let fixture = Fixture::from_env();
    let vmm = sleep_enabled_fixture(&fixture);
    let _reaper = vmm.start_exit_reaper().unwrap();
    let id = Uuid::new_v4();
    setup_sleep_guest(&vmm, id);
    vmm.install_hosted_lease(id, 600, 900).unwrap();
    exec(&vmm, id, "echo kept >/root/on-disk; sync");
    sleep_when_ready(&vmm, id, background_sleep_policy());
    let vm = vmm.machine(id).unwrap();
    fs::remove_file(vm.root().join("sleep-memory")).unwrap();
    crate::firecracker::sleep::FAIL_COLD_WAKE.with(|inject| inject.set(true));
    for retry in [Duration::from_secs(1), Duration::from_secs(2)] {
        assert!(matches!(vmm.wake(id, true), Err(VmmError::SleepBusy)));
        assert!(matches!(vmm.wake(id, true), Err(VmmError::SleepBusy)));
        thread::sleep(retry);
    }
    let rests = |vmm: &Firecracker, seconds: u64| match vmm.wake(id, true) {
        Err(VmmError::DiskStartResting { left }) => {
            assert!(
                left.as_secs() <= seconds && left.as_secs() + 30 >= seconds,
                "{left:?}"
            );
        }
        other => panic!("{other:?}"),
    };
    let journal = vm.directory.join("sleep.json");
    let change = |edit: &dyn Fn(&mut serde_json::Value)| {
        let mut record: serde_json::Value =
            serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
        edit(&mut record);
        fs::write(&journal, serde_json::to_vec(&record).unwrap()).unwrap();
    };
    // The pause ends here without waiting for it.
    let end_pause =
        || change(&|record| record["retry_cold_at_ms"] = crate::unix_millis().unwrap().into());
    rests(&vmm, 60);
    end_pause();
    // One more try, and a longer pause.
    rests(&vmm, 120);
    crate::firecracker::sleep::FAIL_COLD_WAKE.with(|inject| inject.set(false));
    // The disk is fine now, but the pause holds, also after the node restarted.
    rests(&vmm, 120);
    drop(vm);
    drop(_reaper);
    assert!(Arc::into_inner(vmm).is_some());
    // A node that dies during a start leaves this phase. The try still counts.
    change(&|record| record["phase"] = "waking".into());
    let vmm = sleep_enabled_fixture(&fixture);
    let _reaper = vmm.start_exit_reaper().unwrap();
    rests(&vmm, 120);
    end_pause();
    assert!(!vmm.wake(id, true).unwrap());
    assert_eq!(exec(&vmm, id, "cat /root/on-disk"), "kept\n");

    // An explicit wake does not wait for the pause. The count began again.
    sleep_when_ready(&vmm, id, background_sleep_policy());
    let vm = vmm.machine(id).unwrap();
    fs::remove_file(vm.root().join("sleep-memory")).unwrap();
    crate::firecracker::sleep::FAIL_COLD_WAKE.with(|inject| inject.set(true));
    for retry in [Duration::from_secs(1), Duration::from_secs(2)] {
        assert!(matches!(vmm.wake(id, true), Err(VmmError::SleepBusy)));
        thread::sleep(retry);
    }
    rests(&vmm, 60);
    crate::firecracker::sleep::FAIL_COLD_WAKE.with(|inject| inject.set(false));
    assert!(!vm.alive().unwrap());
    assert!(!vmm.wake_managed(id, true).unwrap());
    for _ in 0..2 {
        assert_eq!(
            vmm.sandbox_power(id).unwrap().wake_reason.as_deref(),
            Some("memory_checkpoint_unavailable")
        );
    }
    vmm.delete(id).unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn sleep_wake_preserves_hosted_disk_on_unresponsive_save_rollback() {
    let fixture = Fixture::from_env();
    let vmm = sleep_enabled_fixture(&fixture);
    let id = Uuid::new_v4();
    setup_sleep_guest(&vmm, id);
    vmm.install_hosted_lease(id, 180, 240).unwrap();
    let vm = vmm.machine(id).unwrap();
    crate::firecracker::sleep::FAIL_SLEEP_SAVE.with(|fault| fault.set(true));
    crate::firecracker::sleep::FAIL_SLEEP_ABORT.with(|fault| fault.set(true));
    let result = vmm.sleep(id, background_sleep_policy());
    crate::firecracker::sleep::FAIL_SLEEP_SAVE.with(|fault| fault.set(false));
    crate::firecracker::sleep::FAIL_SLEEP_ABORT.with(|fault| fault.set(false));
    assert!(result.is_err());
    assert_eq!(
        vmm.sandbox_power(id).unwrap().power,
        pp_api::power::SleepState::Failed
    );
    assert!(!vm.alive().unwrap());
    assert!(vm.root().join(rootfs::UPPER).is_file());
    assert!(matches!(
        vmm.hosted_lease_status(id).unwrap(),
        LeaseStatus::Live
    ));
    vmm.delete(id).unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn sleep_wake_archives_hosted_disk_with_a_corrupt_journal_at_startup() {
    let fixture = Fixture::from_env();
    let vmm = sleep_enabled_fixture(&fixture);
    let id = Uuid::new_v4();
    setup_sleep_guest(&vmm, id);
    vmm.install_hosted_lease(id, 180, 240).unwrap();
    sleep_when_ready(&vmm, id, background_sleep_policy());
    let vm = vmm.machine(id).unwrap();
    let marker = vm.directory.join("sleep.json");
    let mut journal: serde_json::Value = read_json(&marker).unwrap();
    journal["phase"] = "loading".into();
    write_json(&marker, &journal).unwrap();
    drop(vm);
    drop(vmm);

    crate::firecracker::sleep::FAIL_RECOVERY_WRITE.with(|fault| fault.set(true));
    let vmm = sleep_enabled_fixture(&fixture);
    crate::firecracker::sleep::FAIL_RECOVERY_WRITE.with(|fault| fault.set(false));
    assert_eq!(
        vmm.sandbox_power(id).unwrap().power,
        pp_api::power::SleepState::Asleep
    );
    assert!(vmm.wake(id, false).unwrap());
    sleep_when_ready(&vmm, id, background_sleep_policy());
    let vm = vmm.machine(id).unwrap();
    fs::write(vm.directory.join("sleep.json"), b"bad journal").unwrap();
    let half_deleted = fixture.jails().join(Uuid::new_v4().to_string());
    fs::create_dir(&half_deleted).unwrap();
    fs::write(half_deleted.join("sleep.json"), b"leftover journal").unwrap();
    drop(vm);
    drop(vmm);
    let vmm = sleep_enabled_fixture(&fixture);
    assert!(matches!(
        vmm.hosted_lease_status(id).unwrap(),
        LeaseStatus::Retired { expired: false, .. }
    ));
    let root = vmm.retained_dir.join(id.to_string()).join("root");
    assert!(root.join(rootfs::UPPER).exists());
    assert!(!root.join("sleep-memory").exists());
    assert!(!half_deleted.exists());
    assert!(vmm.release_hosted_disk(id).unwrap());
}

struct WakeTestPeer {
    namespace: String,
    server: CrashChild,
    port: u16,
}

impl WakeTestPeer {
    // A public-looking address routed solely inside the isolated test network.
    const ADDRESS: &str = "11.203.17.2";
    const SECOND_ADDRESS: &str = "11.203.17.6";

    fn start() -> Self {
        use std::io::{BufRead, BufReader};
        use std::process::Stdio;

        assert_ne!(
            fs::metadata("/proc/self/ns/net").unwrap().ino(),
            fs::metadata("/proc/1/ns/net").unwrap().ino(),
            "the TCP peer requires a private network namespace"
        );
        let suffix = Uuid::new_v4().simple().to_string();
        let namespace = format!("wk-{}", &suffix[..8]);
        let host_link = format!("wk{}", &suffix[..8]);
        let ip = |args: &[&str]| {
            let output = Command::new("ip").args(args).output().unwrap();
            assert!(
                output.status.success(),
                "ip {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        ip(&["netns", "add", &namespace]);
        ip(&[
            "link", "add", &host_link, "type", "veth", "peer", "name", "peer", "netns", &namespace,
        ]);
        ip(&["address", "add", "11.203.17.1/30", "dev", &host_link]);
        ip(&["address", "add", "11.203.17.5/30", "dev", &host_link]);
        ip(&["link", "set", &host_link, "up"]);
        ip(&[
            "-n",
            &namespace,
            "address",
            "add",
            "11.203.17.2/30",
            "dev",
            "peer",
        ]);
        ip(&[
            "-n",
            &namespace,
            "address",
            "add",
            "11.203.17.6/30",
            "dev",
            "peer",
        ]);
        ip(&["-n", &namespace, "link", "set", "peer", "up"]);
        ip(&[
            "-n",
            &namespace,
            "route",
            "add",
            "default",
            "via",
            "11.203.17.1",
        ]);
        let mut server = CrashChild(
            Command::new("ip")
                .args([
                    "netns", "exec", &namespace, "python3", "-u", "-c",
                    "import socket\nwith socket.socket() as s:\n s.bind(('0.0.0.0',0)); s.listen(); print(s.getsockname()[1])\n while True:\n  c,_=s.accept()\n  with c: c.sendall(b'paperplanes')",
                ])
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let mut port = String::new();
        BufReader::new(server.0.stdout.take().unwrap())
            .read_line(&mut port)
            .unwrap();
        Self {
            namespace,
            server,
            port: port.trim().parse().unwrap(),
        }
    }

    fn can_connect(&self, node: &Firecracker, id: Uuid, address: &str) -> bool {
        let output = exec_with_timeout(
            node,
            id,
            &format!(
                "python3 - <<'PY'\nimport socket\ntry:\n with socket.create_connection(('{}', {}), 2) as sock:\n  print(sock.recv(12).decode())\nexcept OSError as error:\n print(error)\nPY",
                address, self.port,
            ),
            4_000,
        );
        if output.trim() != "paperplanes" {
            eprintln!("Wake TCP probe: {}", output.trim());
        }
        output.trim() == "paperplanes"
    }
}

impl Drop for WakeTestPeer {
    fn drop(&mut self) {
        self.server.kill();
        let _ = Command::new("ip")
            .args(["netns", "delete", &self.namespace])
            .status();
    }
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn sleep_wake_restores_tcp_egress() {
    let fixture = Fixture::from_env();
    let peer = WakeTestPeer::start();
    let mut node = sleep_enabled_fixture(&fixture);
    for (internet, allowlisted) in [(false, false), (false, true), (true, false)] {
        let (_, mut config) = profile_and_config(&node);
        config.egress.allowlist.clear();
        config.egress.mode = if internet {
            pp_profile::EgressMode::Internet
        } else {
            pp_profile::EgressMode::DenyByDefault
        };
        if allowlisted {
            config.egress.allowlist.push(pp_profile::EgressRule {
                host: format!("{}/32", WakeTestPeer::ADDRESS),
                port: peer.port.try_into().unwrap(),
            });
        }
        let id = Uuid::new_v4();
        node.create(id, &config).unwrap();
        node.start(id).unwrap();
        if internet || allowlisted {
            let vm = node.machine(id).unwrap();
            let result = vm
                .record
                .network
                .prepare_restore_probe(&node.host_network, &config.egress);
            assert!(result.is_err_and(|error| error.to_string().contains("uplink is not fenced")));
            // Model a checkpoint made before the TAP had a stable MAC.
            let ns = vm.record.network.identity().namespace;
            assert!(
                Command::new("ip")
                    .args([
                        "-n",
                        &ns,
                        "link",
                        "set",
                        "dev",
                        "tap0",
                        "address",
                        "02:00:00:01:02:03",
                    ])
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let check_connections = |node: &Firecracker| {
            assert_eq!(
                peer.can_connect(node, id, WakeTestPeer::ADDRESS),
                internet || allowlisted
            );
            assert_eq!(
                peer.can_connect(node, id, WakeTestPeer::SECOND_ADDRESS),
                internet
            );
        };
        check_connections(&node);
        if internet || allowlisted {
            exec(&node, id, "grep -q '02:00:00:01:02:03' /proc/net/arp");
        }
        for cycle in 1..=3 {
            sleep_when_ready(&node, id, sleep_policy());
            if cycle == 2 {
                drop(node);
                node = sleep_enabled_fixture(&fixture);
            }
            assert!(node.wake(id, false).unwrap());
            check_connections(&node);
            // This also covers the closed sandbox, which skips the probe.
            let ns = node
                .machine(id)
                .unwrap()
                .record
                .network
                .identity()
                .namespace;
            let output = Command::new("ip")
                .args(["-n", &ns, "-j", "link", "show", "dev", "tap0"])
                .output()
                .unwrap();
            assert!(output.status.success());
            let link: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(link[0]["address"], "02:00:00:00:00:01");
        }
        node.delete(id).unwrap();
    }
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn sleep_wake_keeps_memory_when_guest_does_not_answer_network_probe() {
    use std::sync::atomic::AtomicUsize;
    use tracing_subscriber::{Layer, layer::SubscriberExt};

    struct ProbeWarnings(Arc<AtomicUsize>);

    impl<S: tracing::Subscriber> Layer<S> for ProbeWarnings {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _: tracing_subscriber::layer::Context<'_, S>,
        ) {
            let metadata = event.metadata();
            if metadata.name() == "wake_network_no_reply"
                && *metadata.level() == tracing::Level::WARN
            {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    let fixture = Fixture::from_env();
    let node = sleep_enabled_fixture(&fixture);
    let _reaper = node.start_exit_reaper().unwrap();
    let warnings = Arc::new(AtomicUsize::new(0));
    let _subscriber = tracing::subscriber::set_default(
        tracing_subscriber::registry().with(ProbeWarnings(Arc::clone(&warnings))),
    );
    let changes = [
        ("echo 1 >/proc/sys/net/ipv4/icmp_echo_ignore_all", true),
        (
            r#"python3 - <<'PY'
import fcntl, socket, struct
with socket.socket() as sock:
    # SIOCDELRT and an IPv4 default route.
    any_address = struct.pack('HH4s8x', socket.AF_INET, 0, b'\0' * 4)
    route = struct.pack('Q', 0) + any_address * 3 + struct.pack('H', 3) + b'\0' * 62
    fcntl.ioctl(sock, 0x890C, route)
PY"#,
            false,
        ),
        (
            r#"python3 - <<'PY'
import fcntl, socket, struct
with socket.socket() as sock:
    # SIOCSIFFLAGS clears IFF_UP on eth0.
    fcntl.ioctl(sock, 0x8914, struct.pack('16sH14x', b'eth0', 0))
PY"#,
            false,
        ),
    ];

    for (index, (change, hosted)) in changes.into_iter().enumerate() {
        let id = Uuid::new_v4();
        let (_, mut config) = profile_and_config(&node);
        config.egress.mode = pp_profile::EgressMode::Internet;
        config.egress.allowlist.clear();
        node.create(id, &config).unwrap();
        node.start(id).unwrap();
        if hosted {
            node.install_hosted_lease(id, 180, 240).unwrap();
        }
        exec(&node, id, "echo before-sleep >/dev/shm/wake-marker");
        exec(&node, id, change);
        sleep_when_ready(&node, id, sleep_policy());
        if hosted {
            use crate::firecracker::sleep::FAIL_WAKE_UPLINK;
            // A failure after the guest is ready must leave the same VM available
            // for a retry, even when the hosted path allows a disk boot.
            FAIL_WAKE_UPLINK.with(|fail| fail.set(true));
            let result = node.wake_managed(id, true);
            FAIL_WAKE_UPLINK.with(|fail| fail.set(false));
            assert!(matches!(result, Err(VmmError::SleepBusy)));
            assert!(node.machine(id).unwrap().alive().unwrap());
        }
        let restored = if hosted {
            node.wake_managed(id, true)
        } else {
            node.wake(id, false)
        };
        assert!(restored.unwrap(), "wake should keep memory for {change}");
        assert_eq!(warnings.load(Ordering::Relaxed), index + 1);
        assert_eq!(node.power(id).unwrap().boot, 1);
        exec(&node, id, "grep -qx before-sleep /dev/shm/wake-marker");
        node.delete(id).unwrap();
    }
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn sleep_capture_errors_leave_the_guest_awake_and_retryable() {
    use crate::firecracker::sleep::{FILL_SLEEP_DISK, LOSE_SLEEP_SAVE_REPLY};
    use pp_api::power::SleepState;

    let fixture = Fixture::from_env();
    let node = sleep_enabled_fixture(&fixture);
    let id = Uuid::new_v4();
    let (_, config) = profile_and_config(&node);
    node.create(id, &config).unwrap();
    node.start(id).unwrap();
    exec(&node, id, "echo before-sleep >/dev/shm/sleep-marker");
    let vm = node.machine(id).unwrap();

    for disk_full in [true, false] {
        FILL_SLEEP_DISK.with(|value| value.set(disk_full));
        LOSE_SLEEP_SAVE_REPLY.with(|value| value.set(!disk_full));
        let result = node.sleep(id, sleep_policy());
        FILL_SLEEP_DISK.with(|value| value.set(false));
        LOSE_SLEEP_SAVE_REPLY.with(|value| value.set(false));
        assert!(
            matches!(
                (disk_full, &result),
                (
                    true,
                    Err(VmmError::HostCapacity {
                        resource: "disk",
                        ..
                    })
                ) | (false, Err(VmmError::SleepBusy))
            ),
            "{result:?}"
        );
        assert_eq!(node.power(id).unwrap().power, SleepState::Awake);
        assert!(!vm.root().join("sleep-memory").exists());
        assert!(!vm.root().join("sleep-vmstate").exists());
        assert!(!crate::firecracker::sleep::has_marker(&vm.directory).unwrap());
        exec(&node, id, "grep -qx before-sleep /dev/shm/sleep-marker");
    }
    sleep_when_ready(&node, id, sleep_policy());
    assert!(node.wake(id, false).unwrap());
    exec(&node, id, "grep -qx before-sleep /dev/shm/sleep-marker");
    node.delete(id).unwrap();
}

fn configure_wake_egress(config: &mut MachineConfig, mode: &str, port: u16) {
    config.egress.allowlist.clear();
    config.egress.mode = match mode {
        "internet" => pp_profile::EgressMode::Internet,
        "allowlist" | "closed" => pp_profile::EgressMode::DenyByDefault,
        _ => panic!("unknown test egress mode {mode}"),
    };
    if mode == "allowlist" {
        config.egress.allowlist.push(pp_profile::EgressRule {
            host: format!("{}/32", WakeTestPeer::ADDRESS),
            port: port.try_into().unwrap(),
        });
    }
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn sleep_wake_restart_keeps_the_live_loader_and_restores_egress() {
    use crate::firecracker::{network::LOW_INTERNET_CAPACITY, sleep::FAIL_WAKE_NETWORK};
    use pp_api::power::SleepState;

    const CASE: &str = "firecracker::warm::metal_tests::sleep_wake_restart_keeps_the_live_loader_and_restores_egress";
    let fixture = Fixture::from_env();
    if let Ok(id) = env::var("PP_WAKE_RECOVERY_TEST_ID") {
        let id = id.parse().unwrap();
        let mode = env::var("PP_WAKE_RECOVERY_TEST_MODE").unwrap();
        let port = env::var("PP_WAKE_RECOVERY_TEST_PORT")
            .unwrap()
            .parse()
            .unwrap();
        let node = sleep_enabled_fixture(&fixture);
        let _reaper = node.start_exit_reaper().unwrap();
        let (_, mut config) = profile_and_config(&node);
        configure_wake_egress(&mut config, &mode, port);
        node.create(id, &config).unwrap();
        node.start(id).unwrap();
        exec(&node, id, "echo live-loader >/dev/shm/wake-marker");
        sleep_when_ready(&node, id, sleep_policy());
        node.wake(id, false).unwrap();
        panic!("fault was not reached");
    }

    let peer = WakeTestPeer::start();
    for mode in ["internet", "allowlist", "closed"] {
        for point in [
            "wake_requested",
            "loaded",
            "consumed_names_present",
            "consumed",
            "resumed",
            "wake_acknowledged",
            "uplink_pending",
            "uplink_up",
            "wake_persisted",
        ] {
            let id = Uuid::new_v4();
            let status = Command::new(env::current_exe().unwrap())
                .args(["--ignored", "--exact", CASE, "--nocapture"])
                .env("PP_SLEEP_TEST_FAULT", point)
                .env("PP_WAKE_RECOVERY_TEST_ID", id.to_string())
                .env("PP_WAKE_RECOVERY_TEST_MODE", mode)
                .env("PP_WAKE_RECOVERY_TEST_PORT", peer.port.to_string())
                .status()
                .unwrap();
            assert_eq!(status.code(), Some(72), "{mode}, {point}");
            let committed = !matches!(point, "wake_requested" | "loaded");
            if committed && point != "wake_persisted" {
                // Startup must not touch the loader or its link until the
                // host network is ready, and host failures are free to retry.
                let fault = if mode == "internet" {
                    &LOW_INTERNET_CAPACITY
                } else {
                    &FAIL_WAKE_NETWORK
                };
                fault.with(|fail| fail.set(true));
                let node = sleep_enabled_fixture(&fixture);
                let vm = node.machine(id).unwrap();
                for _ in 0..5 {
                    assert!(matches!(node.wake(id, false), Err(VmmError::SleepBusy)));
                }
                fault.with(|fail| fail.set(false));
                assert_eq!(node.power(id).unwrap().power, SleepState::Waking);
                let link = &vm.record.network.identity().host_dev;
                let flags = fs::read_to_string(format!("/sys/class/net/{link}/flags")).unwrap();
                let flags = u32::from_str_radix(flags.trim().trim_start_matches("0x"), 16);
                assert_eq!(
                    flags.unwrap() & 1,
                    0,
                    "{mode}, {point}: uplink opened early"
                );
                if matches!(point, "consumed_names_present" | "consumed") {
                    let state = vm.state(CreateCheck::default(), Duration::from_secs(3));
                    assert_eq!(state.unwrap(), "Paused", "{mode}, {point}");
                }
                if point == "consumed" {
                    // A loader cannot run while either checkpoint name exists.
                    let name = vm.root().join("sleep-memory");
                    fs::write(&name, "").unwrap();
                    assert!(vm.resume_consumed_checkpoint().is_err());
                    fs::remove_file(name).unwrap();
                }
                if mode == "internet" {
                    // A link fenced for host capacity must not open with an
                    // incomplete policy once capacity returns.
                    let network = &vm.record.network;
                    let table = crate::firecracker::network::internet_guard_table(link);
                    node.host_network
                        .nft(&format!("destroy table inet {table}"))
                        .unwrap();
                    assert!(!network.internet_guard_matches(&node.host_network));
                    assert!(node.wake(id, false).unwrap(), "{point}");
                    assert!(network.internet_guard_matches(&node.host_network));
                    assert!(network.internet_namespace_matches(&node.host_network));
                }
            }
            let node = sleep_enabled_fixture(&fixture);
            let _reaper = node.start_exit_reaper().unwrap();
            assert_eq!(node.power(id).unwrap().boot, 1, "{mode}, {point}");
            if committed {
                // Startup finishes the wake without waiting for a request.
                assert_eq!(
                    node.power(id).unwrap().power,
                    SleepState::Awake,
                    "{mode}, {point}"
                );
            }
            assert!(node.wake(id, false).unwrap(), "{mode}, {point}");
            exec(&node, id, "grep -qx live-loader /dev/shm/wake-marker");
            assert_eq!(
                peer.can_connect(&node, id, WakeTestPeer::ADDRESS),
                mode != "closed",
                "{mode}, {point}"
            );
            assert_eq!(
                peer.can_connect(&node, id, WakeTestPeer::SECOND_ADDRESS),
                mode == "internet",
                "{mode}, {point}"
            );
            node.delete(id).unwrap();
        }
    }
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn sleep_wake_reaper_preserves_waking_guests_and_enforces_leases() {
    use crate::firecracker::sleep::{
        FAIL_WAKE_COMMIT, FAIL_WAKE_FINISH, FAIL_WAKE_RESUME, FAIL_WAKE_UPLINK,
    };
    use pp_api::power::SleepState;

    let fixture = Fixture::from_env();
    let node = sleep_enabled_fixture(&fixture);
    let _reaper = node.start_exit_reaper().unwrap();
    for (fault, expire, delete) in [
        (&FAIL_WAKE_COMMIT, false, false),
        (&FAIL_WAKE_FINISH, false, false),
        (&FAIL_WAKE_RESUME, false, false),
        (&FAIL_WAKE_UPLINK, false, true),
        (&FAIL_WAKE_UPLINK, true, false),
    ] {
        let id = Uuid::new_v4();
        let (_, mut config) = profile_and_config(&node);
        configure_wake_egress(&mut config, "closed", 0);
        node.create(id, &config).unwrap();
        node.start(id).unwrap();
        let started = node.install_hosted_lease(id, 120, 240).unwrap();
        exec(&node, id, "echo retained >/dev/shm/wake-marker");
        sleep_when_ready(&node, id, sleep_policy());
        let vm = node.machine(id).unwrap();
        fault.with(|fail| fail.set(true));
        let result = node.wake_managed(id, true);
        if std::ptr::eq(fault, &FAIL_WAKE_COMMIT) {
            assert!(result.is_err());
            assert_eq!(node.power(id).unwrap().power, SleepState::Asleep);
            assert!(vm.root().join("sleep-memory").exists());
        } else {
            assert!(matches!(result, Err(VmmError::SleepBusy)), "{result:?}");
            // Multiple production reaper ticks must leave a live wake alone.
            thread::sleep(Duration::from_millis(1_100));
            assert!(vm.alive().unwrap());
            assert_eq!(node.power(id).unwrap().power, SleepState::Waking);
            assert!(node.sleep(id, sleep_policy()).is_err());
            assert!(node.guest(id, Request::Health).is_err());
            assert!(matches!(
                node.wake_managed(id, true),
                Err(VmmError::SleepBusy)
            ));
        }
        fault.with(|fail| fail.set(false));
        if expire {
            let lease = VmLease {
                revision: 2,
                expires_at_ms: (started + 1).max(crate::unix_millis().unwrap() + 750),
            };
            assert!(node.set_hosted_lease(id, lease).unwrap());
            wait_for(|| {
                matches!(
                    node.hosted_lease_status(id),
                    Ok(LeaseStatus::Retired { expired: true, .. })
                )
            });
            assert!(!vm.alive().unwrap());
            assert!(node.release_hosted_disk(id).unwrap());
        } else {
            if !delete {
                assert!(node.wake_managed(id, true).unwrap());
                assert_eq!(node.power(id).unwrap().boot, 1);
                exec(&node, id, "grep -qx retained /dev/shm/wake-marker");
            }
            if delete {
                node.wait_idle_sleep(id, crate::create_clock_us(), true)
                    .unwrap();
                assert!(!vm.alive().unwrap());
                if env::var_os("PP_SLEEP_XFS").is_some() {
                    assert!(node.capture_disk(id).is_ok());
                }
            }
            node.delete(id).unwrap();
            assert!(!vm.alive().unwrap());
        }
    }
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn sleep_wake_exit_during_probe_can_retry_from_disk() {
    use crate::firecracker::sleep::EXIT_DURING_WAKE_PROBE;

    let fixture = Fixture::from_env();
    let node = sleep_enabled_fixture(&fixture);
    let _reaper = node.start_exit_reaper().unwrap();
    let id = Uuid::new_v4();
    let (_, mut config) = profile_and_config(&node);
    configure_wake_egress(&mut config, "internet", 0);
    node.create(id, &config).unwrap();
    node.start(id).unwrap();
    node.install_hosted_lease(id, 120, 240).unwrap();
    exec(&node, id, "echo retained >/dev/shm/wake-marker");
    sleep_when_ready(&node, id, sleep_policy());
    EXIT_DURING_WAKE_PROBE.with(|fail| fail.set(true));
    let result = node.wake_managed(id, true);
    EXIT_DURING_WAKE_PROBE.with(|fail| fail.set(false));
    assert!(matches!(result, Err(VmmError::SleepBusy)), "{result:?}");
    assert!(!node.wake_managed(id, true).unwrap());
    assert_eq!(node.power(id).unwrap().boot, 2);
    exec(&node, id, "test ! -e /dev/shm/wake-marker");
    node.delete(id).unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM and a fixture with the current pp-guest"]
fn sleep_wake_activity_counts_throttled_cpu_and_disk_io() {
    let fixture = Fixture::from_env();
    let node = sleep_enabled_fixture(&fixture);
    let _reaper = node.start_exit_reaper().unwrap();
    for (vcpu, quota, work) in [
        (1, None, "while :; do :; done"),
        (1, None, "while :; do /bin/true; done"),
        (1, Some("4000 100000"), "while :; do :; done"),
        (4, Some("5000 100000"), "while :; do :; done"),
        (4, Some("10000 100000"), "while :; do :; done"),
        (4, Some("15000 100000"), "while :; do :; done"),
        (4, Some("18000 100000"), "while :; do :; done"),
        (4, Some("50000 100000"), "while :; do :; done"),
        (4, None, "while :; do :; done"),
        (
            1,
            None,
            "while :; do dd if=/dev/zero of=/root/activity bs=1M count=32 oflag=direct; done",
        ),
        // Little data and little CPU time, but all the time.
        (
            4,
            None,
            "while :; do dd if=/dev/zero of=/root/activity bs=4k count=1 conv=fsync; sleep .05; done",
        ),
    ] {
        let id = Uuid::new_v4();
        let (_, mut config) = profile_and_config(&node);
        configure_wake_egress(&mut config, "closed", 0);
        config.resources.vcpu = serde_json::from_value(serde_json::json!(vcpu)).unwrap();
        node.create(id, &config).unwrap();
        node.start(id).unwrap();
        sleep_when_ready(&node, id, background_sleep_policy());
        assert!(node.wake(id, false).unwrap());
        exec(&node, id, &format!("({work}) >/dev/null 2>&1 &"));
        if let Some(quota) = quota {
            let group = crate::firecracker::host::cgroup_root()
                .join(node.machine(id).unwrap().record.id.to_string());
            fs::write(group.join("cpu.max"), quota).unwrap();
        }
        for _ in 0..4 {
            let result = node.sleep(id, background_sleep_policy());
            let refused = match &result {
                Err(VmmError::IdleSleepRefused(pp_api::power::IdleSleepRefusal::CpuBusy)) => true,
                // The check also writes to the disk. Behind so much other work it may not
                // answer in time, and then nobody knows a reason.
                Err(VmmError::SleepBusy) => work.contains("oflag=direct"),
                _ => false,
            };
            assert!(refused, "{result:?} {vcpu} {quota:?} {work}");
            eprintln!("{result:?} {vcpu} {quota:?} {work}");
        }
        node.delete(id).unwrap();
    }
    // The same small share must not make an idle guest look busy.
    let id = Uuid::new_v4();
    let (_, mut config) = profile_and_config(&node);
    configure_wake_egress(&mut config, "closed", 0);
    config.resources.vcpu = serde_json::from_value(serde_json::json!(4)).unwrap();
    node.create(id, &config).unwrap();
    node.start(id).unwrap();
    thread::sleep(Duration::from_secs(2));
    let group = crate::firecracker::host::cgroup_root()
        .join(node.machine(id).unwrap().record.id.to_string());
    fs::write(group.join("cpu.max"), "10000 100000").unwrap();
    let samples: Vec<_> = (0..8)
        .map(|_| node.sandbox_activity(id).unwrap().cpu_busy_percent.unwrap())
        .collect();
    assert!(
        samples.iter().filter(|&&busy| busy <= 5).count() >= 4,
        "{samples:?}"
    );
    node.delete(id).unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM and a fixture with the current pp-guest"]
fn only_a_background_program_keeps_an_idle_guest_awake_by_default() {
    use pp_api::power::{IdleSleepRefusal, SleepState};
    let fixture = Fixture::from_env();
    let node = sleep_enabled_fixture(&fixture);
    let _reaper = node.start_exit_reaper().unwrap();
    let policy = sleep_policy();
    let attempt = || crate::IdleSleepAttempt {
        number: crate::create_clock_us(),
        lease_cutoff_ms: None,
    };
    // A guest can be busy for a moment after a start or a wake.
    let settled = |id| {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            match node.idle_sleep(id, policy, attempt()) {
                Err(VmmError::IdleSleepRefused(
                    IdleSleepRefusal::CpuBusy | IdleSleepRefusal::Busy,
                )) if Instant::now() < deadline => thread::sleep(Duration::from_millis(250)),
                result => return result,
            }
        }
    };
    let (profile, config) = profile_and_config(&node);
    let StartMode::Warm { warmup, .. } = &profile.start else {
        unreachable!()
    };
    for warm in [false, true] {
        let id = Uuid::new_v4();
        if warm {
            node.start_warm(id, &profile.id, warmup, &config, CreateCheck::default())
                .unwrap();
        } else {
            node.create(id, &config).unwrap();
            node.start(id).unwrap();
        }
        exec(&node, id, "true");
        for _ in 0..2 {
            let result = settled(id);
            assert!(
                result.is_ok(),
                "warm {warm}: {result:?} {:?}",
                node.sandbox_activity(id)
            );
            assert_eq!(node.power(id).unwrap().power, SleepState::Asleep);
            assert!(node.wake(id, false).unwrap());
        }
        // The shell ends at once, so PID 1 adopts the program.
        exec(
            &node,
            id,
            "(setsid sleep 600 </dev/null >/dev/null 2>&1 & echo $! >/root/program)",
        );
        assert_eq!(
            exec(&node, id, "cut -d' ' -f4 /proc/$(cat /root/program)/stat").trim(),
            "1"
        );
        for _ in 0..3 {
            let result = settled(id);
            assert!(
                matches!(
                    result,
                    Err(VmmError::IdleSleepRefused(IdleSleepRefusal::Background))
                ),
                "warm {warm}: {result:?}"
            );
            assert_eq!(
                node.sandbox_activity(id).unwrap().background_processes,
                Some(1)
            );
        }
        assert!(matches!(
            node.sleep(id, policy),
            Err(VmmError::IdleSleepRefused(IdleSleepRefusal::Background))
        ));
        assert_eq!(node.power(id).unwrap().power, SleepState::Awake);
        // It may sleep again once the program ended.
        exec(&node, id, "kill $(cat /root/program)");
        settled(id).unwrap();
        assert_eq!(node.power(id).unwrap().power, SleepState::Asleep);
        node.delete(id).unwrap();
    }
}

#[test]
#[ignore = "requires Firecracker, KVM and a fixture with the current pp-guest"]
fn small_disk_writes_do_not_keep_a_guest_awake() {
    use pp_api::power::{IdleSleepRefusal, SleepState};
    let fixture = Fixture::from_env();
    let node = sleep_enabled_fixture(&fixture);
    let id = Uuid::new_v4();
    let (_, config) = profile_and_config(&node);
    node.create(id, &config).unwrap();
    node.start(id).unwrap();
    // One small journal commit a second. An older guest reports 100 for most of
    // these samples, so it would hardly ever sleep.
    exec(
        &node,
        id,
        "(while :; do echo . >/root/tick; sync /root/tick; sleep 1; done) >/dev/null 2>&1 &",
    );
    thread::sleep(Duration::from_secs(8));
    let samples: Vec<_> = (0..6)
        .map(|_| node.sandbox_activity(id).unwrap().cpu_busy_percent.unwrap())
        .collect();
    assert!(samples.contains(&100), "nothing was written: {samples:?}");
    for _ in 0..3 {
        let mut refused = 0;
        loop {
            let attempt = crate::IdleSleepAttempt {
                number: crate::create_clock_us(),
                lease_cutoff_ms: None,
            };
            match node.idle_sleep(id, background_sleep_policy(), attempt) {
                Ok(()) => break,
                // The image is written back now and then, which can be more.
                Err(VmmError::IdleSleepRefused(IdleSleepRefusal::CpuBusy)) if refused < 2 => {
                    refused += 1;
                }
                Err(error) => panic!("{error:?} after {refused} refusals"),
            }
        }
        assert_eq!(node.power(id).unwrap().power, SleepState::Asleep);
        assert!(node.wake(id, false).unwrap());
    }
    node.delete(id).unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn sleep_wake_failed_teardown_keeps_the_saved_memory() {
    use crate::firecracker::sleep::{
        EXIT_BEFORE_WAKE_CONSUME, FAIL_SLEEP_TEARDOWN, FAIL_WAKE_COMMIT,
    };
    use pp_api::power::SleepState;

    let fixture = Fixture::from_env();
    let node = sleep_enabled_fixture(&fixture);
    // The sweep and the next wake can each find the stopped loader first.
    for sweep in [false, true] {
        let reaper = sweep.then(|| node.start_exit_reaper().unwrap());
        for fault in [&FAIL_WAKE_COMMIT, &EXIT_BEFORE_WAKE_CONSUME] {
            let id = Uuid::new_v4();
            let (_, mut config) = profile_and_config(&node);
            configure_wake_egress(&mut config, "internet", 0);
            node.create(id, &config).unwrap();
            node.start(id).unwrap();
            node.install_hosted_lease(id, 120, 240).unwrap();
            exec(&node, id, "echo retained >/dev/shm/wake-marker");
            sleep_when_ready(&node, id, sleep_policy());
            let vm = node.machine(id).unwrap();
            fault.with(|fail| fail.set(true));
            FAIL_SLEEP_TEARDOWN.with(|fail| fail.set(true));
            for _ in 0..3 {
                assert!(node.wake_managed(id, true).is_err());
                assert!(!vm.alive().unwrap());
                assert!(vm.root().join("sleep-memory").exists());
                assert!(vm.root().join("sleep-vmstate").exists());
            }
            fault.with(|fail| fail.set(false));
            FAIL_SLEEP_TEARDOWN.with(|fail| fail.set(false));
            if sweep {
                wait_for(|| node.power(id).unwrap().power == SleepState::Asleep);
            }
            assert!(node.wake_managed(id, true).unwrap());
            assert_eq!(node.power(id).unwrap().boot, 1);
            exec(&node, id, "grep -qx retained /dev/shm/wake-marker");
            node.delete(id).unwrap();
        }
        drop(reaper);
    }
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn sleep_wake_unconfirmed_guest_has_a_bounded_retry() {
    use crate::firecracker::sleep::{DROP_WAKE_ACK, FAIL_WAKE_RESUME};
    use pp_api::power::SleepState;

    let fixture = Fixture::from_env();
    let node = sleep_enabled_fixture(&fixture);
    let _reaper = node.start_exit_reaper().unwrap();
    for (hosted, consent, first) in [
        (true, true, false),
        (false, false, false),
        (false, true, false),
        (true, true, true),
        (false, false, true),
    ] {
        let id = Uuid::new_v4();
        let (_, mut config) = profile_and_config(&node);
        configure_wake_egress(&mut config, "closed", 0);
        node.create(id, &config).unwrap();
        node.start(id).unwrap();
        if hosted {
            node.install_hosted_lease(id, 120, 240).unwrap();
        }
        exec(
            &node,
            id,
            "echo retained >/dev/shm/wake-marker; echo disk >/root/kept; sync",
        );
        sleep_when_ready(&node, id, sleep_policy());
        let vm = node.machine(id).unwrap();
        if !first {
            FAIL_WAKE_RESUME.with(|fail| fail.set(true));
            assert!(matches!(node.wake(id, false), Err(VmmError::SleepBusy)));
            FAIL_WAKE_RESUME.with(|fail| fail.set(false));
        }
        // An unconfirmed guest gets the same tries from its very first wake.
        DROP_WAKE_ACK.with(|fail| fail.set(true));
        for _ in 0..2 {
            assert!(matches!(node.wake(id, consent), Err(VmmError::SleepBusy)));
            assert!(vm.alive().unwrap());
        }
        for _ in 0..2 {
            // Without consent the guest stays, however often its owner asks.
            assert!(matches!(
                node.wake(id, false),
                Err(VmmError::WakeMemoryLossRequired)
            ));
            assert!(vm.alive().unwrap());
            assert_eq!(node.power(id).unwrap().power, SleepState::Waking);
        }
        if consent {
            assert!(matches!(node.wake(id, true), Err(VmmError::SleepBusy)));
            assert!(!vm.alive().unwrap());
        }
        DROP_WAKE_ACK.with(|fail| fail.set(false));
        assert_eq!(node.wake(id, consent).unwrap(), !consent);
        assert_eq!(node.power(id).unwrap().boot, if consent { 2 } else { 1 });
        exec(&node, id, "grep -qx disk /root/kept");
        if !consent {
            exec(&node, id, "grep -qx retained /dev/shm/wake-marker");
        }
        node.delete(id).unwrap();
    }
}

// The build holds the only free room and would outlast the wake.
#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn a_wake_takes_the_room_of_a_template_that_is_being_built() {
    let fixture = Fixture::from_env();
    let mut vmm = fixture.open_with_density(8);
    let host = Arc::get_mut(&mut vmm).unwrap();
    host.set_sleep_options(true, 0);
    host.logical_cpus = 2;
    let (mut profile, initial) = profile_and_config(&vmm);
    profile.admission.max_per_node = 8.try_into().unwrap();
    let StartMode::Warm { warmup, pool_size } = &mut profile.start else {
        unreachable!()
    };
    *warmup = vec![vec!["/bin/true".into()]];
    *pool_size = serde_json::from_value(json!(1)).unwrap();
    let mut plain = profile_machine_config(&profile, initial.image);
    plain.placement = None;
    let sleeper = Uuid::new_v4();
    setup_sleep_guest(&vmm, sleeper);
    sleep_when_ready(&vmm, sleeper, background_sleep_policy());
    let live = Uuid::new_v4();
    vmm.create(live, &plain).unwrap();

    hash_image_first(&vmm, &plain);

    // First the wake finds the template's guest still booting. A guest that is
    // frozen would keep the build waiting for 15 seconds.
    vmm.prepare_warm_profiles(std::slice::from_ref(&profile))
        .unwrap();
    let template = || vmm.warm.background.lock().unwrap().machine;
    let mut booting = None;
    wait_for(|| {
        booting = template().filter(|id| {
            let cgroup = cgroup_root().join(id.to_string());
            fs::read_to_string(cgroup.join("cgroup.procs")).is_ok_and(|pids| !pids.is_empty())
                && fs::write(cgroup.join("cgroup.freeze"), "1").is_ok()
        });
        booting.is_some()
    });
    thread::sleep(Duration::from_millis(300));
    assert_eq!(template(), booting);
    assert!(vmm.wake(sleeper, false).unwrap());
    let failures = || vmm.warm_pool_health()[&profile.id].consecutive_failures;
    // The next try finds the room still in use, which is no failure either.
    thread::sleep(Duration::from_secs(7));
    assert_eq!(failures(), 0);
    // If it stays in use, pool health shows that the template is missing.
    wait_for(|| failures() > 0);

    // Then it finds the build after the boot.
    let (building, ready) = std::sync::mpsc::channel();
    let node = Arc::downgrade(&vmm);
    *vmm.warm.before_template_capture.lock().unwrap() = Some(Box::new(move || {
        building.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline
            && node
                .upgrade()
                .is_some_and(|node| !node.warm.template_cancelled.load(Ordering::Acquire))
        {
            thread::sleep(Duration::from_millis(5));
        }
    }));
    sleep_when_ready(&vmm, sleeper, background_sleep_policy());
    ready.recv_timeout(Duration::from_secs(30)).unwrap();
    let before = failures();
    assert!(vmm.wake(sleeper, false).unwrap());
    thread::sleep(Duration::from_secs(1));
    assert_eq!(failures(), before);

    // The template is built as soon as there is room again, however often it gave way.
    vmm.delete(live).unwrap();
    let slot = vmm.warm.slot(&profile.id).unwrap();
    let deadline = Instant::now() + Duration::from_secs(25);
    while slot.preparing.load(Ordering::Acquire) {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(20));
    }
    vmm.shutdown_warm_pool().unwrap();
    vmm.delete(sleeper).unwrap();
}
