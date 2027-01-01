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
        seed_archive(&archive, id);
        check(&driver, id);
        assert_eq!(fs::read(archive.join("disk")).unwrap(), DISK);
        assert!(!archive.with_extension("delete.json").exists());
        assert_eq!(driver.retained_disk_mib.load(Ordering::Acquire), 1);
    });
}

pub(in crate::firecracker) fn seed_archive(archive: &Path, id: Uuid) {
    fs::create_dir_all(archive).unwrap();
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
}

#[test]
fn free_disk_room_leaves_out_the_reserve_and_kept_disks_are_counted() {
    let directory = tempfile::tempdir().unwrap();
    let mut driver = fixture_driver(directory.path());
    fs::create_dir(&driver.jails).unwrap();
    driver.limits.disk_reserve_mib = 0;
    assert!(driver.has_free_disk(1).unwrap());
    assert!(!driver.has_free_disk(u64::MAX).unwrap());
    driver.limits.disk_reserve_mib = u64::MAX;
    assert!(!driver.has_free_disk(1).unwrap());

    fs::create_dir_all(&driver.snapshots).unwrap();
    let kept = driver
        .snapshots
        .join(format!("{}1", crate::FINAL_DISK_PREFIX));
    fs::write(&kept, "disk").unwrap();
    assert_eq!(Vmm::final_disks(&driver, false).unwrap(), 1);
    assert!(kept.exists());
    assert_eq!(Vmm::final_disks(&driver, true).unwrap(), 1);
    assert!(!kept.exists());
    assert_eq!(Vmm::final_disks(&driver, false).unwrap(), 0);
}

pub(in crate::firecracker) fn fixture_driver(path: &Path) -> Firecracker {
    fs::create_dir_all(path.join("retained")).unwrap();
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
        exits: Default::default(),
        leases: leases::LeaseMonitor::start().unwrap(),
        boot_id: Uuid::nil(),
        snapshot_disk_mib: Arc::new(AtomicU64::new(0)),
        retained_dir: path.join("retained"),
        retained: Mutex::new(()),
        retained_disk_mib: Arc::new(AtomicU64::new(1)),
        sandbox_record_issues: Vec::new(),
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
        memory_ceiling_mib: None,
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
        sleep_cpu_percent: SLEEP_CPU_PERCENT,
        sleep_copies_memory: false,
        sleep_writer: Arc::default(),
        idle_sleep_epoch: Mutex::new(0),
        wake_queue: Mutex::default(),
        save_queue: sleep::SaveQueue::default(),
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

    assert!(driver.remove_vm(id, true, false).is_err());
    assert!(driver.machine(id).unwrap().removing.load(Ordering::Acquire));
    assert!(matches!(
        driver.capture_backup_disk(id),
        Err(VmmError::InvalidState { .. })
    ));
    assert!(driver.wait_idle_sleep(id, 1, true).is_ok());
    fs::remove_file(blocked.with_extension("deleting")).unwrap();
    driver.remove_vm(id, true, false).unwrap();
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
    driver.remove_vm(id, true, false).unwrap();
    assert!(matches!(driver.machine(id), Err(VmmError::NotFound(_))));
}

#[test]
fn both_internal_owner_and_runtime_flag_are_required_to_bypass_the_hold() {
    with_hold(
        "both_internal_owner_and_runtime_flag_are_required_to_bypass_the_hold",
        |path| {
            let node = fixture_driver(path);
            fs::remove_dir(&node.retained_dir).unwrap();
            for (owner, internal) in [(Some(MachineOwner::Internal), false), (None, true)] {
                let (id, directory) = insert_vm(&node, false, false);
                {
                    let mut machines = node.machines().unwrap();
                    let machine = Arc::get_mut(machines.get_mut(&id).unwrap()).unwrap();
                    machine.record.owner = owner;
                    machine.internal.store(internal, Ordering::Release);
                }
                assert!(node.delete(id).is_err());
                assert!(directory.exists());
            }
        },
    );
}

#[test]
fn missing_archive_directory_refuses_customer_delete_under_hold() {
    with_hold(
        "missing_archive_directory_refuses_customer_delete_under_hold",
        |path| {
            let node = fixture_driver(path);
            let (id, directory) = insert_vm(&node, false, false);
            fs::remove_dir(&node.retained_dir).unwrap();
            assert!(node.delete(id).is_err());
            assert!(directory.exists());
        },
    );
}

