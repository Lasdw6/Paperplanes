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
    // Nobody got the answer. It goes on running.
    assert!(
        matches!(vmm.settle_placement(id, 2).unwrap(), PlacementPreparation::Ready(saved) if saved == ready)
    );
    assert_eq!(exec(&vmm, id, "cat /root/placement-file"), "original");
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

#[test]
#[ignore = "requires KVM fixture"]
fn placement_deletes_a_sleeping_second_generation() {
    let fixture = Fixture::from_env();
    let vmm = sleep_enabled_fixture(&fixture);
    let id = Uuid::new_v4();
    setup_sleep_guest(&vmm, id);
    vmm.install_hosted_lease(id, 180, 240).unwrap();
    let config = vmm.machine(id).unwrap().record.config.clone();
    vmm.retire(id).unwrap();
    start_retained(&vmm, id, &config, order(&vmm, id, 2));
    let mut slept = vmm.sleep(id, background_sleep_policy());
    for _ in 0..20 {
        if slept.is_ok() {
            break;
        }
        thread::sleep(Duration::from_millis(500));
        slept = vmm.sleep(id, background_sleep_policy());
    }
    slept.unwrap();
    // NodeRequest::DeletePlacement runs exactly fence_placement, then delete.
    vmm.fence_placement(id, 2).unwrap();
    vmm.delete(id).unwrap();
    assert!(vmm.confirm_hosted_disk_missing(id).unwrap());
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn a_release_during_a_sleep_or_wake_is_refused_and_the_sandbox_runs_on() {
    let fixture = Fixture::from_env();
    let vmm = sleep_enabled_fixture(&fixture);
    for state in [
        pp_api::power::SleepState::Sleeping,
        pp_api::power::SleepState::Waking,
    ] {
        let id = Uuid::new_v4();
        setup_sleep_guest(&vmm, id);
        vmm.install_hosted_lease(id, 180, 240).unwrap();
        if state == pp_api::power::SleepState::Waking {
            sleep_when_ready(&vmm, id, background_sleep_policy());
        }
        thread::scope(|scope| {
            let transition = scope.spawn(|| {
                if state == pp_api::power::SleepState::Sleeping {
                    vmm.sleep(id, background_sleep_policy())
                } else {
                    vmm.wake(id, false).map(|_| ())
                }
            });
            wait_for(|| vmm.sandbox_power(id).unwrap().power == state);
            assert!(matches!(
                vmm.retire_placement_through(id, 2, None),
                Err(VmmError::PlacementAwake)
            ));
            transition.join().unwrap().unwrap();
        });
        // Nothing was written, and the sandbox still runs with its memory.
        assert!(!vmm.placement_path(id).exists());
        vmm.wake(id, false).unwrap();
        assert_eq!(exec(&vmm, id, "cat /dev/shm/sleep-marker"), "present\n");
        assert!(matches!(
            vmm.retire_placement_through(id, 2, None),
            Err(VmmError::PlacementAwake)
        ));
        sleep_when_ready(&vmm, id, background_sleep_policy());
        assert!(vmm.retire_placement_through(id, 2, None).unwrap());
        assert!(vmm.retire_placement_through(id, 2, None).unwrap());
        assert!(vmm.placement_given_up(id, 2).unwrap().is_some());
        assert!(matches!(
            vmm.hosted_lease_status(id).unwrap(),
            LeaseStatus::Retired { .. }
        ));
        assert!(vmm.wake(id, true).is_err());
        assert!(vmm.check_placement_guest(id, 1).is_err());
        let root = vmm.retained_dir.join(id.to_string()).join("root");
        assert!(
            root.is_dir()
                && !root.join("sleep-memory").exists()
                && !root.join("sleep-vmstate").exists()
        );
        vmm.delete(id).unwrap();
    }
}

/// What it did since the sleep that was backed up must not get lost.
#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn a_release_counts_only_for_the_sleep_that_was_backed_up() {
    let fixture = Fixture::from_env();
    let vmm = sleep_enabled_fixture(&fixture);
    let id = Uuid::new_v4();
    setup_sleep_guest(&vmm, id);
    vmm.install_hosted_lease(id, 180, 240).unwrap();
    let sleep = || {
        sleep_when_ready(&vmm, id, background_sleep_policy());
        crate::Release {
            host_id: "elsewhere".into(),
            disk: pp_api::placement::LastDisk::Saved(Some(Uuid::new_v4())),
            parked_at_ms: vmm.sandbox_power(id).unwrap().parked_at_ms,
            running: false,
        }
    };
    let earlier = sleep();
    assert!(earlier.parked_at_ms.is_some());
    vmm.wake(id, false).unwrap();
    let last = sleep();
    assert_ne!(earlier.parked_at_ms, last.parked_at_ms);
    let unknown = crate::Release {
        parked_at_ms: None,
        ..last.clone()
    };
    for release in [&earlier, &unknown] {
        assert!(matches!(
            vmm.retire_placement_through(id, 2, Some(release)),
            Err(VmmError::SleepBusy)
        ));
        assert!(!vmm.placement_path(id).exists());
    }
    vmm.wake(id, false).unwrap();
    assert_eq!(exec(&vmm, id, "cat /dev/shm/sleep-marker"), "present\n");
    let last = sleep();
    for release in [&last, &earlier] {
        assert!(vmm.retire_placement_through(id, 2, Some(release)).unwrap());
        let saved = vmm.placement_given_up(id, 2).unwrap().unwrap();
        assert_eq!(saved.released.as_ref(), Some(&last));
    }
    vmm.delete(id).unwrap();
}

