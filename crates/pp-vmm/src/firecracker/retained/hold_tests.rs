use super::*;
use std::num::{NonZeroU16, NonZeroU32};

const HOLD_ENV: &str = "PP_ADDITIONAL_RETAINED_CUTOVER_HOLD";
const DISK: &[u8] = b"retained disk contents";

fn with_hold(test: &str, check: impl FnOnce(&Path)) {
    // Keep the extra hold scoped to this case. The shared test process also
    // exercises operations which must succeed while the hold is absent.
    let root = tempfile::tempdir().unwrap();
    if std::env::var_os("PP_VMM_RETAINED_HOLD_TEST").is_none() {
        let marker = root.path().join("cutover");
        fs::write(&marker, b"operation").unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!("firecracker::retained::hold_tests::{test}"),
            ])
            .env("PP_VMM_RETAINED_HOLD_TEST", "1")
            .env(HOLD_ENV, marker)
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }

    check(root.path());
}

fn with_held_archive(test: &str, check: impl FnOnce(&Firecracker, Uuid)) {
    with_hold(test, |root| {
        let driver = fixture_driver(root);
        let id = Uuid::new_v4();
        let archive = driver.retained_dir.join(id.to_string());
        fs::create_dir_all(&archive).unwrap();
        write_json(
            &archive.join(MARKER),
            &RetainedDisk {
                sandbox_id: id,
                disk_mib: 1,
                lease: Some(VmLease {
                    revision: 1,
                    expires_at_ms: 1,
                }),
                expired: true,
                expiry_observed: true,
                boot_deadline: None,
            },
        )
        .unwrap();
        fs::write(archive.join("disk"), DISK).unwrap();
        check(&driver, id);
        assert_eq!(fs::read(archive.join("disk")).unwrap(), DISK);
        assert!(!archive.with_extension("delete.json").exists());
        assert_eq!(driver.retained_disk_mib.load(Ordering::Acquire), 1);
    });
}

fn fixture_driver(path: &Path) -> Firecracker {
    fs::create_dir(path.join("retained")).unwrap();
    let disk_budget = DiskBudget {
        bandwidth_mib_per_sec: NonZeroU32::MIN,
        read_mib_per_sec: None,
        write_mib_per_sec: None,
        read_iops: None,
        write_iops: None,
        burst_credit_mib: 0,
        peak_mib_per_sec: None,
        ops_per_sec: None,
        active_sandboxes: NonZeroU32::MIN,
        max_weight_vcpus: NonZeroU16::MIN,
    };
    let host_network = Arc::new(HostNetwork::for_test());
    let launch_credits = Mutex::new(LaunchCredits::new(&disk_budget, Instant::now()));
    Firecracker {
        upgrade_state: path.to_owned(),
        upgrade_fence: path.join("fence"),
        assets: path.to_owned(),
        jailer: path.join("jailer"),
        binary: path.join("firecracker"),
        jails: path.join("jails"),
        snapshots: path.join("snapshots"),
        warm: WarmStarts::open(path.join("warm")).unwrap(),
        verified_bases: rootfs::VerifiedBases::default(),
        launch_assets: launch_assets::LaunchAssets::open(path).unwrap(),
        machines: Arc::new(Mutex::new(HashMap::new())),
        exit_events: Arc::new(reaper::ExitEvents::new().unwrap()),
        leases: leases::LeaseMonitor::start().unwrap(),
        boot_id: Uuid::nil(),
        snapshot_disk_mib: Arc::new(AtomicU64::new(0)),
        retained_dir: path.join("retained"),
        retained: Mutex::new(()),
        retained_disk_mib: Arc::new(AtomicU64::new(1)),
        network_setups: NetworkSetups::new(NonZeroUsize::MIN),
        network_pool: NetworkPool::new(Arc::clone(&host_network), 1, UID_BASE),
        host_network,
        limits: HostLimits {
            max_sandboxes: NonZeroU32::MIN,
            oversubscription: Oversubscription::default(),
            memory_reserve_mib: 0,
            disk_reserve_mib: 0,
            disk_budget,
            network_setup_concurrency: NonZeroUsize::MIN,
        },
        logical_cpus: 1,
        numa: numa::Topology::default(),
        volume_io: VolumeIo::for_test(),
        launch_credits,
        fd_capacity: 1,
        metadata: SnapshotMetadata {
            format_version: SNAPSHOT_FORMAT_VERSION.into(),
            vmm: "firecracker".into(),
            vmm_version: FIRECRACKER_VERSION.into(),
            cpu_model: String::new(),
        },
        sleep_enabled: false,
        sleep_writer: Mutex::new(sleep::SaveRates::default()),
        idle_sleep_epoch: Mutex::new(0),
        wake_slots: AtomicUsize::new(0),
        wake_reserve_slots: 0,
        _lock: tempfile::tempfile().unwrap(),
    }
}