#[test]
fn unreadable_archive_entry_refuses_customer_delete_under_hold() {
    use std::os::unix::fs::PermissionsExt;

    if unsafe { libc::geteuid() } == 0 {
        return; // The root process can read through these permissions.
    }
    with_hold(
        "unreadable_archive_entry_refuses_customer_delete_under_hold",
        |path| {
            let node = fixture_driver(path);
            let (id, directory) = insert_vm(&node, false, false);
            fs::set_permissions(&node.retained_dir, fs::Permissions::from_mode(0o000)).unwrap();
            let inaccessible = fs::symlink_metadata(node.retained_dir.join(id.to_string()));
            let delete = node.delete(id);
            fs::set_permissions(&node.retained_dir, fs::Permissions::from_mode(0o700)).unwrap();
            assert_eq!(
                inaccessible.unwrap_err().kind(),
                io::ErrorKind::PermissionDenied
            );
            assert!(delete.is_err());
            assert!(directory.exists());
        },
    );
}

#[test]
fn leftover_retained_deleting_directory_blocks_delete_under_hold() {
    with_hold(
        "leftover_retained_deleting_directory_blocks_delete_under_hold",
        |path| {
            let node = fixture_driver(path);
            let (id, directory) = insert_vm(&node, false, false);
            let deleting = node
                .retained_dir
                .join(id.to_string())
                .with_extension("deleting");
            seed_archive(&deleting, id);
            assert!(node.delete(id).is_err());
            assert!(directory.exists());
            assert_eq!(fs::read(deleting.join("disk")).unwrap(), DISK);
        },
    );
}

#[test]
fn customer_lease_marker_without_archive_blocks_node_delete_under_hold() {
    with_hold(
        "customer_lease_marker_without_archive_blocks_node_delete_under_hold",
        |path| {
            let node = fixture_driver(path);
            let (id, directory) = insert_vm(&node, false, false);
            seed_archive(&directory, id);
            assert!(node.delete(id).is_err());
            assert!(!node.retained_dir.join(id.to_string()).exists());
            assert_eq!(fs::read(directory.join("disk")).unwrap(), DISK);
        },
    );
}

#[test]
fn untracked_customer_lease_marker_blocks_delete_under_hold() {
    with_hold(
        "untracked_customer_lease_marker_blocks_delete_under_hold",
        |path| {
            let node = fixture_driver(path);
            let id = Uuid::new_v4();
            let jail = node.instances().join(id.to_string());
            seed_archive(&jail, id);
            assert!(!node.machines().unwrap().contains_key(&id));
            assert!(matches!(
                node.delete(id),
                Err(VmmError::Driver(reason)) if reason == "retained disk cutover hold is active"
            ));
            assert_eq!(fs::read(jail.join("disk")).unwrap(), DISK);
            assert!(jail.join(MARKER).is_file());
        },
    );
}

#[test]
fn held_template_delete_never_falls_through_to_archive_removal() {
    with_hold(
        "held_template_delete_never_falls_through_to_archive_removal",
        |path| {
            let node = fixture_driver(path);
            let (id, directory) = insert_vm(&node, true, false);
            let archive = node.retained_dir.join(id.to_string());
            // Account for conflicting on-disk metadata without removing it.
            seed_archive(&archive, id);
            node.delete(id).unwrap();
            assert!(!directory.exists());
            assert_eq!(fs::read(archive.join("disk")).unwrap(), DISK);
        },
    );
}

#[test]
fn damaged_archive_does_not_hide_a_healthy_disk() {
    let root = tempfile::tempdir().unwrap();
    let retained = root.path().join("retained");
    let id = Uuid::new_v4();
    let damaged = retained.join(id.to_string());
    let disk = damaged.join("root").join(rootfs::UPPER);
    fs::create_dir_all(disk.parent().unwrap()).unwrap();
    fs::write(damaged.join(MARKER), b"corrupt").unwrap();
    fs::write(&disk, DISK).unwrap();
    let good = Uuid::new_v4();
    let good_archive = retained.join(good.to_string());
    seed_archive(&good_archive, good);
    for _ in 0..2 {
        let mut issues = Vec::new();
        assert_eq!(
            recover_retained(root.path(), &retained, Uuid::nil(), &[], &mut issues).unwrap(),
            1
        );
        assert_eq!(
            issues,
            [pp_api::SandboxRecordIssue {
                sandbox_id: id,
                instance_id: None,
                problem: pp_api::SandboxRecordProblem::UnreadableRecord,
                disk_mib: Some(1),
            }]
        );
        assert_eq!(fs::read(damaged.join(MARKER)).unwrap(), b"corrupt");
        assert_eq!(fs::read(&disk).unwrap(), DISK);
        assert_eq!(fs::read(good_archive.join("disk")).unwrap(), DISK);
    }
}