/// The server saw it running, and it stops before the node decides. Its disk is still there
/// and nobody saved it.
#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn a_sandbox_that_crashes_during_its_release_keeps_its_disk() {
    let fixture = Fixture::from_env();
    let vmm = sleep_enabled_fixture(&fixture);
    let _reaper = vmm.start_exit_reaper().unwrap();
    let id = Uuid::new_v4();
    setup_sleep_guest(&vmm, id);
    vmm.install_hosted_lease(id, 180, 240).unwrap();
    let seen_running = crate::Release {
        host_id: "elsewhere".into(),
        disk: pp_api::placement::LastDisk::Missing(pp_api::placement::DiskGap::Unknown),
        parked_at_ms: None,
        running: true,
    };
    assert!(matches!(
        vmm.retire_placement_through(id, 2, Some(&seen_running)),
        Err(VmmError::PlacementAwake)
    ));
    resleep::kill_guest(id);
    wait_for(|| matches!(vmm.machine(id), Err(VmmError::NotFound(_))));
    assert!(matches!(
        vmm.retire_placement_through(id, 2, Some(&seen_running)),
        Err(VmmError::SleepBusy)
    ));
    assert!(vmm.placement_given_up(id, 2).unwrap().is_none());
    // So the same order can still back it up first.
    let (disk, ..) = vmm.capture_disk(id).unwrap();
    assert!(disk.file.as_file().metadata().unwrap().len() > 0);
    drop(disk);
    let saved = crate::Release {
        disk: pp_api::placement::LastDisk::Saved(Some(Uuid::new_v4())),
        running: false,
        ..seen_running
    };
    assert!(vmm.retire_placement_through(id, 2, Some(&saved)).unwrap());
    let given_up = vmm.placement_given_up(id, 2).unwrap().unwrap();
    assert_eq!(given_up.released, Some(saved));
    vmm.delete(id).unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn placement_retires_a_lower_generation_after_a_diskless_failure() {
    let fixture = Fixture::from_env();
    let vmm = fixture.open();
    let id = Uuid::new_v4();
    assert!(matches!(
        vmm.prepare_placement(id, order(&vmm, id, 3), false)
            .unwrap(),
        PlacementPreparation::New
    ));
    vmm.finish_placement(id, false).unwrap();
    assert!(!vmm.retire_placement_through(id, 2, None).unwrap());
    assert!(vmm.confirm_hosted_disk_missing(id).unwrap());
    assert!(
        vmm.prepare_placement(id, order(&vmm, id, 2), false)
            .is_err()
    );
}

