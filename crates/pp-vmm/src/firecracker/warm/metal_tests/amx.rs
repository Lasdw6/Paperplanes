//! Firecracker 1.14.1 forgets part of the AMX state of a restored guest. A program
//! that first uses AMX after that silently loses its data. New guests do not see AMX.
use super::*;
use crate::firecracker::amx::host_template;

const PROBE: &str = include_str!("amx.c");
const SHOW: &str = "PP_TEST_SHOW_AMX";

#[derive(Debug, serde::Deserialize)]
struct Probe {
    cpuid: bool,
    states: bool,
    enabled: bool,
    supported: bool,
    denied: i32,
    lost: u32,
}

fn compile(vmm: &Firecracker, id: Uuid) {
    let command = format!(
        "cat >/root/amx.c <<'EOF'\n{PROBE}\nEOF\ngcc -O1 -pthread -o /root/amx /root/amx.c"
    );
    exec_with_timeout(vmm, id, &command, 60_000);
}

fn probe(vmm: &Firecracker, id: Uuid, start: &str) -> Probe {
    // A probe that crashes fails here.
    let probe = serde_json::from_str(&exec_with_timeout(vmm, id, "/root/amx", 20_000)).unwrap();
    eprintln!("AMX after {start}: {probe:?}");
    probe
}

/// Every normal way to ask says no, and the kernel refuses the permission.
fn is_hidden(probe: &Probe) -> bool {
    !(probe.cpuid || probe.states || probe.enabled || probe.supported) && probe.denied != 0
}

