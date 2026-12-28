use super::*;
use crate::firecracker::{disk_mib, host};
use crate::{PlacementLease, PlacementPreparation};

fn order(vmm: &Firecracker, id: Uuid, generation: u64) -> PlacementLease {
    let now = crate::unix_millis().unwrap();
    let expires_at_ms = match vmm.hosted_lease_status(id).unwrap() {
        LeaseStatus::Retired {
            lease: Some(previous),
            ..
        } => previous.expires_at_ms,
        _ => now + 180_000,
    };
    PlacementLease {
        generation,
        boot_id: vmm.boot_id,
        lease: VmLease {
            revision: generation + 10,
            expires_at_ms,
        },
        maximum_expires_at_ms: now + 240_000,
    }
}

fn original(vmm: &Firecracker, id: Uuid) -> MachineConfig {
    let (_, config) = profile_and_config(vmm);
    vmm.create(id, &config).unwrap();
    vmm.start(id).unwrap();
    exec(vmm, id, "printf original > /root/placement-file; sync");
    vmm.install_hosted_lease(id, 180, 240).unwrap();
    vmm.retire(id).unwrap();
    config
}

fn start_retained(
    vmm: &Firecracker,
    id: Uuid,
    config: &MachineConfig,
    lease: PlacementLease,
) -> u64 {
    assert!(matches!(
        vmm.prepare_placement(id, lease, true).unwrap(),
        PlacementPreparation::New
    ));
    let (disk, layout) = vmm.stage_retained_placement(id).unwrap();
    vmm.boot_placement_disk(id, config, disk, &layout, lease, CreateCheck::default())
        .unwrap();
    vmm.finish_placement(id, true).unwrap()
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn same_id_survives_retained_and_portable_placement() {
    let fixture = Fixture::from_env();
    let mut vmm = fixture.open();
    let id = Uuid::new_v4();
    let config = original(&vmm, id);
    let lease = order(&vmm, id, 2);
    let uncertain_jail = fixture.jails().join(Uuid::new_v4().to_string());
    fs::create_dir(&uncertain_jail).unwrap();
    assert!(vmm.prepare_placement(id, lease, true).is_err());
    fs::remove_dir(uncertain_jail).unwrap();
    let disk_budget = disk_mib(&config.resources);
    let free = host::available_disk_mib(&vmm.jails, 0, 0).unwrap();
    Arc::get_mut(&mut vmm).unwrap().limits.disk_reserve_mib = free.saturating_sub(disk_budget + 2);
    let bytes = u64::from(config.resources.disk_mb.get()) * host::MIB;
    assert!(matches!(
        vmm.stage_backup_disk(bytes),
        Err(VmmError::HostCapacity { .. })
    ));
    let ready = start_retained(&vmm, id, &config, lease);
    assert_eq!(exec(&vmm, id, "cat /root/placement-file"), "original");
    assert!(
        matches!(vmm.prepare_placement(id, lease, true).unwrap(), PlacementPreparation::Ready(saved) if saved == ready)
    );
    assert!(vmm.check_placement_guest(id, 1).is_err());
    assert!(vmm.check_placement_guest(id, 2).is_ok());
    Arc::get_mut(&mut vmm).unwrap().limits.disk_reserve_mib = 0;
    vmm.retire(id).unwrap();
    let (disk, layout, _) = vmm.capture_retained_backup(id).unwrap();
    // A separate host has the verified portable bytes and no local copy.
    vmm.delete(id).unwrap();
    let lease = order(&vmm, id, 3);
    assert!(matches!(
        vmm.prepare_placement(id, lease, false).unwrap(),
        PlacementPreparation::New
    ));
    vmm.boot_placement_disk(id, &config, disk, &layout, lease, CreateCheck::default())
        .unwrap();
    vmm.finish_placement(id, true).unwrap();
    assert_eq!(exec(&vmm, id, "cat /root/placement-file"), "original");
    assert_eq!(vmm.machines().unwrap().len(), 1);
    vmm.delete(id).unwrap();

    let retry_id = Uuid::new_v4();
    let retry = order(&vmm, retry_id, 2);
    assert!(matches!(
        vmm.prepare_placement(retry_id, retry, false).unwrap(),
        PlacementPreparation::New
    ));
    vmm.retry_placement(retry_id, retry.generation).unwrap();
    vmm.fence_placement(retry_id, retry.generation).unwrap();
    assert!(matches!(
        vmm.prepare_placement(retry_id, retry, false),
        Err(VmmError::NotFound(id)) if id == retry_id
    ));
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn same_id_placement_recovers_between_durable_steps() {
    let fixture = Fixture::from_env();
    if let Ok(id) = env::var("PP_TEST_PLACEMENT_CHILD") {
        let id = id.parse().unwrap();
        let vmm = fixture.open();
        let (_, config) = profile_and_config(&vmm);
        start_retained(&vmm, id, &config, order(&vmm, id, 2));
        panic!("placement did not pause");
    }
    let steps = [
        "intent",
        "copy",
        "source_renamed",
        "disk_installed",
        "lease_saved",
        "spawned",
        "lease_armed",
        "guest_ready",
        "ready_saved",
        "discard_saved",
        "discard_renamed",
    ];
    for step in steps {
        let id = Uuid::new_v4();
        {
            let vmm = fixture.open();
            original(&vmm, id);
        }
        let mut child = CrashChild(Command::new(env::current_exe().unwrap())
            .args(["--ignored", "--nocapture", "--exact",
                   "firecracker::warm::metal_tests::placement::same_id_placement_recovers_between_durable_steps"])
            .env("PP_TEST_PLACEMENT_CHILD", id.to_string())
            .env("PP_TEST_PLACEMENT_PAUSE", step)
            .spawn().unwrap());
        let marker = fixture.directory.join(format!("{id}.{step}"));
        wait_for(|| {
            assert!(
                child.0.try_wait().unwrap().is_none(),
                "child exited before {step}"
            );
            marker.exists()
        });
        child.kill();
        fs::remove_file(marker).unwrap();
        let vmm = fixture.open();
        assert!(vmm.machines().unwrap().is_empty(), "left compute at {step}");
        assert!(
            !cgroup_root().join(id.to_string()).exists(),
            "left cgroup at {step}"
        );
        assert!(vmm.prepare_placement(id, order(&vmm, id, 1), true).is_err());
        assert!(matches!(
            vmm.prepare_placement(id, order(&vmm, id, 2), true).unwrap(),
            PlacementPreparation::Stopped
        ));
        assert!(matches!(
            vmm.hosted_lease_status(id).unwrap(),
            LeaseStatus::Retired { .. }
        ));
        let (_, config) = profile_and_config(&vmm);
        start_retained(&vmm, id, &config, order(&vmm, id, 3));
        assert_eq!(vmm.machines().unwrap().len(), 1);
        assert_eq!(
            exec(&vmm, id, "cat /root/placement-file"),
            "original",
            "{step}"
        );
        vmm.fence_placement(id, 3).unwrap();
        vmm.delete(id).unwrap();
        assert!(
            vmm.prepare_placement(id, order(&vmm, id, 3), false)
                .is_err()
        );
        eprintln!("{step}: one recoverable disk and no duplicate VM");
    }
}
