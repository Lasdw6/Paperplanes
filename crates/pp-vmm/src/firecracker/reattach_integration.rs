use super::{
    MachineRecord, UID_BASE, live_committed_cohort,
    network::{HostNetwork, Network, NetworkPool},
    socket::probe_firecracker_peer,
    surviving_instances,
    upgrade_handoff::Survivor,
    upgrade_orphan_cgroups,
};
use crate::{MachineConfig, Vmm};
use std::{collections::HashSet, fs, os::unix::net::UnixListener, sync::Arc, time::Duration};
use uuid::Uuid;

#[test]
fn missing_expected_survivor_is_a_hard_failure() {
    let instances = tempfile::tempdir().unwrap();
    let cgroups = tempfile::tempdir().unwrap();
    let id = Uuid::new_v4();
    assert!(
        surviving_instances(
            instances.path(),
            cgroups.path(),
            &[Survivor {
                sandbox_id: id,
                instance_id: id
            }]
        )
        .is_err()
    );
}

#[test]
fn unknown_populated_or_unreadable_cgroup_blocks_live_startup() {
    let cgroups = tempfile::tempdir().unwrap();
    let id = Uuid::new_v4();
    let protected = Uuid::new_v4();
    let path = cgroups.path().join(id.to_string());
    let live = cgroups.path().join(protected.to_string());
    fs::create_dir(&path).unwrap();
    fs::create_dir(&live).unwrap();
    let expected = HashSet::from([protected]);
    assert!(upgrade_orphan_cgroups(cgroups.path(), &expected, true).is_err());
    fs::write(path.join("cgroup.events"), "populated 1\nfrozen 0\n").unwrap();
    assert!(upgrade_orphan_cgroups(cgroups.path(), &expected, false).is_err());
    assert_eq!(
        upgrade_orphan_cgroups(cgroups.path(), &expected, true).unwrap(),
        [id]
    );
    fs::write(path.join("cgroup.events"), "populated 0\nfrozen 0\n").unwrap();
    assert!(
        upgrade_orphan_cgroups(cgroups.path(), &expected, false)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn committed_restart_protects_survivors_until_their_cgroups_are_empty() {
    let cgroups = tempfile::tempdir().unwrap();
    let live = Uuid::new_v4();
    let gone = Uuid::new_v4();
    let empty = Uuid::new_v4();
    for (id, populated) in [(live, 1), (empty, 0)] {
        let path = cgroups.path().join(id.to_string());
        fs::create_dir(&path).unwrap();
        fs::write(
            path.join("cgroup.events"),
            format!("populated {populated}\nfrozen 0\n"),
        )
        .unwrap();
    }
    let survivors = [live, gone, empty]
        .into_iter()
        .map(|id| Survivor {
            sandbox_id: Uuid::new_v4(),
            instance_id: id,
        })
        .collect();
    let observed = live_committed_cohort(survivors, cgroups.path()).unwrap();
    assert_eq!(observed.len(), 1);
    assert_eq!(observed[0].instance_id, live);
    fs::remove_file(cgroups.path().join(live.to_string()).join("cgroup.events")).unwrap();
    assert!(live_committed_cohort(observed, cgroups.path()).is_err());
}

#[test]
fn rejects_wrong_firecracker_peer() {
    let jail = tempfile::tempdir().unwrap();
    let socket = jail.path().join("api.sock");
    let _listener = UnixListener::bind(&socket).unwrap();
    let uid = unsafe { libc::geteuid() };
    assert!(probe_firecracker_peer(&socket, uid + 1, Duration::from_millis(200)).is_err());
}

#[test]
#[ignore = "requires root in a dedicated Linux mount and network namespace"]
fn survivor_and_new_vm_do_not_reuse_network_slots() {
    use std::{
        io::{Read, Write},
        os::unix::fs::chown,
        process::Command,
    };

    assert_eq!(std::env::var("PP_NETWORK_POOL_TEST").as_deref(), Ok("1"));
    let host = Arc::new(HostNetwork::lock().unwrap());
    host.install().unwrap();
    let pool = NetworkPool::new(Arc::clone(&host), 2, UID_BASE);
    let id = Uuid::new_v4();
    let logical = Uuid::new_v4();
    let slot = 0;
    let uid = UID_BASE;
    let network = Network::new(id, slot);
    let profile = pp_profile::built_in_profiles().unwrap().remove(0);
    network.create(&host, uid, &profile.egress).unwrap();
    host.verify_survivor_networks(&[&network], false).unwrap();
    let unknown = Network::new(Uuid::new_v4(), 1);
    unknown.create(&host, uid + 1, &profile.egress).unwrap();
    assert!(host.verify_survivor_networks(&[&network], false).is_err());
    host.verify_survivor_networks(&[&network, &unknown], false)
        .unwrap();
    host.verify_survivor_networks(&[&network], true)
        .unwrap()
        .remove(&host)
        .unwrap();
    assert!(!unknown.path().exists());
    host.verify_survivor_networks(&[&network], false).unwrap();

    let instances = tempfile::tempdir().unwrap();
    let cgroups = tempfile::tempdir().unwrap();
    let directory = instances.path().join(id.to_string());
    let root = directory.join("root");
    fs::create_dir_all(&root).unwrap();
    let socket = root.join("api.sock");
    let child_code = r#"
import ctypes, os, socket, sys
libc = ctypes.CDLL(None)
assert libc.prctl(15, b'firecracker', 0, 0, 0) == 0
listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
listener.bind(sys.argv[1])
parent = os.getppid()
os.setuid(int(sys.argv[2]))
assert libc.prctl(1, 15, 0, 0, 0) == 0
assert os.getppid() == parent
listener.listen()
print('ready', flush=True)
while True:
    conn, _ = listener.accept()
    with conn:
        conn.recv(4096)
        conn.sendall(b'HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}')
"#;
    let mut child = Command::new("python3")
        .args(["-c", child_code])
        .arg(&socket)
        .arg(uid.to_string())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut ready = child.stdout.take().unwrap();
    let mut message = [0; 6];
    ready.read_exact(&mut message).unwrap();
    assert_eq!(&message, b"ready\n");
    chown(&socket, Some(uid), None).unwrap();
    let record = MachineRecord {
        id,
        slot,
        uid,
        root,
        network: network.clone(),
        swap_mib: 0,
        numa_node: None,
        config: MachineConfig {
            placement: None,
            image: crate::FakeVmm::default()
                .prepare_image(&profile.guest)
                .unwrap(),
            resources: profile.resources,
            max_per_node: None,
            egress: profile.egress,
            readiness: profile.readiness,
        },
        disk_rate_limit: None,
        reserved_disk_mib: 0,
    };
    fs::File::create(directory.join("vm.json"))
        .unwrap()
        .write_all(&serde_json::to_vec(&record).unwrap())
        .unwrap();
    let cgroup = cgroups.path().join(id.to_string());
    fs::create_dir(&cgroup).unwrap();
    fs::write(cgroup.join("cgroup.procs"), format!("{}\n", child.id())).unwrap();
    let expected = [Survivor {
        sandbox_id: logical,
        instance_id: id,
    }];
    for _ in 0..2 {
        let adopted = surviving_instances(instances.path(), cgroups.path(), &expected).unwrap();
        assert_eq!(adopted[0].0, logical);
        assert_eq!(adopted[0].2.pid, child.id());
    }
    fs::write(cgroup.join("cgroup.procs"), "1\n").unwrap();
    assert!(surviving_instances(instances.path(), cgroups.path(), &expected).is_err());
    assert!(child.try_wait().unwrap().is_none());
    child.kill().unwrap();
    child.wait().unwrap();

    pool.reserve_survivor(slot);
    let (cold, _, prepared) = pool.claim(Uuid::new_v4()).unwrap();
    assert!(!prepared);
    assert_ne!(cold, slot);
    network.remove(&host).unwrap();
}
