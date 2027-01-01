//! Sandboxes that sleep without their memory.
use super::*;
use pp_api::power::{IdleSleepRefusal, OnWakeStatus, SleepState, WakeSource};

fn setup(vmm: &Firecracker, id: Uuid) {
    setup_sleep_guest(vmm, id);
    vmm.set_keep_memory(id, false).unwrap();
}

fn check_asleep(vmm: &Firecracker, id: Uuid, boot: u64) {
    let power = vmm.sandbox_power(id).unwrap();
    assert_eq!((power.power, power.boot), (SleepState::Asleep, boot));
    assert_eq!(power.snapshot_bytes, 0);
    let vm = vmm.machine(id).unwrap();
    assert!(!vm.alive().unwrap() && vm.releases_compute());
    assert!(!vm.root().join("sleep-memory").exists());
    assert!(!vm.root().join("sleep-vmstate").exists());
}

fn check_disk_wake(vmm: &Firecracker, id: Uuid, boot: u64) {
    // Its owner chose this, so a wake needs no further consent.
    assert!(!vmm.wake(id, false).unwrap());
    let power = vmm.sandbox_power(id).unwrap();
    assert_eq!((power.power, power.boot), (SleepState::Awake, boot));
    assert_eq!(power.wake_reason.as_deref(), Some("memory_not_kept"));
    exec(
        vmm,
        id,
        "cmp /etc/machine-id /root/before-sleep && test ! -e /dev/shm/sleep-marker",
    );
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn a_sandbox_can_sleep_without_its_memory() {
    let fixture = Fixture::from_env();
    let vmm = sleep_enabled_fixture(&fixture);
    let id = Uuid::new_v4();
    setup(&vmm, id);
    let command = pp_profile::OnWake {
        argv: vec![
            "/bin/sh".into(),
            "-c".into(),
            r#"echo "$PAPERPLANES_WAKE $PAPERPLANES_BOOT" >>/root/wakes"#.into(),
        ],
        timeout_ms: 10_000,
        wait_ms: 5_000,
    };
    vmm.set_on_wake(id, Some(command)).unwrap();
    // Written just before the sleep and not flushed by the guest itself. There is
    // no image to write, so other saves do not hold it up and a full disk is fine.
    exec(&vmm, id, "echo late >/root/late");
    let saving = vmm.sleep_writer.lock().unwrap();
    vmm.snapshot_disk_mib.store(u64::MAX / 2, Ordering::Release);
    let short = pp_profile::SleepPolicy {
        max_sleep_seconds: NonZeroU32::MIN,
        ..background_sleep_policy()
    };
    sleep_when_ready(&vmm, id, short);
    vmm.snapshot_disk_mib.store(0, Ordering::Release);
    drop(saving);
    check_asleep(&vmm, id, 1);
    vmm.sleep(id, short).unwrap();
    // Only saved memory expires.
    thread::sleep(Duration::from_millis(1_500));
    let vm = vmm.machine(id).unwrap();
    vmm.expire_sleep(&vm).unwrap();
    check_asleep(&vmm, id, 1);
    drop(vm);
    drop(vmm);

    // A restarted node still knows that the memory was given up by choice.
    let vmm = sleep_enabled_fixture(&fixture);
    let _reaper = vmm.start_exit_reaper().unwrap();
    check_asleep(&vmm, id, 1);
    check_disk_wake(&vmm, id, 2);
    assert_eq!(
        exec(&vmm, id, "cat /root/late /root/wakes"),
        "late\ndisk 2\n"
    );
    let run = vmm.sandbox_power(id).unwrap().on_wake.unwrap();
    assert_eq!(
        (run.status, run.source, run.boot),
        (OnWakeStatus::Succeeded, WakeSource::Disk, 2)
    );

    // The automatic sleep does the same, and the next setting applies at once.
    vmm.set_keep_memory(id, false).unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let attempt = crate::IdleSleepAttempt {
            number: crate::create_clock_us(),
            lease_cutoff_ms: None,
        };
        match vmm.idle_sleep(id, background_sleep_policy(), attempt) {
            Ok(()) => break,
            Err(VmmError::IdleSleepRefused(IdleSleepRefusal::CpuBusy) | VmmError::SleepBusy)
                if Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(250));
            }
            Err(error) => panic!("{error:?}"),
        }
    }
    check_asleep(&vmm, id, 2);
    check_disk_wake(&vmm, id, 3);
    vmm.set_keep_memory(id, true).unwrap();
    exec(&vmm, id, "echo present >/dev/shm/kept");
    sleep_when_ready(&vmm, id, background_sleep_policy());
    assert!(vmm.sandbox_power(id).unwrap().snapshot_bytes > 0);
    assert!(vmm.wake(id, false).unwrap());
    exec(&vmm, id, "grep -qx present /dev/shm/kept");
    vmm.delete(id).unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn a_sleep_without_memory_survives_a_node_that_dies() {
    const CASE: &str = "firecracker::warm::metal_tests::disk_sleep::a_sleep_without_memory_survives_a_node_that_dies";
    let fixture = Fixture::from_env();
    if let Ok(id) = env::var("PP_SLEEP_TEST_ID") {
        let id = id.parse().unwrap();
        let vmm = sleep_enabled_fixture(&fixture);
        let _reaper = vmm.start_exit_reaper().unwrap();
        setup(&vmm, id);
        vmm.install_hosted_lease(id, 600, 900).unwrap();
        sleep_when_ready(&vmm, id, background_sleep_policy());
        panic!("fault was not reached");
    }
    for (point, power) in [
        ("paused", SleepState::Failed),
        ("saved", SleepState::Asleep),
    ] {
        let id = Uuid::new_v4();
        let status = Command::new(env::current_exe().unwrap())
            .args(["--ignored", "--exact", CASE, "--nocapture"])
            .env("PP_SLEEP_TEST_FAULT", point)
            .env("PP_SLEEP_TEST_ID", id.to_string())
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(72), "{point}");
        let vmm = sleep_enabled_fixture(&fixture);
        let _reaper = vmm.start_exit_reaper().unwrap();
        // A hosted VM stops with its node, so the disk is all that is left.
        assert_eq!(vmm.sandbox_power(id).unwrap().power, power, "{point}");
        assert!(!wake_when_ready(&vmm, id, true).unwrap(), "{point}");
        exec(&vmm, id, "cmp /etc/machine-id /root/before-sleep");
        vmm.delete(id).unwrap();
    }
}