fn kept_jail(driver: &Firecracker, sandbox: Uuid) -> (Uuid, PathBuf) {
    let instance = Uuid::new_v4();
    let jail = driver.instances().join(instance.to_string());
    let disk = jail.join("root").join(rootfs::UPPER);
    fs::create_dir_all(disk.parent().unwrap()).unwrap();
    fs::write(&disk, DISK).unwrap();
    fs::write(jail.join("vm.json"), b"corrupt").unwrap();
    write_json(&jail.join(record_recovery::OWNER), &sandbox).unwrap();
    (instance, disk)
}

#[test]
fn a_kept_disk_is_never_reported_missing_or_released() {
    let root = tempfile::tempdir().unwrap();
    let mut driver = fixture_driver(root.path());
    let sandbox = Uuid::new_v4();
    let (instance, disk) = kept_jail(&driver, sandbox);
    driver.sandbox_record_issues =
        record_recovery::scan_jails(&driver.instances(), root.path()).unwrap();
    assert_eq!(driver.sandbox_record_issues.len(), 1);
    assert_eq!(driver.sandbox_record_issues[0].sandbox_id, sandbox);
    assert_eq!(driver.sandbox_record_issues[0].instance_id, Some(instance));
    assert_eq!(
        driver.hosted_lease_status(sandbox).unwrap(),
        crate::LeaseStatus::Quarantined { expired: false }
    );
    assert!(!driver.release_hosted_disk(sandbox).unwrap());
    assert!(!driver.confirm_hosted_disk_missing(sandbox).unwrap());
    assert!(driver.delete(sandbox).is_err());
    assert_eq!(fs::read(disk).unwrap(), DISK);
}

#[test]
fn a_kept_disk_with_a_known_owner_does_not_stop_other_restores() {
    let root = tempfile::tempdir().unwrap();
    let driver = fixture_driver(root.path());
    let sandbox = Uuid::new_v4();
    let (_, disk) = kept_jail(&driver, sandbox);
    let jail = disk.parent().unwrap().parent().unwrap();
    fs::write(jail.join(MARKER), b"corrupt").unwrap();
    assert!(driver.confirm_hosted_disk_missing(sandbox).is_err());
    assert!(driver.confirm_hosted_disk_missing(Uuid::new_v4()).unwrap());
    // Without any record of its owner, this disk could belong to anyone.
    fs::remove_file(jail.join(record_recovery::OWNER)).unwrap();
    assert!(driver.confirm_hosted_disk_missing(Uuid::new_v4()).is_err());
}

#[test]
fn only_a_failed_pool_cleanup_is_offered_for_another_removal() {
    let root = tempfile::tempdir().unwrap();
    let driver = fixture_driver(root.path());
    let (pool, directory) = insert_vm(&driver, true, false);
    assert!(driver.unused_pool_vms().unwrap().is_empty());
    fs::remove_dir(&directory).unwrap();
    fs::write(&directory, b"").unwrap();
    assert!(driver.delete(pool).is_err());
    let (sandbox, blocked) = insert_vm(&driver, false, false);
    fs::remove_dir(&blocked).unwrap();
    fs::write(&blocked, b"").unwrap();
    assert!(driver.delete(sandbox).is_err());
    assert_eq!(driver.unused_pool_vms().unwrap(), [pool]);
    fs::remove_file(directory.with_extension("deleting")).unwrap();
    driver.delete(pool).unwrap();
    assert!(driver.unused_pool_vms().unwrap().is_empty());
}

#[test]
fn deleting_retained_disk_keeps_the_staged_backup_readable() {
    use std::io::{Read, Seek, Write};

    let root = tempfile::tempdir().unwrap();
    let driver = fixture_driver(root.path());
    fs::create_dir_all(driver.instances()).unwrap();
    fs::create_dir(&driver.snapshots).unwrap();
    let id = Uuid::new_v4();
    let archive = driver.retained_dir.join(id.to_string());
    seed_archive(&archive, id);
    let mut staged = driver.backup_disk(DISK.len() as u64).unwrap();
    // Populate the same staging directory used for captures without requiring
    // reflink support from the unit test filesystem.
    staged
        .file
        .write_all(&fs::read(archive.join("disk")).unwrap())
        .unwrap();
    staged.file.rewind().unwrap();

    driver.delete(id).unwrap();
    assert!(!archive.exists());
    assert_eq!(fs::read(staged.file.path()).unwrap(), DISK);
    let mut upload = Vec::new();
    staged.file.read_to_end(&mut upload).unwrap();
    assert_eq!(upload, DISK);
}
