//! Many sandboxes that sleep and wake at the same time. The fixture needs about
//! 40 GiB of free space, most of which stays unused.
use super::*;
use pp_api::power::{IdleSleepRefusal, SleepState};

const CHECK: &str = "grep -qx present /dev/shm/marker && grep -qx kept /root/marker";

fn open(fixture: &Fixture) -> Arc<Firecracker> {
    let mut vmm = fixture.open_with_density(8);
    Arc::get_mut(&mut vmm).unwrap().set_sleep_options(true, 1);
    vmm
}

fn guest(vmm: &Firecracker, id: Uuid) {
    let (_, mut config) = profile_and_config(vmm);
    config.max_per_node = NonZeroU32::new(8);
    vmm.create(id, &config).unwrap();
    vmm.start(id).unwrap();
    exec(
        vmm,
        id,
        "echo present >/dev/shm/marker; echo kept >/root/marker; sync /root/marker",
    );
}

// As the API does for a data request.
fn wake(vmm: &Firecracker, id: Uuid) {
    let deadline = Instant::now() + Duration::from_secs(90);
    while let Err(error) = vmm.wake(id, false) {
        assert!(matches!(error, VmmError::SleepBusy), "{id}: {error:?}");
        assert!(Instant::now() < deadline, "{id} never got its turn");
        thread::sleep(Duration::from_millis(50));
    }
}

