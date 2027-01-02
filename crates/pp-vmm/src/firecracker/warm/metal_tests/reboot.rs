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

// What the owner sends for a sandbox that no order ever placed.
pub(super) fn first() -> crate::KeptPlacement {
    crate::KeptPlacement {
        generation: 1,
        ..Default::default()
    }
}

/// No process outlives a real reboot. A killed VM leaves cgroup.procs at once, but
/// the node counts it as live until the kernel has taken it down.
fn wait_until_gone(physical: Uuid) {
    let cgroups = crate::firecracker::host::cgroup_root();
    wait_for(|| !crate::firecracker::survivor_populated(&cgroups, physical).unwrap());
}

/// Stops the node, which ends every hosted VM as a shutdown does, and makes the
/// records say that the machine was in another boot.
fn shut_down(vmm: Arc<Firecracker>, reaper: crate::firecracker::ExitReaper, awake: &[Uuid]) {
    let state = vmm.upgrade_state.clone();
    let jails: Vec<_> = awake
        .iter()
        .map(|id| vmm.machine(*id).unwrap().directory.clone())
        .collect();
    let vms: Vec<_> = vmm
        .machines()
        .unwrap()
        .values()
        .map(|vm| vm.record.id)
        .collect();
    drop(reaper);
    assert!(Arc::into_inner(vmm).is_some());
    vms.into_iter().for_each(wait_until_gone);
    let earlier = serde_json::json!(Uuid::new_v4());
    for jail in jails {
        let path = jail.join("retain.json");
        let mut record: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        *record.pointer_mut("/boot_deadline/boot_id").unwrap() = earlier.clone();
        write_json(&path, &record).unwrap();
    }
    write_json(&state.join("node-boot.json"), &earlier).unwrap();
}

fn sleep_hosted(vmm: &Firecracker, id: Uuid) {
    setup_sleep_guest(vmm, id);
    exec(vmm, id, "echo kept >/root/on-disk; sync");
    vmm.install_hosted_lease(id, 600, 900).unwrap();
    sleep_when_ready(vmm, id, background_sleep_policy());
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

    assert!(!wake_when_ready(vmm, id, true).unwrap());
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
    sleep_when_ready(vmm, id, background_sleep_policy());
    assert!(wake_when_ready(vmm, id, false).unwrap());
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
        wake_when_ready(&vmm, id, true),
        Err(VmmError::BootConfirmationRequired)
    ));
    // Repeating a lost confirmation changes nothing.
    assert!(vmm.keep_sleeping_placement(id, first()).unwrap());
    assert!(vmm.keep_sleeping_placement(id, first()).unwrap());
    check_disk_start(&vmm, id);
    // A sandbox that is awake is not kept, and one asleep in this boot keeps
    // its memory.
    assert!(!vmm.keep_sleeping_placement(id, first()).unwrap());
    sleep_when_ready(&vmm, id, background_sleep_policy());
    assert!(vmm.keep_sleeping_placement(id, first()).unwrap());
    assert!(wake_when_ready(&vmm, id, false).unwrap());
    vmm.delete(id).unwrap();
}

