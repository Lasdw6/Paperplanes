//! Before 1.19.0, Firecracker forgot part of the AMX state of a restored guest. A
//! program that first used AMX after that silently lost its data.
use super::*;

const PROBE: &str = include_str!("amx.c");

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

/// Every normal way to ask gives the same answer.
fn is_offered(probe: &Probe) -> bool {
    probe.cpuid && probe.states && probe.enabled && probe.supported && probe.denied == 0
}

fn host_has_amx() -> bool {
    std::arch::x86_64::__cpuid_count(0x7, 0).edx & (1 << 24) != 0
}

fn sleep_and_wake(vmm: &Firecracker, id: Uuid) {
    sleep_when_ready(vmm, id, background_sleep_policy());
    assert!(vmm.wake(id, false).unwrap());
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn first_amx_use_never_loses_data() {
    if !host_has_amx() {
        eprintln!("SKIPPED: this processor has no AMX");
        return;
    }
    let fixture = Fixture::from_env();
    let vmm = sleep_enabled_fixture(&fixture);
    let (profile, config) = profile_and_config(&vmm);
    let mut wrong = Vec::new();
    let mut check = |id, start| {
        let probe = probe(&vmm, id, start);
        if probe.lost != 0 || !is_offered(&probe) {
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
    assert!(wrong.is_empty(), "AMX is missing or lost data: {wrong:?}");
}