#[test]
#[ignore = "requires an isolated root-owned XFS fixture"]
fn expired_placement_leaves_no_new_intent_after_restart() {
    let fixture = Fixture::from_env();
    let vmm = fixture.open();
    let fresh = Uuid::new_v4();
    let retry_id = Uuid::new_v4();
    let mut expired = order(&vmm, fresh, 2);
    expired.lease.expires_at_ms = crate::unix_millis().unwrap();
    let mut retry = order(&vmm, retry_id, 2);
    retry.lease.expires_at_ms = crate::unix_millis().unwrap() + 2_000;

    assert!(matches!(
        vmm.prepare_placement(fresh, expired, false).unwrap(),
        PlacementPreparation::Stopped
    ));
    assert!(!vmm.placement_path(fresh).exists());
    assert!(matches!(
        vmm.prepare_placement(retry_id, retry, false).unwrap(),
        PlacementPreparation::New
    ));
    vmm.retry_placement(retry_id, retry.generation).unwrap();
    let retry_record = fs::read(vmm.placement_path(retry_id)).unwrap();
    wait_for(|| crate::unix_millis().unwrap() >= retry.lease.expires_at_ms);
    assert!(matches!(
        vmm.prepare_placement(retry_id, retry, false).unwrap(),
        PlacementPreparation::Stopped
    ));
    assert_eq!(
        fs::read(vmm.placement_path(retry_id)).unwrap(),
        retry_record
    );
    drop(vmm);

    let vmm = fixture.open();
    assert!(!vmm.placement_path(fresh).exists());
    assert!(matches!(
        vmm.prepare_placement(fresh, expired, false).unwrap(),
        PlacementPreparation::Stopped
    ));
    assert!(!vmm.placement_path(fresh).exists());
    assert!(matches!(
        vmm.prepare_placement(retry_id, retry, false).unwrap(),
        PlacementPreparation::Stopped
    ));
    assert_eq!(
        fs::read(vmm.placement_path(retry_id)).unwrap(),
        retry_record
    );
    for id in [fresh, retry_id] {
        assert!(matches!(
            vmm.prepare_placement(id, order(&vmm, id, 2), false)
                .unwrap(),
            PlacementPreparation::New
        ));
    }
}