fn attempt() -> crate::IdleSleepAttempt {
    crate::IdleSleepAttempt {
        number: crate::create_clock_us(),
        lease_cutoff_ms: None,
    }
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn many_sandboxes_sleep_and_wake_in_turn() {
    let fixture = Fixture::from_env();
    let vmm = open(&fixture);
    let ids: Vec<_> = (0..5).map(|_| Uuid::new_v4()).collect();
    for id in &ids {
        guest(&vmm, *id);
    }
    let awake = Uuid::new_v4();
    thread::scope(|scope| {
        for id in &ids {
            scope.spawn(|| sleep_when_ready(&vmm, *id, sleep_policy()));
        }
        // Creates and commands keep working meanwhile.
        guest(&vmm, awake);
        exec(&vmm, awake, CHECK);
    });
    for id in &ids {
        assert_eq!(vmm.power(*id).unwrap().power, SleepState::Asleep);
    }

    // Hold both slots until all five have asked, then give one back.
    vmm.wake_queue.lock().unwrap().active = 2;
    let order = Mutex::new(Vec::new());
    thread::scope(|scope| {
        for (position, id) in ids.iter().enumerate() {
            let (vmm, order) = (&vmm, &order);
            scope.spawn(move || {
                wake(vmm, *id);
                order.lock().unwrap().push(*id);
            });
            wait_for(|| vmm.wake_queue.lock().unwrap().waiting.len() == position + 1);
        }
        assert!(matches!(
            vmm.idle_sleep(awake, sleep_policy(), attempt()),
            Err(VmmError::SleepBusy)
        ));
        exec(&vmm, awake, CHECK);
        vmm.wake_queue.lock().unwrap().active = 1;
    });
    assert_eq!(*order.lock().unwrap(), ids);
    vmm.wake_queue.lock().unwrap().active -= 1;
    assert!(vmm.wake_queue.lock().unwrap().waiting.is_empty());
    for id in ids.iter().chain([&awake]) {
        assert_eq!(vmm.power(*id).unwrap().power, SleepState::Awake);
        exec(&vmm, *id, CHECK);
        vmm.delete(*id).unwrap();
    }
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn automatic_sleep_leaves_room_for_another_sandbox() {
    let fixture = Fixture::from_env();
    let vmm = open(&fixture);
    let id = Uuid::new_v4();
    guest(&vmm, id);
    // Enough for this guest's memory, but not for another sandbox after it.
    let free = {
        let machines = vmm.machines().unwrap();
        (0..64 * 1024)
            .rev()
            .step_by(16)
            .find(|mib| vmm.check_disk(&machines, *mib).is_ok())
            .unwrap()
    };
    let used = free - 600;
    vmm.snapshot_disk_mib.fetch_add(used, Ordering::AcqRel);
    let deadline = Instant::now() + Duration::from_secs(60);
    let refusal = loop {
        match vmm.idle_sleep(id, sleep_policy(), attempt()) {
            Err(VmmError::IdleSleepRefused(IdleSleepRefusal::CpuBusy))
                if Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(250));
            }
            result => break result,
        }
    };
    assert!(
        matches!(
            refusal,
            Err(VmmError::IdleSleepRefused(IdleSleepRefusal::DiskSpace))
        ),
        "{refusal:?}"
    );
    assert_eq!(vmm.power(id).unwrap().power, SleepState::Awake);
    exec(&vmm, id, CHECK);
    // Its owner may still ask for it.
    sleep_when_ready(&vmm, id, sleep_policy());
    vmm.snapshot_disk_mib.fetch_sub(used, Ordering::AcqRel);
    wake(&vmm, id);
    exec(&vmm, id, CHECK);
    vmm.delete(id).unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn many_sandboxes_survive_a_node_that_dies_while_they_sleep_and_wake() {
    const CASE: &str = "firecracker::warm::metal_tests::crowd::many_sandboxes_survive_a_node_that_dies_while_they_sleep_and_wake";
    let fixture = Fixture::from_env();
    let ready = fixture.directory.join("crowd-ready");
    if let Ok(ids) = env::var("PP_SLEEP_TEST_ID") {
        let vmm = open(&fixture);
        let _reaper = vmm.start_exit_reaper().unwrap();
        let ids: Vec<Uuid> = ids.split(',').map(|id| id.parse().unwrap()).collect();
        for id in &ids {
            guest(&vmm, *id);
        }
        thread::scope(|scope| {
            for id in &ids {
                scope.spawn(|| {
                    loop {
                        sleep_when_ready(&vmm, *id, sleep_policy());
                        wake(&vmm, *id);
                        exec(&vmm, *id, CHECK);
                    }
                });
            }
            fs::write(&ready, "").unwrap();
        });
        unreachable!();
    }
    let mut seen = Vec::new();
    for delay in [700, 1_900, 3_300, 4_700] {
        let ids: Vec<_> = (0..4).map(|_| Uuid::new_v4()).collect();
        let _ = fs::remove_file(&ready);
        let list: Vec<_> = ids.iter().map(Uuid::to_string).collect();
        let mut child = CrashChild(
            Command::new(env::current_exe().unwrap())
                .args(["--ignored", "--exact", CASE, "--nocapture"])
                .env("PP_SLEEP_TEST_ID", list.join(","))
                .spawn()
                .unwrap(),
        );
        wait_for(|| ready.exists());
        thread::sleep(Duration::from_millis(delay));
        assert!(child.0.try_wait().unwrap().is_none(), "the child failed");
        child.kill();

        let vmm = open(&fixture);
        let _reaper = vmm.start_exit_reaper().unwrap();
        thread::scope(|scope| {
            let checks: Vec<_> = ids
                .iter()
                .map(|id| {
                    let vmm = &vmm;
                    scope.spawn(move || {
                        // A save can still be running in Firecracker.
                        wait_for(|| {
                            !matches!(
                                vmm.power(*id).unwrap().power,
                                SleepState::Sleeping | SleepState::Waking
                            )
                        });
                        let found = vmm.power(*id).unwrap().power;
                        match found {
                            // The image was in use when the node died.
                            SleepState::Failed => {
                                assert!(!vmm.wake(*id, true).unwrap());
                                exec(vmm, *id, "grep -qx kept /root/marker");
                            }
                            _ => {
                                wake(vmm, *id);
                                exec(vmm, *id, CHECK);
                            }
                        }
                        found
                    })
                })
                .collect();
            seen.extend(checks.into_iter().map(|check| check.join().unwrap()));
        });
        for id in ids {
            vmm.delete(id).unwrap();
        }
        assert_eq!(vmm.snapshot_disk_mib.load(Ordering::Acquire), 0);
    }
    eprintln!("found after the kills: {seen:?}");
}
