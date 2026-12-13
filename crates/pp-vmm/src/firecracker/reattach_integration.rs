use super::{
    MachineRecord, UID_BASE,
    network::{HostNetwork, Network, NetworkPool},
    reattach_upgrade_cohort,
    socket::probe_firecracker_peer,
    surviving_instances,
    upgrade_handoff::Survivor,
    upgrade_orphan_cgroups,
};
use crate::{MachineConfig, Vmm};
use std::{collections::HashSet, fs, os::unix::net::UnixListener, sync::Arc, time::Duration};
use uuid::Uuid;

#[test]
fn populated_survivor_requires_a_valid_jail() {
    let instances = tempfile::tempdir().unwrap();
    let cgroups = tempfile::tempdir().unwrap();
    let id = Uuid::new_v4();
    let path = cgroups.path().join(id.to_string());
    fs::create_dir(&path).unwrap();
    fs::write(path.join("cgroup.events"), "populated 1\nfrozen 0\n").unwrap();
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
fn missing_and_empty_cgroups_are_departed_but_unreadable_cgroups_fail_closed() {
    let instances = tempfile::tempdir().unwrap();
    let cgroups = tempfile::tempdir().unwrap();
    let gone = Uuid::new_v4();
    let empty = Uuid::new_v4();
    let path = cgroups.path().join(empty.to_string());
    fs::create_dir(&path).unwrap();
    fs::write(path.join("cgroup.events"), "populated 0\nfrozen 0\n").unwrap();
    let survivors = [gone, empty].map(|id| Survivor {
        sandbox_id: Uuid::new_v4(),
        instance_id: id,
    });
    let (attached, departed) =
        surviving_instances(instances.path(), cgroups.path(), &survivors).unwrap();
    assert!(attached.is_empty());
    assert_eq!(departed, [gone, empty]);
    fs::remove_file(path.join("cgroup.events")).unwrap();
    assert!(surviving_instances(instances.path(), cgroups.path(), &survivors).is_err());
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
    host.verify_survivor_networks(&[&network], &[], false)
        .unwrap();
    let unknown = Network::new(Uuid::new_v4(), 1);
    unknown.create(&host, uid + 1, &profile.egress).unwrap();
    assert!(
        host.verify_survivor_networks(&[&network], &[], false)
            .is_err()
    );
    host.verify_survivor_networks(&[&network, &unknown], &[], false)
        .unwrap();
    host.verify_survivor_networks(&[&network], &[], true)
        .unwrap()
        .remove(&host)
        .unwrap();
    assert!(!unknown.path().exists());
    host.verify_survivor_networks(&[&network], &[], false)
        .unwrap();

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
    let spawn_peer = |socket: &std::path::Path, uid: u32, network: &Network| {
        let mut child = Command::new("nsenter")
            .arg(format!("--net={}", network.path().display()))
            .arg("python3")
            .args(["-c", child_code])
            .arg(socket)
            .arg(uid.to_string())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut ready = child.stdout.take().unwrap();
        let mut message = [0; 6];
        ready.read_exact(&mut message).unwrap();
        assert_eq!(&message, b"ready\n");
        chown(socket, Some(uid), None).unwrap();
        child
    };
    let mut child = spawn_peer(&socket, uid, &network);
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
    fs::write(cgroup.join("cgroup.events"), "populated 1\nfrozen 0\n").unwrap();
    let expected = [Survivor {
        sandbox_id: logical,
        instance_id: id,
    }];
    for _ in 0..2 {
        let (adopted, departed) =
            surviving_instances(instances.path(), cgroups.path(), &expected).unwrap();
        assert!(departed.is_empty());
        assert_eq!(adopted[0].0, logical);
        assert_eq!(adopted[0].2.pid, child.id());
    }
    fs::write(cgroup.join("cgroup.procs"), "1\n").unwrap();
    assert!(surviving_instances(instances.path(), cgroups.path(), &expected).is_err());
    fs::write(cgroup.join("cgroup.procs"), format!("{}\n", child.id())).unwrap();

    for reclaim in [false, true] {
        let departed_id = Uuid::new_v4();
        let jail = instances.path().join(departed_id.to_string());
        let root = jail.join("root");
        fs::create_dir_all(&root).unwrap();
        let departed_network = Network::new(departed_id, 1);
        departed_network
            .create(&host, uid + 1, &record.config.egress)
            .unwrap();
        let mut departed_record: MachineRecord =
            serde_json::from_slice(&serde_json::to_vec(&record).unwrap()).unwrap();
        departed_record.id = departed_id;
        departed_record.uid = uid + 1;
        departed_record.slot = 1;
        departed_record.root = root;
        departed_record.network = departed_network.clone();
        fs::write(
            jail.join("vm.json"),
            serde_json::to_vec(&departed_record).unwrap(),
        )
        .unwrap();
        let mut departing = spawn_peer(
            &departed_record.root.join("api.sock"),
            uid + 1,
            &departed_network,
        );
        let departed_cgroup = cgroups.path().join(departed_id.to_string());
        fs::create_dir(&departed_cgroup).unwrap();
        fs::write(
            departed_cgroup.join("cgroup.procs"),
            format!("{}\n", departing.id()),
        )
        .unwrap();
        fs::write(
            departed_cgroup.join("cgroup.events"),
            "populated 1\nfrozen 0\n",
        )
        .unwrap();
        let expected = [
            Survivor {
                sandbox_id: logical,
                instance_id: id,
            },
            Survivor {
                sandbox_id: Uuid::new_v4(),
                instance_id: departed_id,
            },
        ];
        assert_eq!(
            surviving_instances(instances.path(), cgroups.path(), &expected)
                .unwrap()
                .0
                .len(),
            2
        );
        departing.kill().unwrap();
        departing.wait().unwrap();
        fs::remove_dir_all(&departed_cgroup).unwrap();
        let attached =
            reattach_upgrade_cohort(&host, instances.path(), cgroups.path(), &expected, reclaim)
                .unwrap();
        assert_eq!(attached.len(), 1);
        assert_eq!(attached[0].2.pid, child.id());
        assert!(!jail.exists());
        assert!(!departed_network.path().exists());
        assert!(network.path().exists());
    }
    assert!(child.try_wait().unwrap().is_none());
    child.kill().unwrap();
    child.wait().unwrap();

    pool.reserve_survivor(slot);
    let (cold, _, prepared) = pool.claim(Uuid::new_v4()).unwrap();
    assert!(!prepared);
    assert_ne!(cold, slot);
    network.remove(&host).unwrap();
}

#[test]
#[ignore = "called by the isolated systemd restart fixture"]
fn systemd_restart_keeps_the_survivor_network() {
    use std::{os::unix::fs::MetadataExt, path::PathBuf, process::Command, thread};

    let fixture = PathBuf::from(std::env::var_os("PP_NETNS_RESTART_FIXTURE").unwrap());
    let id: Uuid = fs::read_to_string(fixture.join("instance"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let instance = fixture.join("jails").join(id.to_string());
    let root = instance.join("root");
    let network = Network::new(id, 0);
    let host = HostNetwork::lock().unwrap();
    if fs::read_to_string(fixture.join("phase")).unwrap().trim() == "prepare" {
        host.install().unwrap();
        let profile = pp_profile::built_in_profiles().unwrap().remove(0);
        network.create(&host, UID_BASE, &profile.egress).unwrap();
        fs::create_dir_all(&root).unwrap();
        let record = MachineRecord {
            id,
            uid: UID_BASE,
            slot: 0,
            root,
            network,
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
        fs::write(
            instance.join("vm.json"),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
        fs::write(
            fixture.join("mount-ns"),
            fs::read_link("/proc/self/ns/mnt")
                .unwrap()
                .as_os_str()
                .as_encoded_bytes(),
        )
        .unwrap();
        fs::write(fixture.join("uid"), UID_BASE.to_string()).unwrap();
        fs::write(fixture.join("ready"), "ready\n").unwrap();
        loop {
            thread::park();
        }
    }
    assert_ne!(
        fs::read_link("/proc/self/ns/mnt")
            .unwrap()
            .as_os_str()
            .as_encoded_bytes(),
        fs::read(fixture.join("mount-ns")).unwrap(),
    );
    let backing_file = fs::metadata(network.path()).unwrap();
    let result = Command::new("ip")
        .args([
            "-n",
            &network.identity().namespace,
            "link",
            "show",
            "dev",
            network.tap(),
        ])
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("Invalid argument"));

    let cgroups = fixture.join("cgroups");
    let adopted = reattach_upgrade_cohort(
        &host,
        &fixture.join("jails"),
        &cgroups,
        &[Survivor {
            sandbox_id: id,
            instance_id: id,
        }],
        false,
    )
    .unwrap();
    assert_eq!(adopted.len(), 1);
    let adopted_ns = fs::metadata(network.path()).unwrap();
    let live_ns = adopted[0]
        .2
        .network_namespace()
        .unwrap()
        .metadata()
        .unwrap();
    assert_ne!(
        (backing_file.dev(), backing_file.ino()),
        (live_ns.dev(), live_ns.ino())
    );
    assert_eq!(
        (adopted_ns.dev(), adopted_ns.ino()),
        (live_ns.dev(), live_ns.ino())
    );
    fs::write(fixture.join("passed"), "passed\n").unwrap();
}