/// Either the sandbox runs on with everything it wrote, or it was given up while it
/// slept, with everything it wrote on its disk. Never both, and nothing is lost.
#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn a_release_and_a_wake_or_sleep_at_the_same_time_never_both_win() {
    const ROUNDS: u64 = 40;
    let fixture = Fixture::from_env();
    let vmm = sleep_enabled_fixture(&fixture);
    let id = Uuid::new_v4();
    setup_sleep_guest(&vmm, id);
    vmm.install_hosted_lease(id, 3_000, 3_600).unwrap();
    let config = vmm.machine(id).unwrap().record.config.clone();
    let (mut generation, mut ran_on, mut given_up) = (1, [0, 0], [0, 0]);
    for round in 0..ROUNDS {
        // Every other round races with a sandbox that falls asleep.
        let waking = round % 2 == 0;
        let (before, after) = (format!("before-{round}"), format!("after-{round}"));
        exec(&vmm, id, &format!("printf {before} > /root/placement-file"));
        if waking {
            sleep_when_ready(&vmm, id, background_sleep_policy());
        }
        // The release starts a little earlier or later in every round.
        let (early, late) = if round % 4 < 2 {
            (0, round)
        } else {
            (round, 0)
        };
        let barrier = std::sync::Barrier::new(2);
        let (used, released) = thread::scope(|scope| {
            let used = scope.spawn(|| {
                barrier.wait();
                thread::sleep(Duration::from_micros(early * 400));
                if waking {
                    // What a customer gets to write counts as soon as it is answered.
                    vmm.wake(id, false).map(|_| {
                        drop(exec(
                            &vmm,
                            id,
                            &format!("printf {after} > /root/placement-file"),
                        ))
                    })
                } else {
                    vmm.sleep(id, background_sleep_policy())
                }
            });
            barrier.wait();
            thread::sleep(Duration::from_micros(late * 400));
            let released = loop {
                // Keep asking while it falls asleep, to meet the moment it is done.
                let last = waking || used.is_finished();
                match vmm.retire_placement_through(id, generation, None) {
                    Err(VmmError::PlacementAwake) if !last => thread::yield_now(),
                    released => break released,
                }
            };
            (used.join().unwrap(), released)
        });
        let written = if waking && used.is_ok() {
            &after
        } else {
            &before
        };
        match released {
            Err(VmmError::PlacementAwake) => {
                ran_on[usize::from(waking)] += 1;
                if waking {
                    used.unwrap();
                }
                assert!(vmm.placement_given_up(id, generation).unwrap().is_none());
                vmm.wake(id, false).unwrap();
                assert_eq!(exec(&vmm, id, "cat /dev/shm/sleep-marker"), "present\n");
            }
            Ok(stopped) => {
                given_up[usize::from(waking)] += 1;
                assert!(stopped);
                // It woke too late, or it slept before it was given up.
                assert_eq!(used.is_err(), waking, "{used:?}");
                assert!(vmm.wake(id, true).is_err());
                assert!(vmm.check_placement_guest(id, generation).is_err());
                assert!(matches!(
                    vmm.hosted_lease_status(id).unwrap(),
                    LeaseStatus::Retired { .. }
                ));
                // The next owner starts from the disk that was left.
                generation += 1;
                let lease = PlacementLease {
                    maximum_expires_at_ms: crate::unix_millis().unwrap() + 3_600_000,
                    ..order(&vmm, id, generation)
                };
                start_retained(&vmm, id, &config, lease);
                exec(&vmm, id, "echo present > /dev/shm/sleep-marker");
            }
            Err(error) => panic!("round {round}: {error}"),
        }
        assert_eq!(
            &exec(&vmm, id, "cat /root/placement-file"),
            written,
            "round {round}"
        );
    }
    eprintln!("ran on {ran_on:?}, given up {given_up:?} (falling asleep, waking)");
    assert!(ran_on[1] > 0 && given_up[0] > 0 && given_up[1] > 0);
    vmm.delete(id).unwrap();
}

/// Nobody asks for it any more. So its start must not run later either.
#[test]
#[ignore = "requires an isolated root-owned XFS fixture"]
fn a_start_that_was_settled_never_runs() {
    let fixture = Fixture::from_env();
    let vmm = fixture.open();
    let fresh = Uuid::new_v4();
    let kept = Uuid::new_v4();
    original(&vmm, kept);
    for (id, retained) in [(fresh, false), (kept, true)] {
        let start = order(&vmm, id, 2);
        assert!(matches!(
            vmm.prepare_placement(id, start, retained).unwrap(),
            PlacementPreparation::New
        ));
        vmm.retry_placement(id, 2).unwrap();
        for _ in 0..2 {
            assert!(matches!(
                vmm.settle_placement(id, 2).unwrap(),
                PlacementPreparation::Stopped
            ));
        }
        // Never one that follows it.
        assert!(vmm.settle_placement(id, 1).is_err());
        assert!(matches!(
            vmm.prepare_placement(id, start, retained).unwrap(),
            PlacementPreparation::Stopped
        ));
    }
    drop(vmm);
    let vmm = fixture.open();
    assert!(vmm.confirm_hosted_disk_missing(fresh).unwrap());
    assert!(matches!(
        vmm.hosted_lease_status(kept).unwrap(),
        LeaseStatus::Retired { .. }
    ));
    assert!(matches!(
        vmm.prepare_placement(fresh, order(&vmm, fresh, 2), false)
            .unwrap(),
        PlacementPreparation::Stopped
    ));
}