#[test]
fn retained_delete_is_refused_during_cutover() {
    with_held_archive("retained_delete_is_refused_during_cutover", |node, id| {
        // A missing guard may only reach a nonexistent cgroup for this fixture.
        assert!(!host::cgroup_root().join(id.to_string()).exists());
        assert!(matches!(
            node.delete(id),
            Err(VmmError::Driver(reason)) if reason == "retained disk cutover hold is active"
        ));
    });
}

#[test]
fn retained_release_is_deferred_during_cutover() {
    with_held_archive("retained_release_is_deferred_during_cutover", |node, id| {
        assert!(!node.release_hosted_disk(id).unwrap());
    });
}

#[test]
fn retained_capture_is_refused_during_cutover() {
    with_held_archive("retained_capture_is_refused_during_cutover", |node, id| {
        assert!(matches!(
            node.capture_backup_disk(id),
            Err(VmmError::Driver(reason)) if reason == "retained disk cutover hold is active"
        ));
    });
}

fn insert_vm(node: &Firecracker, internal: bool, recovered: bool) -> (Uuid, PathBuf) {
    let directory = tempfile::tempdir_in(&node.upgrade_state).unwrap().keep();
    let process = Process::new(Command::new("true").spawn().unwrap()).unwrap();
    let mut machine = super::super::tests::test_machine_with_process(&directory, process);
    let id = machine.record.id;
    assert!(!host::cgroup_root().join(id.to_string()).exists());
    if internal {
        machine.record.owner = Some(MachineOwner::Internal);
        machine.internal.store(true, Ordering::Release);
    }
    machine.recovered_internal = recovered;
    node.network_pool.reserve_survivor(machine.record.slot);
    node.machines().unwrap().insert(id, Arc::new(machine));
    (id, directory)
}

#[test]
fn warm_start_cleans_a_leftover_internal_vm_under_the_hold() {
    with_hold(
        "warm_start_cleans_a_leftover_internal_vm_under_the_hold",
        |path| {
            let node = Arc::new(fixture_driver(path));
            let (id, directory) = insert_vm(&node, true, true);
            node.prepare_warm_profiles(&[]).unwrap();
            assert!(!node.machines().unwrap().contains_key(&id));
            assert!(!directory.exists());
        },
    );
}

#[test]
fn template_cleanup_under_hold_does_not_depend_on_the_retained_archive() {
    with_hold(
        "template_cleanup_under_hold_does_not_depend_on_the_retained_archive",
        |path| {
            let node = fixture_driver(path);
            let (id, directory) = insert_vm(&node, true, false);
            fs::remove_dir(&node.retained_dir).unwrap();
            node.delete(id).unwrap();
            assert!(!node.machines().unwrap().contains_key(&id));
            assert!(!directory.exists());
        },
    );
}

