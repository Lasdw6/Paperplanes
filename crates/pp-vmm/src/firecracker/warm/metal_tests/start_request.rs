use super::*;
use crate::firecracker::socket::START_REQUEST_STALLS;
use std::{
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixStream,
};

fn guest_socket(machine: &Machine) -> PathBuf {
    machine.root().join("run/guest.sock")
}

/// Prepares two sandboxes and returns the one that the next start takes first.
fn prepare_two(vmm: &Firecracker, profile: &Profile) -> (PoolProfile, Arc<Machine>, Uuid) {
    let pool = PoolProfile {
        id: profile.id.clone(),
        slot: vmm.warm.prepare_profile(vmm, profile, false).unwrap(),
        target: 2,
    };
    for _ in 0..2 {
        assert!(matches!(
            refill_one(vmm, &pool, false).unwrap(),
            Refill::Added
        ));
    }
    let prepared = pool.slot.cache.lock().unwrap().pool.clone();
    let [other, first] = prepared[..] else {
        panic!("expected two prepared sandboxes, found {prepared:?}");
    };
    (pool, vmm.machine(first).unwrap(), other)
}

fn identity(vmm: &Firecracker, id: Uuid) -> String {
    exec(vmm, id, "cat /etc/machine-id; cat /root/warmup-id")
}

fn start_request(id: Uuid) -> Request {
    let (machine_id, seed) = clone_identity(id).unwrap();
    Request::InitializeClone {
        machine_id,
        seed,
        unix_ns: unix_time_ns().unwrap(),
        nonce: Some(Uuid::new_v4().simple().to_string()),
    }
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn a_stalled_start_request_does_not_waste_a_prepared_sandbox() {
    let fixture = Fixture::from_env();
    let vmm = fixture.open();
    let (profile, config) = profile_and_config(&vmm);
    let (pool, prepared, other) = prepare_two(&vmm, &profile);
    START_REQUEST_STALLS
        .lock()
        .unwrap()
        .push((guest_socket(&prepared), 1));

    let first = start(&vmm, &profile, &config);
    assert_eq!(START_REQUEST_STALLS.lock().unwrap()[0].1, 0);
    assert_eq!(vmm.machine(first).unwrap().record.id, prepared.record.id);
    assert_eq!(pool.slot.cache.lock().unwrap().pool, [other]);

    // A start request that comes after all must not give the sandbox away again.
    let thief = Uuid::new_v4();
    for id in [first, thief] {
        assert!(matches!(
            prepared.guest(start_request(id), Duration::from_secs(2), None),
            Ok(Reply::Invalid)
        ));
    }
    assert!(matches!(
        prepared.guest(
            Request::ConfirmClone {
                machine_id: thief.simple().to_string()
            },
            Duration::from_secs(2),
            None,
        ),
        Ok(Reply::Invalid)
    ));

    let second = start(&vmm, &profile, &config);
    assert_eq!(vmm.machine(second).unwrap().record.id, other);
    for id in [first, second] {
        assert_eq!(identity(&vmm, id), format!("{0}\n{0}\n", id.simple()));
    }
    assert_eq!(vmm.inventory().unwrap().len(), 2);
    vmm.delete(first).unwrap();
    vmm.delete(second).unwrap();
    assert!(vmm.inventory().unwrap().is_empty());
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn a_prepared_sandbox_that_never_gets_its_start_request_is_replaced_in_time() {
    let fixture = Fixture::from_env();
    let vmm = fixture.open();
    let (mut profile, config) = profile_and_config(&vmm);
    let limit = Duration::from_secs(2);
    profile.readiness = vec![pp_profile::ReadinessCheck::GuestAgent {
        timeout_ms: NonZeroU32::new(limit.as_millis() as u32).unwrap(),
    }];
    let config = profile_machine_config(&profile, config.image);
    let (_pool, broken, other) = prepare_two(&vmm, &profile);
    START_REQUEST_STALLS
        .lock()
        .unwrap()
        .push((guest_socket(&broken), usize::MAX));

    let started = Instant::now();
    let id = start(&vmm, &profile, &config);
    let elapsed = started.elapsed();
    // The rest is for removing it and starting the other one.
    assert!(
        elapsed >= limit && elapsed < limit + Duration::from_secs(8),
        "replaced after {elapsed:?}"
    );
    assert!(!broken.directory.exists());
    assert!(!broken.alive().unwrap());
    assert_eq!(vmm.machine(id).unwrap().record.id, other);
    assert_eq!(identity(&vmm, id), format!("{0}\n{0}\n", id.simple()));
    vmm.delete(id).unwrap();
    assert!(vmm.inventory().unwrap().is_empty());
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn a_start_request_that_arrives_late_starts_the_sandbox_once() {
    let fixture = Fixture::from_env();
    let vmm = fixture.open();
    let (profile, _) = profile_and_config(&vmm);
    let (_pool, machine, _) = prepare_two(&vmm, &profile);
    machine
        .api("PATCH", "/vm", json!({"state":"Resumed"}))
        .unwrap();

    let id = Uuid::new_v4();
    let (machine_id, seed) = clone_identity(id).unwrap();
    let mut held = None;
    let (mut starts, mut questions) = (0, 0);
    confirm_initialization(
        id,
        machine_id.clone(),
        seed,
        true,
        Duration::from_secs(10),
        CreateCheck::default(),
        |request, timeout, request_started| {
            if matches!(request, Request::InitializeClone { .. }) {
                starts += 1;
                // Connect, but hold the request back until the host gave up on it.
                let mut stream = UnixStream::connect(guest_socket(&machine))?;
                stream.set_read_timeout(Some(timeout))?;
                writeln!(stream, "CONNECT {}", pp_guest::PORT)?;
                let mut reply = String::new();
                BufReader::new(&stream).read_line(&mut reply)?;
                assert!(reply.starts_with("OK "), "{reply}");
                *request_started = true;
                held = Some((stream, request));
                return Err(io::ErrorKind::TimedOut.into());
            }
            questions += 1;
            if questions == 2
                && let Some((stream, request)) = &mut held
            {
                pp_guest::write_frame(stream, request)?;
            }
            machine.guest(request, timeout, None)
        },
    )
    .unwrap();
    assert_eq!(starts, 1);
    assert!(questions >= 2);
    assert!(matches!(
        machine.guest(start_request(Uuid::new_v4()), Duration::from_secs(2), None),
        Ok(Reply::Invalid)
    ));
    assert!(matches!(
        machine.guest(
            Request::ConfirmClone { machine_id: machine_id.clone() },
            Duration::from_secs(2),
            None,
        ),
        Ok(Reply::CloneInitConfirmed { machine_id: confirmed, .. }) if confirmed == machine_id
    ));
    vmm.shutdown_warm_pool().unwrap();
}