/// The memory of a sleeping sandbox can only be read by the Firecracker that saved
/// it. After an upgrade nothing is dropped until the owner accepts a start from disk.
#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn a_sleeper_from_an_older_firecracker_starts_from_disk_with_consent() {
    let fixture = Fixture::from_env();
    let vmm = sleep_enabled_fixture(&fixture);
    let id = Uuid::new_v4();
    setup_sleep_guest(&vmm, id);
    exec(&vmm, id, "echo kept >/root/on-disk; sync");
    sleep_when_ready(&vmm, id, background_sleep_policy());
    let path = vmm.machine(id).unwrap().directory.join("sleep.json");
    drop(vmm);
    let mut journal: serde_json::Value = super::super::read_json(&path).unwrap();
    journal["compatibility"]["vmm"]["vmm_version"] = "v1.14.1".into();
    super::super::write_json(&path, &journal).unwrap();

    let vmm = sleep_enabled_fixture(&fixture);
    let _reaper = vmm.start_exit_reaper().unwrap();
    for _ in 0..2 {
        assert!(matches!(
            vmm.wake(id, false),
            Err(VmmError::WakeMemoryLossRequired)
        ));
        let power = vmm.sandbox_power(id).unwrap();
        assert_eq!(power.power, SleepState::Asleep);
        assert!(power.snapshot_bytes > 0);
    }
    assert!(!vmm.wake(id, true).unwrap());
    let power = vmm.sandbox_power(id).unwrap();
    assert_eq!((power.power, power.boot), (SleepState::Awake, 2));
    assert_eq!(
        power.wake_reason.as_deref(),
        Some("memory_checkpoint_unavailable")
    );
    exec(
        &vmm,
        id,
        "grep -qx kept /root/on-disk && test ! -e /dev/shm/sleep-marker",
    );
    // The next sleep keeps memory again.
    sleep_when_ready(&vmm, id, background_sleep_policy());
    assert!(vmm.wake(id, false).unwrap());
    vmm.delete(id).unwrap();
}