#[test]
fn failed_sandbox_create_without_an_archive_can_be_deleted_under_hold() {
    with_hold(
        "failed_sandbox_create_without_an_archive_can_be_deleted_under_hold",
        |path| {
            let node = fixture_driver(path);
            let (id, directory) = insert_vm(&node, false, false);
            node.delete(id).unwrap();
            assert!(!node.machines().unwrap().contains_key(&id));
            assert!(!directory.exists());
        },
    );
}

#[test]
fn retained_deletion_receipt_alone_blocks_delete_under_the_hold() {
    with_hold(
        "retained_deletion_receipt_alone_blocks_delete_under_the_hold",
        |path| {
            let node = fixture_driver(path);
            let (id, directory) = insert_vm(&node, false, false);
            let receipt = node
                .retained_dir
                .join(id.to_string())
                .with_extension("delete.json");
            fs::write(&receipt, b"interrupted deletion").unwrap();
            assert!(node.delete(id).is_err());
            assert!(receipt.exists());
            assert!(directory.exists());
            assert!(node.machines().unwrap().contains_key(&id));
        },
    );
}

#[test]
fn uncertain_archive_inventory_blocks_delete_under_the_hold() {
    with_hold(
        "uncertain_archive_inventory_blocks_delete_under_the_hold",
        |path| {
            let node = fixture_driver(path);
            let (id, directory) = insert_vm(&node, false, false);
            fs::remove_dir(&node.retained_dir).unwrap();
            fs::write(&node.retained_dir, b"not an archive directory").unwrap();
            assert!(node.delete(id).is_err());
            assert!(directory.exists());
            assert!(node.machines().unwrap().contains_key(&id));
        },
    );
}

fn fixture_sleeper(driver: &Firecracker, directory: &Path, phase: u8) -> Uuid {
    let process = Process::new(std::process::Command::new("true").spawn().unwrap()).unwrap();
    let vm = crate::firecracker::tests::test_machine_with_process(directory, process);
    let id = vm.record.id;
    *vm.process.lock().unwrap() = None;
    vm.sleep_phase.store(phase, Ordering::Release);
    driver.machines().unwrap().insert(id, Arc::new(vm));
    id
}

#[test]
fn retry_of_a_partly_removed_sleeper_skips_disk_capture() {
    let root = tempfile::tempdir().unwrap();
    let driver = fixture_driver(root.path());
    let blocked = root.path().join("blocked");
    fs::write(&blocked, b"").unwrap();
    let id = fixture_sleeper(&driver, &blocked, 2);

    assert!(driver.remove_vm(id, true).is_err());
    assert!(driver.machine(id).unwrap().removing.load(Ordering::Acquire));
    assert!(matches!(
        driver.capture_backup_disk(id),
        Err(VmmError::InvalidState { .. })
    ));
    assert!(driver.wait_idle_sleep(id, 1, true).is_ok());
    fs::remove_file(blocked.with_extension("deleting")).unwrap();
    driver.remove_vm(id, true).unwrap();
    assert!(matches!(driver.machine(id), Err(VmmError::NotFound(_))));
}

#[test]
fn missing_sleep_journal_blocks_automatic_cleanup_but_not_explicit_delete() {
    let root = tempfile::tempdir().unwrap();
    let driver = fixture_driver(root.path());
    let directory = root.path().join("vm");
    fs::create_dir(&directory).unwrap();
    let id = fixture_sleeper(&driver, &directory, 1);
    let vm = driver.machine(id).unwrap();

    assert!(driver.expire_sleep(&vm).is_err());
    assert!(matches!(
        driver.wait_idle_sleep(id, 1, false),
        Err(VmmError::SleepBusy)
    ));
    assert!(driver.wait_idle_sleep(id, 1, true).is_ok());
    assert!(matches!(
        driver.capture_backup_disk(id),
        Err(VmmError::InvalidState { .. })
    ));
    driver.remove_vm(id, true).unwrap();
    assert!(matches!(driver.machine(id), Err(VmmError::NotFound(_))));
}
