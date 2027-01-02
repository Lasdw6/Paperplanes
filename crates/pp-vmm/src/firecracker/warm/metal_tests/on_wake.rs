//! The `on_wake` command against a real guest.
use super::*;
use pp_api::power::{OnWakeRun, OnWakeStatus, WakeSource};

const RECORD: &str = r#"echo "$PAPERPLANES_WAKE $PAPERPLANES_BOOT" >>/root/wakes"#;

fn shell(script: &str, timeout_ms: u32, wait_ms: u32) -> Option<pp_profile::OnWake> {
    Some(pp_profile::OnWake {
        argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
        timeout_ms,
        wait_ms,
    })
}

fn run(vmm: &Firecracker, id: Uuid) -> OnWakeRun {
    vmm.sandbox_power(id).unwrap().on_wake.unwrap()
}

fn finished(vmm: &Firecracker, id: Uuid) -> OnWakeRun {
    wait_for(|| {
        !matches!(
            run(vmm, id).status,
            OnWakeStatus::Pending | OnWakeStatus::Running
        )
    });
    run(vmm, id)
}

fn wakes(vmm: &Firecracker, id: Uuid) -> String {
    exec(vmm, id, "cat /root/wakes 2>/dev/null || true")
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn on_wake_runs_after_memory_and_disk_wakes() {
    let fixture = Fixture::from_env();
    let vmm = sleep_enabled_fixture(&fixture);
    let id = Uuid::new_v4();
    setup_sleep_guest(&vmm, id);
    vmm.set_on_wake(id, shell(RECORD, 10_000, 5_000)).unwrap();
    sleep_when_ready(&vmm, id, background_sleep_policy());
    assert!(vmm.sandbox_power(id).unwrap().on_wake.is_none());
    assert!(vmm.wake(id, false).unwrap());
    // The first request sees what the command did.
    assert_eq!(wakes(&vmm, id), "memory 1\n");
    let first = finished(&vmm, id);
    assert_eq!(
        (first.status, first.source, first.boot, first.exit_code),
        (OnWakeStatus::Succeeded, WakeSource::Memory, 1, Some(0))
    );
    // Waking an awake sandbox is not another wake.
    assert!(vmm.wake(id, false).unwrap());
    assert_eq!(wakes(&vmm, id), "memory 1\n");

    let short = pp_profile::SleepPolicy {
        max_sleep_seconds: NonZeroU32::MIN,
        ..background_sleep_policy()
    };
    sleep_when_ready(&vmm, id, short);
    thread::sleep(Duration::from_millis(1_500));
    assert!(!vmm.wake(id, true).unwrap());
    assert_eq!(wakes(&vmm, id), "memory 1\ndisk 2\n");
    let second = finished(&vmm, id);
    assert_eq!((second.source, second.boot), (WakeSource::Disk, 2));

    // A sandbox without a command keeps no result from an earlier one.
    vmm.set_on_wake(id, None).unwrap();
    sleep_when_ready(&vmm, id, background_sleep_policy());
    assert!(vmm.wake(id, false).unwrap());
    assert!(vmm.sandbox_power(id).unwrap().on_wake.is_none());
    assert_eq!(wakes(&vmm, id), "memory 1\ndisk 2\n");
    vmm.delete(id).unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn on_wake_limits_the_wait_and_reports_failures() {
    let fixture = Fixture::from_env();
    let vmm = sleep_enabled_fixture(&fixture);
    let id = Uuid::new_v4();
    setup_sleep_guest(&vmm, id);

    vmm.set_on_wake(id, shell("sleep 6; echo done", 20_000, 500))
        .unwrap();
    sleep_when_ready(&vmm, id, background_sleep_policy());
    assert!(vmm.wake(id, false).unwrap());
    let woke = Instant::now();
    assert_eq!(exec(&vmm, id, "echo served"), "served\n");
    let waited = woke.elapsed();
    assert!(waited < Duration::from_secs(5), "{waited:?}");
    assert_eq!(run(&vmm, id).status, OnWakeStatus::Running);
    // The command is a running command, so the sandbox stays awake.
    assert!(vmm.sandbox_activity(id).unwrap().guest_operations > 0);
    assert!(matches!(
        vmm.park(
            id,
            background_sleep_policy(),
            None,
            crate::create_clock_us(),
            None
        ),
        Err(VmmError::IdleSleepRefused(
            pp_api::power::IdleSleepRefusal::Busy
        ))
    ));
    assert_eq!(finished(&vmm, id).stdout, "done\n");

    vmm.set_on_wake(id, shell("echo broken >&2; exit 3", 5_000, 5_000))
        .unwrap();
    sleep_when_ready(&vmm, id, background_sleep_policy());
    assert!(vmm.wake(id, false).unwrap());
    let failed = finished(&vmm, id);
    assert_eq!(
        (failed.status, failed.exit_code, failed.stderr.as_str()),
        (OnWakeStatus::Failed, Some(3), "broken\n")
    );

    vmm.set_on_wake(id, shell("sleep 60", 1_000, 0)).unwrap();
    sleep_when_ready(&vmm, id, background_sleep_policy());
    assert!(vmm.wake(id, false).unwrap());
    assert_eq!(finished(&vmm, id).status, OnWakeStatus::TimedOut);

    let missing = pp_profile::OnWake {
        argv: vec!["/no/such/program".into()],
        timeout_ms: 1_000,
        wait_ms: 5_000,
    };
    vmm.set_on_wake(id, Some(missing)).unwrap();
    sleep_when_ready(&vmm, id, background_sleep_policy());
    assert!(vmm.wake(id, false).unwrap());
    assert_eq!(finished(&vmm, id).status, OnWakeStatus::Failed);
    exec(&vmm, id, "grep -qx present /dev/shm/sleep-marker");
    vmm.delete(id).unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn on_wake_runs_at_most_once_when_the_node_dies() {
    const CASE: &str =
        "firecracker::warm::metal_tests::on_wake::on_wake_runs_at_most_once_when_the_node_dies";
    let fixture = Fixture::from_env();
    if let Ok(id) = env::var("PP_SLEEP_TEST_ID") {
        let id = id.parse().unwrap();
        let vmm = sleep_enabled_fixture(&fixture);
        let _reaper = vmm.start_exit_reaper().unwrap();
        setup_sleep_guest(&vmm, id);
        vmm.set_on_wake(id, shell(RECORD, 10_000, 5_000)).unwrap();
        sleep_when_ready(&vmm, id, background_sleep_policy());
        vmm.wake(id, false).unwrap();
        thread::sleep(Duration::from_secs(20));
        panic!("fault was not reached");
    }
    for (point, status, ran) in [
        // The memory was loaded, and the wake had not been committed.
        ("consumed_names_present", OnWakeStatus::Succeeded, 1),
        ("uplink_pending", OnWakeStatus::Succeeded, 1),
        ("uplink_up", OnWakeStatus::Succeeded, 1),
        ("wake_persisted", OnWakeStatus::Succeeded, 1),
        ("on_wake_started", OnWakeStatus::Interrupted, 0),
        ("on_wake_returned", OnWakeStatus::Interrupted, 1),
    ] {
        let id = Uuid::new_v4();
        let exit = Command::new(env::current_exe().unwrap())
            .args(["--ignored", "--exact", CASE, "--nocapture"])
            .env("PP_SLEEP_TEST_FAULT", point)
            .env("PP_SLEEP_TEST_ID", id.to_string())
            .status()
            .unwrap();
        assert_eq!(exit.code(), Some(72), "{point}");
        // The second restart must not run it again either.
        for restart in 0..2 {
            let vmm = sleep_enabled_fixture(&fixture);
            let _reaper = vmm.start_exit_reaper().unwrap();
            if vmm.sandbox_power(id).unwrap().power != pp_api::power::SleepState::Awake {
                assert!(vmm.wake(id, false).unwrap(), "{point}");
            }
            assert_eq!(finished(&vmm, id).status, status, "{point} {restart}");
            assert_eq!(wakes(&vmm, id), "memory 1\n".repeat(ran), "{point}");
        }
        let vmm = sleep_enabled_fixture(&fixture);
        let _reaper = vmm.start_exit_reaper().unwrap();
        // The next wake runs it as usual.
        vmm.set_on_wake(id, shell(RECORD, 10_000, 5_000)).unwrap();
        sleep_when_ready(&vmm, id, background_sleep_policy());
        assert!(vmm.wake(id, false).unwrap());
        assert_eq!(wakes(&vmm, id), "memory 1\n".repeat(ran + 1), "{point}");
        vmm.delete(id).unwrap();
    }
}