fn sleep_and_wake(vmm: &Firecracker, id: Uuid) {
    sleep_when_ready(vmm, id, background_sleep_policy());
    assert!(vmm.wake(id, false).unwrap());
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn first_amx_use_never_loses_data() {
    let fixture = Fixture::from_env();
    let vmm = sleep_enabled_fixture(&fixture);
    let (profile, config) = profile_and_config(&vmm);
    let mut wrong = Vec::new();
    let mut check = |id, start| {
        let probe = probe(&vmm, id, start);
        if probe.lost != 0 || !is_hidden(&probe) {
            wrong.push((start, probe));
        }
    };

    let cold = Uuid::new_v4();
    vmm.create(cold, &config).unwrap();
    vmm.start(cold).unwrap();
    compile(&vmm, cold);
    check(cold, "a cold start");
    sleep_and_wake(&vmm, cold);
    check(cold, "a wake");
    vmm.pause(cold).unwrap();
    let snapshot = vmm.snapshot(cold).unwrap();
    vmm.delete(cold).unwrap();
    let restored = Uuid::new_v4();
    vmm.restore(restored, &snapshot).unwrap();
    vmm.resume(restored).unwrap();
    check(restored, "a snapshot restore");
    vmm.delete(restored).unwrap();

    let slot = vmm.warm.prepare_profile(&vmm, &profile, false).unwrap();
    assert!(slot.cache.lock().unwrap().base.is_some());
    let warm = start(&vmm, &profile, &config);
    compile(&vmm, warm);
    check(warm, "a warm start");
    sleep_and_wake(&vmm, warm);
    check(warm, "a warm start and a wake");
    vmm.delete(warm).unwrap();
    vmm.shutdown_warm_pool().unwrap();
    assert!(wrong.is_empty(), "AMX is visible or lost data: {wrong:?}");
}

/// The usual limit of two leaves no room for a prepared sandbox next to the others.
fn node_with_room(fixture: &Fixture) -> (Arc<Firecracker>, Profile, MachineConfig) {
    let mut vmm = fixture.open_with_density(3);
    Arc::get_mut(&mut vmm).unwrap().set_sleep_options(true, 1);
    let (mut profile, config) = profile_and_config(&vmm);
    profile.admission.max_per_node = 3_u32.try_into().unwrap();
    let config = profile_machine_config(&profile, config.image);
    (vmm, profile, config)
}

/// A node from before AMX was hidden is killed with prepared machines in its pool,
/// a sandbox that runs and a sandbox that sleeps with its memory.
#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn an_update_replaces_prepared_machines_that_show_amx() {
    if host_template().unwrap().is_none() {
        eprintln!("SKIPPED: KVM offers no AMX here");
        return;
    }
    let fixture = Fixture::from_env();
    let ready = fixture.directory.join("amx-pool-ready.json");
    if env::var_os(SHOW).is_some() {
        let (vmm, profile, config) = node_with_room(&fixture);
        let sleeper = Uuid::new_v4();
        vmm.create(sleeper, &config).unwrap();
        vmm.start(sleeper).unwrap();
        compile(&vmm, sleeper);
        exec(&vmm, sleeper, "echo kept >/dev/shm/before-update");
        sleep_when_ready(&vmm, sleeper, background_sleep_policy());
        vmm.prepare_warm_profiles(std::slice::from_ref(&profile))
            .unwrap();
        let slot = vmm.warm.slot(&profile.id).unwrap();
        let customer = start(&vmm, &profile, &config);
        wait_for(|| slot.cache.lock().unwrap().pool.len() == 1);
        let idle = slot.cache.lock().unwrap().pool.clone();
        super::super::write_json(&ready, &(customer, sleeper, idle)).unwrap();
        loop {
            thread::park();
        }
    }
    let test =
        "firecracker::warm::metal_tests::amx::an_update_replaces_prepared_machines_that_show_amx";
    let mut before = CrashChild(
        Command::new(env::current_exe().unwrap())
            .args(["--ignored", "--exact", test, "--nocapture"])
            .env(SHOW, "1")
            .spawn()
            .unwrap(),
    );
    // It hashes the image and prepares a template first.
    let deadline = Instant::now() + Duration::from_secs(300);
    while !ready.exists() {
        assert!(before.0.try_wait().unwrap().is_none());
        assert!(Instant::now() < deadline, "the older node was not ready");
        thread::sleep(Duration::from_millis(100));
    }
    let (customer, sleeper, idle): (Uuid, Uuid, Vec<Uuid>) =
        super::super::read_json(&ready).unwrap();
    before.kill();
    for id in &idle {
        let record = fixture.jails().join(id.to_string()).join(IDLE_CLONE_RECORD);
        let mut json: serde_json::Value = super::super::read_json(&record).unwrap();
        json["compatibility_version"] = 1.into();
        super::super::write_json(&record, &json).unwrap();
    }

    let (vmm, profile, config) = node_with_room(&fixture);
    hash_image_first(&vmm, &config);
    vmm.prepare_warm_profiles(std::slice::from_ref(&profile))
        .unwrap();
    // The customer's sandbox keeps running as it was.
    compile(&vmm, customer);
    assert!(!is_hidden(&probe(
        &vmm,
        customer,
        "the update, in an older sandbox"
    )));
    vmm.delete(customer).unwrap();
    // Saved memory still wakes. A start from disk hides AMX from then on.
    assert!(vmm.wake(sleeper, false).unwrap());
    exec(&vmm, sleeper, "grep -qx kept /dev/shm/before-update");
    let woken = probe(&vmm, sleeper, "the update and a wake, in an older sandbox");
    assert!(!is_hidden(&woken));
    vmm.set_keep_memory(sleeper, false).unwrap();
    sleep_when_ready(&vmm, sleeper, background_sleep_policy());
    assert!(!vmm.wake(sleeper, false).unwrap());
    exec(&vmm, sleeper, "test ! -e /dev/shm/before-update");
    let from_disk = probe(&vmm, sleeper, "a start from disk, in an older sandbox");
    assert!(is_hidden(&from_disk) && from_disk.lost == 0);
    vmm.delete(sleeper).unwrap();
    let slot = vmm.warm.slot(&profile.id).unwrap();
    wait_for(|| {
        !slot.preparing.load(Ordering::Acquire) && !slot.cache.lock().unwrap().pool.is_empty()
    });
    let pool = slot.cache.lock().unwrap().pool.clone();
    assert!(pool.iter().all(|id| !idle.contains(id)));
    assert!(idle.iter().all(|id| vmm.machine(*id).is_err()));
    let new = start(&vmm, &profile, &config);
    assert!(pool.contains(&vmm.machine(new).unwrap().record.id));
    compile(&vmm, new);
    assert!(is_hidden(&probe(&vmm, new, "the update, in a new sandbox")));
    vmm.delete(new).unwrap();
    vmm.shutdown_warm_pool().unwrap();
}