/// Nobody confirmed it here, so it may run elsewhere. Its disk can be read, and it can be
/// given up, but it never starts.
#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn an_unconfirmed_sandbox_can_be_backed_up_and_released_after_a_reboot() {
    let fixture = Fixture::from_env();
    let vmm = sleep_enabled_fixture(&fixture);
    let reaper = vmm.start_exit_reaper().unwrap();
    let [asleep, awake] = [Uuid::new_v4(), Uuid::new_v4()];
    sleep_hosted(&vmm, asleep);
    setup_sleep_guest(&vmm, awake);
    exec(&vmm, awake, "echo kept >/root/on-disk; sync");
    vmm.install_hosted_lease(awake, 600, 900).unwrap();
    pretend_reboot(&vmm, asleep);
    shut_down(vmm, reaper, &[awake]);

    let vmm = sleep_enabled_fixture(&fixture);
    let _reaper = vmm.start_exit_reaper().unwrap();
    for id in [asleep, awake] {
        let (mut disk, ..) = vmm.capture_disk(id).unwrap();
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(disk.file.as_file_mut(), &mut bytes).unwrap();
        assert!(bytes.windows(8).any(|bytes| bytes == b"on-disk\0"));
        let power = vmm.sandbox_power(id).unwrap();
        assert_eq!(power.power, SleepState::Asleep);
        assert!(power.waiting_for_boot_confirmation);
        assert!(!vmm.machine(id).unwrap().alive().unwrap());
        let release = crate::Release {
            host_id: "elsewhere".into(),
            disk: pp_api::placement::LastDisk::Saved(Some(Uuid::new_v4())),
            parked_at_ms: power.parked_at_ms,
            running: false,
        };
        assert!(power.parked_at_ms.is_some());
        assert!(vmm.retire_placement_through(id, 1, Some(&release)).unwrap());
        assert!(!vmm.keep_sleeping_placement(id, first()).unwrap_or(false));
        assert!(vmm.wake(id, true).is_err());
        vmm.delete(id).unwrap();
    }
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
    sleep_when_ready(&vmm, id, background_sleep_policy());
    pretend_reboot(&vmm, id);
    drop(vmm);

    // Neither the restart nor the confirmation is a wake.
    let vmm = sleep_enabled_fixture(&fixture);
    let _reaper = vmm.start_exit_reaper().unwrap();
    assert!(vmm.keep_sleeping_placement(id, first()).unwrap());
    assert!(vmm.sandbox_power(id).unwrap().on_wake.is_none());
    assert!(!wake_when_ready(&vmm, id, true).unwrap());
    assert_eq!(exec(&vmm, id, "cat /root/wakes"), "disk 2\n");
    wait_for(|| {
        let run = vmm.sandbox_power(id).unwrap().on_wake.unwrap();
        run.status == OnWakeStatus::Succeeded
    });
    let run = vmm.sandbox_power(id).unwrap().on_wake.unwrap();
    assert_eq!((run.source, run.boot), (WakeSource::Disk, 2));
    assert!(!wake_when_ready(&vmm, id, true).unwrap());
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
        assert!(vmm.keep_sleeping_placement(id, first()).unwrap());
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
        vmm.keep_sleeping_placement(id, first()).unwrap();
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
        assert!(vmm.keep_sleeping_placement(id, first()).unwrap(), "{point}");
        check_disk_start(&vmm, id);
        vmm.delete(id).unwrap();
    }
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn a_sandbox_that_was_awake_starts_from_disk_after_a_reboot() {
    let fixture = Fixture::from_env();
    let vmm = sleep_enabled_fixture(&fixture);
    let reaper = vmm.start_exit_reaper().unwrap();
    // One never slept and one slept before.
    let [fresh, woken] = [Uuid::new_v4(), Uuid::new_v4()];
    for id in [fresh, woken] {
        setup_sleep_guest(&vmm, id);
        exec(&vmm, id, "echo kept >/root/on-disk; sync");
        vmm.install_hosted_lease(id, 600, 900).unwrap();
    }
    sleep_when_ready(&vmm, woken, background_sleep_policy());
    assert!(vmm.wake(woken, false).unwrap());
    shut_down(vmm, reaper, &[fresh, woken]);

    // Neither the switch for sleep nor a second start of the node matters.
    drop(fixture.open());
    let vmm = fixture.open();
    let _reaper = vmm.start_exit_reaper().unwrap();
    let maximum = crate::unix_millis().unwrap() + 800_000;
    for id in [fresh, woken] {
        assert_eq!(
            vmm.power_inventory().unwrap().sleeping.get(&id),
            Some(&SleepState::Asleep)
        );
        assert!(vmm.sandbox_power(id).unwrap().waiting_for_boot_confirmation);
        assert!(matches!(
            wake_when_ready(&vmm, id, true),
            Err(VmmError::BootConfirmationRequired)
        ));
        let kept = crate::KeptPlacement {
            lease_maximum_ms: Some(maximum),
            on_wake: Some(pp_profile::OnWake {
                argv: vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    "echo \"$PAPERPLANES_WAKE $PAPERPLANES_BOOT\" >>/root/wakes; sync".into(),
                ],
                timeout_ms: 10_000,
                wait_ms: 5_000,
            }),
            ..first()
        };
        assert!(vmm.keep_sleeping_placement(id, kept.clone()).unwrap());
        assert!(vmm.keep_sleeping_placement(id, kept).unwrap());
        // The lease goes on, up to the owner's limit.
        let lease = |revision, expires_at_ms| VmLease {
            revision,
            expires_at_ms,
        };
        assert!(
            !vmm.set_hosted_lease(id, lease(2, maximum + 60_000))
                .unwrap()
        );
        assert!(vmm.set_hosted_lease(id, lease(2, maximum)).unwrap());

        assert!(!wake_when_ready(&vmm, id, true).unwrap());
        let power = vmm.sandbox_power(id).unwrap();
        assert_eq!((power.power, power.boot), (SleepState::Awake, 2));
        assert_eq!(
            power.wake_reason.as_deref(),
            Some("memory_checkpoint_unavailable")
        );
        assert_eq!(
            exec(&vmm, id, "cat /root/on-disk /root/wakes"),
            "kept\ndisk 2\n"
        );
        vmm.delete(id).unwrap();
    }
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn a_lease_that_ends_during_a_reboot_stays_ended() {
    let fixture = Fixture::from_env();
    let vmm = sleep_enabled_fixture(&fixture);
    let reaper = vmm.start_exit_reaper().unwrap();
    let ended = Uuid::new_v4();
    setup_sleep_guest(&vmm, ended);
    vmm.install_hosted_lease(ended, 2, 900).unwrap();
    shut_down(vmm, reaper, &[ended]);
    thread::sleep(Duration::from_secs(2));

    let vmm = sleep_enabled_fixture(&fixture);
    let _reaper = vmm.start_exit_reaper().unwrap();
    assert!(matches!(
        vmm.hosted_lease_status(ended).unwrap(),
        LeaseStatus::Retired { expired: true, .. }
    ));
    assert!(!vmm.keep_sleeping_placement(ended, first()).unwrap());
    vmm.delete(ended).unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn a_reboot_does_not_revive_what_was_already_ended() {
    let fixture = Fixture::from_env();
    let vmm = sleep_enabled_fixture(&fixture);
    let reaper = vmm.start_exit_reaper().unwrap();
    let [restarted, fenced] = [Uuid::new_v4(), Uuid::new_v4()];
    for id in [restarted, fenced] {
        setup_sleep_guest(&vmm, id);
        vmm.install_hosted_lease(id, 600, 900).unwrap();
    }
    vmm.fence_placement_launch(fenced, 1, None).unwrap();
    shut_down(vmm, reaper, &[fenced]);

    let vmm = sleep_enabled_fixture(&fixture);
    let _reaper = vmm.start_exit_reaper().unwrap();
    for id in [restarted, fenced] {
        // The disk is archived, as after any other stop.
        assert!(matches!(
            vmm.hosted_lease_status(id).unwrap(),
            LeaseStatus::Retired { expired: false, .. }
        ));
        assert!(!vmm.keep_sleeping_placement(id, first()).unwrap());
        vmm.delete(id).unwrap();
    }
}

/// Runs `case` in another process until it stops at `point`. The node and its VMs are
/// gone then, and every record names an earlier boot.
fn cut_power(fixture: &Fixture, case: &str, point: &str, id: Uuid, asleep: bool) {
    let exit = Command::new(env::current_exe().unwrap())
        .args(["--ignored", "--exact", case, "--nocapture"])
        .env("PP_SLEEP_TEST_FAULT", point)
        .env("PP_SLEEP_TEST_ID", id.to_string())
        .env("PP_SLEEP_TEST_ASLEEP", asleep.to_string())
        .status()
        .unwrap();
    assert_eq!(exit.code(), Some(72), "{point}");
    let earlier = serde_json::json!(Uuid::new_v4());
    for entry in fs::read_dir(fixture.jails()).unwrap() {
        let jail = entry.unwrap();
        let name = jail.file_name().into_string().unwrap();
        let physical = name.trim_end_matches(".deleting");
        wait_until_gone(physical.parse().unwrap());
        for (file, field) in [
            ("sleep.json", "/compatibility/boot_id"),
            ("retain.json", "/boot_deadline/boot_id"),
        ] {
            let path = jail.path().join(file);
            if let Ok(bytes) = fs::read(&path) {
                let mut record: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                *record.pointer_mut(field).unwrap() = earlier.clone();
                write_json(&path, &record).unwrap();
            }
        }
    }
    let boot = fixture.directory.join("state/node-boot.json");
    assert!(boot.exists());
    write_json(&boot, &earlier).unwrap();
}

/// Memory that was only partly saved, or that belongs to an older disk, is never used.
#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn a_power_cut_during_a_sleep_starts_from_disk() {
    check_power_cuts(
        "a_power_cut_during_a_sleep_starts_from_disk",
        ["paused", "sparsified", "saved"],
    );
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn a_power_cut_during_a_wake_starts_from_disk() {
    check_power_cuts(
        "a_power_cut_during_a_wake_starts_from_disk",
        ["loaded", "consumed", "resumed"],
    );
}

fn check_power_cuts(test: &str, points: [&str; 3]) {
    let fixture = Fixture::from_env();
    if let Ok(id) = env::var("PP_SLEEP_TEST_ID") {
        let vmm = sleep_enabled_fixture(&fixture);
        let id = id.parse().unwrap();
        sleep_hosted(&vmm, id);
        wake_when_ready(&vmm, id, false).unwrap();
        panic!("fault was not reached");
    }
    let case = format!("firecracker::warm::metal_tests::reboot::{test}");
    for point in points {
        eprintln!("power cut at {point}");
        let id = Uuid::new_v4();
        cut_power(&fixture, &case, point, id, false);
        let vmm = sleep_enabled_fixture(&fixture);
        let _reaper = vmm.start_exit_reaper().unwrap();
        assert!(matches!(
            wake_when_ready(&vmm, id, true),
            Err(VmmError::BootConfirmationRequired)
        ));
        let kept = crate::KeptPlacement {
            lease_maximum_ms: Some(crate::unix_millis().unwrap() + 800_000),
            ..first()
        };
        assert!(vmm.keep_sleeping_placement(id, kept).unwrap(), "{point}");
        check_disk_start(&vmm, id);
        vmm.delete(id).unwrap();
    }
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn a_power_cut_during_a_delete_leaves_nothing_that_starts() {
    const CASE: &str = "firecracker::warm::metal_tests::reboot::a_power_cut_during_a_delete_leaves_nothing_that_starts";
    let fixture = Fixture::from_env();
    if let Ok(id) = env::var("PP_SLEEP_TEST_ID") {
        let vmm = sleep_enabled_fixture(&fixture);
        let id = id.parse().unwrap();
        if env::var("PP_SLEEP_TEST_ASLEEP").as_deref() == Ok("true") {
            sleep_hosted(&vmm, id);
        } else {
            setup_sleep_guest(&vmm, id);
            vmm.install_hosted_lease(id, 600, 900).unwrap();
        }
        vmm.delete(id).unwrap();
        panic!("fault was not reached");
    }
    for (point, asleep) in [
        ("delete_stopped", false),
        ("delete_stopped", true),
        ("delete_renamed", false),
        ("delete_renamed", true),
    ] {
        eprintln!("power cut at {point}, asleep: {asleep}");
        let id = Uuid::new_v4();
        cut_power(&fixture, CASE, point, id, asleep);
        let vmm = sleep_enabled_fixture(&fixture);
        let _reaper = vmm.start_exit_reaper().unwrap();
        let left = vmm.power_inventory().unwrap();
        assert!(left.awake.is_empty());
        if point == "delete_stopped" {
            // The files are complete. The server remembers the delete, so it never
            // confirms this one, and the repeated delete removes it.
            assert!(left.sleeping.contains_key(&id));
            assert!(matches!(
                wake_when_ready(&vmm, id, true),
                Err(VmmError::BootConfirmationRequired)
            ));
        } else {
            assert!(left.sleeping.is_empty());
            assert!(!vmm.keep_sleeping_placement(id, first()).unwrap());
        }
        vmm.delete(id).unwrap();
        assert!(vmm.power_inventory().unwrap().sleeping.is_empty());
        assert_eq!(fs::read_dir(fixture.jails()).unwrap().count(), 0);
    }
}

/// The system can end the guests before it stops the node, or the other way round.
#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn a_guest_that_ends_while_the_node_stops_is_not_archived() {
    let fixture = Fixture::from_env();
    let vmm = sleep_enabled_fixture(&fixture);
    let reaper = vmm.start_exit_reaper().unwrap();
    let id = Uuid::new_v4();
    setup_sleep_guest(&vmm, id);
    exec(&vmm, id, "echo kept >/root/on-disk; sync");
    vmm.install_hosted_lease(id, 600, 900).unwrap();
    let jail = vmm.machine(id).unwrap().directory.clone();
    signal_exit(&vmm, id);
    thread::sleep(Duration::from_millis(600));
    // The node hears of the shutdown only now.
    vmm.keep_exits_for_next_start();
    thread::sleep(Duration::from_secs(2));
    assert!(jail.exists());
    assert!(!vmm.retained_dir.join(id.to_string()).exists());
    shut_down(vmm, reaper, &[id]);

    let vmm = sleep_enabled_fixture(&fixture);
    let _reaper = vmm.start_exit_reaper().unwrap();
    let kept = crate::KeptPlacement {
        lease_maximum_ms: Some(crate::unix_millis().unwrap() + 800_000),
        ..first()
    };
    assert!(vmm.keep_sleeping_placement(id, kept).unwrap());
    check_disk_start(&vmm, id);

    // Without a shutdown, a guest that ends is archived as before.
    signal_exit(&vmm, id);
    wait_for(|| vmm.retained_dir.join(id.to_string()).exists());
    assert!(matches!(
        vmm.hosted_lease_status(id).unwrap(),
        LeaseStatus::Retired { expired: false, .. }
    ));
    assert!(!vmm.keep_sleeping_placement(id, first()).unwrap());
    vmm.delete(id).unwrap();
}

fn signal_exit(vmm: &Firecracker, id: Uuid) {
    let vm = vmm.machine(id).unwrap();
    let physical = vm.record.id.to_string();
    let group = crate::firecracker::host::cgroup_root().join(physical);
    fs::write(group.join("cgroup.kill"), "1").unwrap();
    wait_for(|| vm.process_exited().unwrap());
}

/// Only the storage has the files of a sandbox, and its journal is damaged. After a reboot
/// nothing here may say that the copy has been used.
#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn a_damaged_journal_does_not_give_up_the_only_copy() {
    let fixture = Fixture::from_env();
    let vmm = sleep_enabled_fixture(&fixture);
    let reaper = vmm.start_exit_reaper().unwrap();
    let id = Uuid::new_v4();
    sleep_hosted(&vmm, id);
    let parked_at_ms = vmm.sandbox_power(id).unwrap().parked_at_ms.unwrap();
    let away = crate::SleepAway {
        copy: Uuid::new_v4(),
        host_id: "host".into(),
        generation: 1.try_into().unwrap(),
        record_sha256: "1".repeat(64),
        claim: Uuid::new_v4(),
        stage: crate::AwayStage::Leaving,
    };
    let note = crate::SleepCopyNote {
        copy: away.copy,
        host_id: away.host_id.clone(),
        generation: away.generation,
        parked_at_ms,
        recorded: true,
        claim: None,
    };
    let image = vmm.sleep_image(id, parked_at_ms).unwrap();
    image.sleep.save_notes(&[note]).unwrap();
    drop(image);
    vmm.leave_sleep(id, parked_at_ms, &away).unwrap();
    vmm.confirm_sleep_left(id, away.copy).unwrap();
    vmm.remove_left_files(id, away.copy).unwrap();
    let jail = vmm.machine(id).unwrap().directory.clone();
    shut_down(vmm, reaper, &[id]);
    fs::write(jail.join("sleep.json"), b"{").unwrap();

    let vmm = sleep_enabled_fixture(&fixture);
    let _reaper = vmm.start_exit_reaper().unwrap();
    assert!(vmm.power_inventory().unwrap().sleeping.contains_key(&id));
    assert!(vmm.ended_sleep_copies().unwrap().is_empty());
    assert!(vmm.keep_sleeping_placement(id, first()).unwrap());
    assert!(wake_when_ready(&vmm, id, true).is_err());
    assert!(vmm.ended_sleep_copies().unwrap().is_empty());
    vmm.delete(id).unwrap();
}
