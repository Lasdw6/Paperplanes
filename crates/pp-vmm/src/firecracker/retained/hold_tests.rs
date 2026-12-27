use super::*;
use std::num::{NonZeroU16, NonZeroU32};

const HOLD_ENV: &str = "PP_ADDITIONAL_RETAINED_CUTOVER_HOLD";
const DISK: &[u8] = b"retained disk contents";

fn with_held_archive(test: &str, check: impl FnOnce(&Firecracker, Uuid)) {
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

    let driver = fixture_driver(root.path());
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
}

fn fixture_driver(path: &Path) -> Firecracker {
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
        sleep_writer: Mutex::new(()),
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
