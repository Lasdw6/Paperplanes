//! Hosted sandboxes that slept through a host reboot. The boot ID in the saved
//! records stands in for the reboot. The release test restarts a real server.
use super::*;
use pp_api::power::SleepState;

pub(super) fn pretend_reboot(vmm: &Firecracker, id: Uuid) {
    let directory = vmm.machine(id).unwrap().directory.clone();
    let earlier = serde_json::json!(Uuid::new_v4());
    for (file, field) in [
        ("sleep.json", "/compatibility/boot_id"),
        ("retain.json", "/boot_deadline/boot_id"),
    ] {
        let path = directory.join(file);
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        let mut record: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        *record.pointer_mut(field).unwrap() = earlier.clone();
        write_json(&path, &record).unwrap();
    }
}

fn sleep_hosted(vmm: &Firecracker, id: Uuid) {
    setup_sleep_guest(vmm, id);
    exec(vmm, id, "echo kept >/root/on-disk; sync");
    vmm.install_hosted_lease(id, 600, 900).unwrap();
    sleep_when_ready(vmm, id, sleep_policy());
}

fn check_disk_start(vmm: &Firecracker, id: Uuid) {
    let power = vmm.sandbox_power(id).unwrap();
    assert_eq!((power.power, power.boot), (SleepState::Asleep, 1));
    assert_eq!(power.snapshot_bytes, 0);
    assert!(!power.waiting_for_boot_confirmation);
    let root = vmm.machine(id).unwrap().root().to_owned();
    assert!(!root.join("sleep-memory").exists());
    assert!(!root.join("sleep-vmstate").exists());

    // The lease can still be renewed while the sandbox sleeps.
    let lease = VmLease {
        revision: 2,
        expires_at_ms: crate::unix_millis().unwrap() + 700_000,
    };
    assert!(vmm.set_hosted_lease(id, lease).unwrap());

    assert!(!vmm.wake(id, true).unwrap());
    let power = vmm.sandbox_power(id).unwrap();
    assert_eq!((power.power, power.boot), (SleepState::Awake, 2));
    assert_eq!(
        power.wake_reason.as_deref(),
        Some("memory_checkpoint_unavailable")
    );
    assert_eq!(
        exec(
            vmm,
            id,
            "cat /root/on-disk; test ! -e /dev/shm/sleep-marker"
        ),
        "kept\n"
    );
    // The next sleep saves memory again.
    sleep_when_ready(vmm, id, sleep_policy());
    assert!(vmm.wake(id, false).unwrap());
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn a_confirmed_sleeper_starts_from_disk_after_a_reboot() {
    let fixture = Fixture::from_env();
    let vmm = sleep_enabled_fixture(&fixture);
    let _reaper = vmm.start_exit_reaper().unwrap();
    let id = Uuid::new_v4();
    sleep_hosted(&vmm, id);
    pretend_reboot(&vmm, id);
    assert!(vmm.sandbox_power(id).unwrap().waiting_for_boot_confirmation);
    drop(_reaper);
    drop(vmm);

    let vmm = sleep_enabled_fixture(&fixture);
    let _reaper = vmm.start_exit_reaper().unwrap();
    assert!(vmm.power_inventory().unwrap().sleeping.contains_key(&id));
    assert!(matches!(
        vmm.wake(id, true),
        Err(VmmError::BootConfirmationRequired)
    ));
    // Repeating a lost confirmation changes nothing.
    assert!(vmm.keep_sleeping_placement(id, 1).unwrap());
    assert!(vmm.keep_sleeping_placement(id, 1).unwrap());
    check_disk_start(&vmm, id);
    // A sandbox that is awake is not kept, and one asleep in this boot keeps
    // its memory.
    assert!(!vmm.keep_sleeping_placement(id, 1).unwrap());
    sleep_when_ready(&vmm, id, sleep_policy());
    assert!(vmm.keep_sleeping_placement(id, 1).unwrap());
    assert!(vmm.wake(id, false).unwrap());
    vmm.delete(id).unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn on_wake_runs_for_the_disk_start_after_a_reboot() {
    use pp_api::power::{OnWakeStatus, WakeSource};
    let fixture = Fixture::from_env();
    let vmm = sleep_enabled_fixture(&fixture);
    let id = Uuid::new_v4();
    setup_sleep_guest(&vmm, id);
    vmm.install_hosted_lease(id, 600, 900).unwrap();
    let record = r#"echo "$PAPERPLANES_WAKE $PAPERPLANES_BOOT" >>/root/wakes; sync"#;
    let command = pp_profile::OnWake {
        argv: vec!["/bin/sh".into(), "-c".into(), record.into()],
        timeout_ms: 10_000,
        wait_ms: 5_000,
    };
    vmm.set_on_wake(id, Some(command)).unwrap();
    sleep_when_ready(&vmm, id, sleep_policy());
    pretend_reboot(&vmm, id);
    drop(vmm);

    // Neither the restart nor the confirmation is a wake.
    let vmm = sleep_enabled_fixture(&fixture);
    let _reaper = vmm.start_exit_reaper().unwrap();
    assert!(vmm.keep_sleeping_placement(id, 1).unwrap());
    assert!(vmm.sandbox_power(id).unwrap().on_wake.is_none());
    assert!(!vmm.wake(id, true).unwrap());
    assert_eq!(exec(&vmm, id, "cat /root/wakes"), "disk 2\n");
    wait_for(|| {
        let run = vmm.sandbox_power(id).unwrap().on_wake.unwrap();
        run.status == OnWakeStatus::Succeeded
    });
    let run = vmm.sandbox_power(id).unwrap().on_wake.unwrap();
    assert_eq!((run.source, run.boot), (WakeSource::Disk, 2));
    assert!(!vmm.wake(id, true).unwrap());
    assert_eq!(exec(&vmm, id, "cat /root/wakes"), "disk 2\n");
    vmm.delete(id).unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn kept_sleepers_use_no_slot_until_they_wake() {
    let fixture = Fixture::from_env();
    let open = || {
        let mut vmm = fixture.open_with_density(2);
        Arc::get_mut(&mut vmm).unwrap().set_sleep_options(true, 1);
        vmm
    };
    let vmm = open();
    let kept = [Uuid::new_v4(), Uuid::new_v4()];
    for id in kept {
        sleep_hosted(&vmm, id);
    }
    for id in kept {
        pretend_reboot(&vmm, id);
    }
    drop(vmm);

    let vmm = open();
    let _reaper = vmm.start_exit_reaper().unwrap();
    for id in kept {
        assert!(vmm.keep_sleeping_placement(id, 1).unwrap());
    }
    let counts = || {
        let inventory = vmm.power_inventory().unwrap();
        assert!(
            inventory
                .awake
                .iter()
                .all(|id| !inventory.sleeping.contains_key(id))
        );
        (inventory.awake.len(), inventory.sleeping.len())
    };
    assert_eq!(counts(), (0, 2));
    // Two places, of which one stays free for a wake.
    let (profile, config) = profile_and_config(&vmm);
    let running = start(&vmm, &profile, &config);
    assert_eq!(counts(), (1, 2));
    let StartMode::Warm { warmup, .. } = &profile.start else {
        unreachable!()
    };
    let refused = vmm.start_warm(
        Uuid::new_v4(),
        &profile.id,
        warmup,
        &config,
        CreateCheck::default(),
    );
    assert!(
        matches!(
            refused,
            Err(VmmError::HostCapacity {
                resource: crate::firecracker::WAKE_RESERVED_SLOTS,
                ..
            })
        ),
        "{refused:?}"
    );
    assert!(!vmm.wake(kept[0], true).unwrap());
    assert_eq!(counts(), (2, 1));
    // The other sleeper waits for room and loses nothing.
    assert!(matches!(
        vmm.wake(kept[1], true),
        Err(VmmError::HostCapacity { .. })
    ));
    assert_eq!(counts(), (2, 1));
    vmm.delete(running).unwrap();
    assert!(!vmm.wake(kept[1], true).unwrap());
    assert_eq!(counts(), (2, 0));
    for id in kept {
        assert_eq!(exec(&vmm, id, "cat /root/on-disk"), "kept\n");
        assert_eq!(vmm.sandbox_power(id).unwrap().boot, 2);
        vmm.delete(id).unwrap();
    }
    vmm.shutdown_warm_pool().unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn a_confirmation_finishes_after_the_node_dies() {
    const CASE: &str =
        "firecracker::warm::metal_tests::reboot::a_confirmation_finishes_after_the_node_dies";
    let fixture = Fixture::from_env();
    if let Ok(id) = env::var("PP_SLEEP_TEST_ID") {
        let vmm = sleep_enabled_fixture(&fixture);
        let id = id.parse().unwrap();
        sleep_hosted(&vmm, id);
        pretend_reboot(&vmm, id);
        vmm.keep_sleeping_placement(id, 1).unwrap();
        panic!("fault was not reached");
    }
    for point in ["reboot_kept", "reboot_lease_moved"] {
        let id = Uuid::new_v4();
        let exit = Command::new(env::current_exe().unwrap())
            .args(["--ignored", "--exact", CASE, "--nocapture"])
            .env("PP_SLEEP_TEST_FAULT", point)
            .env("PP_SLEEP_TEST_ID", id.to_string())
            .status()
            .unwrap();
        assert_eq!(exit.code(), Some(72), "{point}");
        let vmm = sleep_enabled_fixture(&fixture);
        let _reaper = vmm.start_exit_reaper().unwrap();
        assert!(vmm.keep_sleeping_placement(id, 1).unwrap(), "{point}");
        check_disk_start(&vmm, id);
        vmm.delete(id).unwrap();
    }
}
