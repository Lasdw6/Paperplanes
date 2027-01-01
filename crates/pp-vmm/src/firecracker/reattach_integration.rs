use super::{
    MachineOwner, MachineRecord, UID_BASE, fence_inventory_error,
    network::{HostNetwork, Network, NetworkPool},
    recover_networks,
    socket::probe_firecracker_peer,
    upgrade_handoff::Survivor,
};
use crate::{MachineConfig, Vmm};
use std::{collections::HashSet, fs, os::unix::net::UnixListener, sync::Arc, time::Duration};
use uuid::Uuid;

fn startup_inventory(
    instances: &std::path::Path,
    cgroups: &std::path::Path,
    cohort: Option<&[Survivor]>,
    rebooted: bool,
) -> std::io::Result<(super::AttachedInstances, Vec<Uuid>)> {
    super::startup_inventory(instances, cgroups, cohort, rebooted, &HashSet::new())
}

#[test]
fn populated_survivor_requires_a_valid_jail() {
    let instances = tempfile::tempdir().unwrap();
    let cgroups = tempfile::tempdir().unwrap();
    let id = Uuid::new_v4();
    let path = cgroups.path().join(id.to_string());
    fs::create_dir(&path).unwrap();
    fs::write(path.join("cgroup.events"), "populated 1\nfrozen 0\n").unwrap();
    let inventory = startup_inventory(
        instances.path(),
        cgroups.path(),
        Some(&[Survivor {
            sandbox_id: id,
            instance_id: id,
        }]),
        false,
    );
    let fenced = std::cell::Cell::new(false);
    let error = fence_inventory_error(inventory, || {
        fenced.set(true);
        Ok(())
    })
    .err()
    .unwrap();
    assert!(fenced.get());
    assert!(
        error
            .to_string()
            .contains("could not read the live VM record")
    );
}

#[test]
fn unknown_populated_cgroup_blocks_ordinary_startup_and_reboot_cleanup() {
    let instances = tempfile::tempdir().unwrap();
    let cgroups = tempfile::tempdir().unwrap();
    let id = Uuid::new_v4();
    let path = cgroups.path().join(id.to_string());
    fs::create_dir(&path).unwrap();
    for rebooted in [false, true] {
        assert!(startup_inventory(instances.path(), cgroups.path(), None, rebooted).is_err());
        fs::write(path.join("cgroup.events"), "populated 1\nfrozen 0\n").unwrap();
        assert!(startup_inventory(instances.path(), cgroups.path(), None, rebooted).is_err());
    }
    fs::write(path.join("cgroup.events"), "populated 0\nfrozen 0\n").unwrap();
    let (attached, departed) =
        startup_inventory(instances.path(), cgroups.path(), None, false).unwrap();
    assert!(attached.is_empty());
    assert_eq!(departed, [id]);
    let unrecognized = cgroups.path().join("noncanonical");
    fs::create_dir(&unrecognized).unwrap();
    fs::write(
        unrecognized.join("cgroup.events"),
        "populated 1\nfrozen 0\n",
    )
    .unwrap();
    assert!(startup_inventory(instances.path(), cgroups.path(), None, false).is_err());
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
        startup_inventory(instances.path(), cgroups.path(), Some(&survivors), false).unwrap();
    assert!(attached.is_empty());
    assert_eq!(
        departed.into_iter().collect::<HashSet<_>>(),
        HashSet::from([gone, empty])
    );
    fs::remove_file(path.join("cgroup.events")).unwrap();
    assert!(startup_inventory(instances.path(), cgroups.path(), Some(&survivors), false).is_err());
}

#[test]
fn only_a_sandbox_that_was_awake_departs_with_its_process() {
    let instances = tempfile::tempdir().unwrap();
    let cgroups = tempfile::tempdir().unwrap();
    let mut journal: serde_json::Value =
        serde_json::from_str(include_str!("sleep/format-1.json")).unwrap();
    // Without a lease, only its process could end an interrupted save.
    journal["lease"] = serde_json::Value::Null;
    let mut awake = None;
    for phase in [
        "capturing",
        "aborting_capture",
        "asleep",
        "loading",
        "waking",
        "failed",
        "awake",
    ] {
        let id = Uuid::new_v4();
        let jail = instances.path().join(id.to_string());
        fs::create_dir(&jail).unwrap();
        journal["phase"] = phase.into();
        super::write_json(&jail.join("sleep.json"), &journal).unwrap();
        awake = Some(id);
    }
    let (attached, departed) =
        startup_inventory(instances.path(), cgroups.path(), None, false).unwrap();
    assert!(attached.is_empty());
    assert_eq!(departed, [awake.unwrap()]);
}

#[test]
fn rejects_wrong_firecracker_peer() {
    let jail = tempfile::tempdir().unwrap();
    let socket = jail.path().join("api.sock");
    let _listener = UnixListener::bind(&socket).unwrap();
    let uid = unsafe { libc::geteuid() };
    assert!(probe_firecracker_peer(&socket, uid + 1, Duration::from_millis(200), true).is_err());
}

#[test]
fn a_timed_out_peer_still_reports_a_fencing_failure() {
    let jail = tempfile::tempdir().unwrap();
    let socket = jail.path().join("api.sock");
    let _listener = UnixListener::bind(&socket).unwrap();
    let uid = unsafe { libc::geteuid() };
    let probe = probe_firecracker_peer(&socket, uid, Duration::from_millis(50), false);
    assert!(
        [std::io::ErrorKind::TimedOut, std::io::ErrorKind::WouldBlock]
            .contains(&probe.as_ref().err().unwrap().kind())
    );
    let error = fence_inventory_error(probe, || Err(std::io::Error::other("test link failure")))
        .err()
        .unwrap();
    assert!(
        error
            .to_string()
            .contains("managed network fencing failed: test link failure")
    );
}

#[test]
#[ignore = "requires a writable cgroup v2 hierarchy on a dedicated Linux fixture"]
fn startup_fences_hosted_compute_after_the_watchdog_dies() {
    use std::{os::unix::process::ExitStatusExt, process::Command};

    let instances = tempfile::tempdir().unwrap();
    let retained = tempfile::tempdir().unwrap();
    let cgroups = tempfile::Builder::new()
        .prefix("pp-lease-recovery-")
        .tempdir_in("/sys/fs/cgroup")
        .unwrap();
    let id = Uuid::new_v4();
    let sandbox = Uuid::new_v4();
    let jail = instances.path().join(id.to_string());
    let root = jail.join("root");
    fs::create_dir_all(&root).unwrap();
    let profile = pp_profile::built_in_profiles().unwrap().remove(0);
    super::write_json(
        &jail.join("vm.json"),
        &MachineRecord {
            id,
            slot: 0,
            uid: UID_BASE,
            root,
            network: Network::new(id, 0),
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
            owner: Some(MachineOwner::Sandbox(sandbox)),
            clone_initialized: None,
            warm_profile: None,
        },
    )
    .unwrap();
    super::write_json(
        &jail.join("retain.json"),
        &serde_json::json!({
            "sandbox_id": sandbox, "disk_mib": 32,
            "lease": {"revision": 2, "expires_at_ms": u64::MAX}
        }),
    )
    .unwrap();
    let group = cgroups.path().join(id.to_string());
    fs::create_dir(&group).unwrap();
    // The guest is alive but there is no lease watchdog to terminate it.
    let mut process = Command::new("sleep").arg("infinity").spawn().unwrap();
    fs::write(group.join("cgroup.procs"), process.id().to_string()).unwrap();
    let recovered = startup_inventory(instances.path(), cgroups.path(), None, false);
    let fenced = !group.exists();
    if !fenced && process.try_wait().unwrap().is_none() {
        process.kill().unwrap();
    }
    let status = process.wait().unwrap();
    if group.exists() {
        fs::remove_dir(&group).unwrap();
    }
    fs::remove_dir(cgroups.path()).unwrap();
    let (adopted, departed) = recovered.unwrap();
    assert!(adopted.is_empty());
    assert_eq!(departed, [id]);
    assert!(fenced, "startup returned before abandoned compute stopped");
    assert_eq!(status.signal(), Some(libc::SIGKILL));
    assert_eq!(
        super::retained::recover_retained(
            instances.path(),
            retained.path(),
            Uuid::new_v4(),
            &departed,
            &mut Vec::new(),
        )
        .unwrap(),
        32
    );
    assert!(
        retained
            .path()
            .join(sandbox.to_string())
            .join("vm.json")
            .exists()
    );
}

#[test]
#[ignore = "requires root in a dedicated Linux mount and network namespace"]
fn startup_recovers_empty_and_partial_host_firewalls() {
    use std::process::Command;

    assert_eq!(std::env::var("PP_NETWORK_POOL_TEST").as_deref(), Ok("1"));
    let instances = tempfile::tempdir().unwrap();
    let cgroups = tempfile::tempdir().unwrap();
    let host = HostNetwork::lock(96).unwrap();
    let nft = |args: &[&str]| {
        assert!(Command::new("nft").args(args).status().unwrap().success());
    };

    assert!(!host.has_firewall().unwrap());
    for stage in ["clean", "empty restart", "partial table"] {
        if stage == "partial table" {
            nft(&["delete", "table", "inet", "paperplanes_host"]);
            nft(&["add", "table", "inet", "paperplanes_host"]);
            assert!(host.verify_survivor_networks(&[], &[], true).is_err());
        }
        super::network::fence_unverified_startup_links(96, |_| {
            panic!("empty startup must have no managed candidates")
        })
        .unwrap();
        let (survivors, departed) =
            startup_inventory(instances.path(), cgroups.path(), None, false).unwrap();
        recover_networks(&host, instances.path(), &survivors, &departed, false, 2)
            .unwrap_or_else(|error| panic!("{stage}: {error}"));
        host.verify_survivor_networks(&[], &[], true)
            .unwrap_or_else(|error| panic!("{stage}: {error}"));
    }
    host.remove_orphans().unwrap();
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
    let host = Arc::new(HostNetwork::lock(96).unwrap());
    host.install().unwrap();
    let pool = NetworkPool::new(Arc::clone(&host), 2, UID_BASE);
    let id = Uuid::from_u128(1);
    let logical = Uuid::new_v4();
    let slot = 0;
    let uid = UID_BASE;
    let network = Network::new(id, slot);
    let mut profile = pp_profile::built_in_profiles().unwrap().remove(0);
    profile.egress.mode = pp_profile::EgressMode::Internet;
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
import ctypes, os, socket, sys, time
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
        request = conn.recv(4096)
        if request.startswith(b'GET ') and os.path.exists(sys.argv[4]):
            while os.path.exists(sys.argv[4]):
                time.sleep(0.01)
            continue
        if request.startswith(b'PATCH ') and os.path.exists(sys.argv[3]):
            conn.sendall(b'HTTP/1.1 500 Error\r\nContent-Length: 2\r\n\r\n{}')
        else:
            conn.sendall(b'HTTP/1.1 200 OK\r\nContent-Length: 19\r\n\r\n{"state":"Running"}')
"#;
    let spawn_peer = |socket: &std::path::Path, uid: u32, network: &Network| {
        let mut child = Command::new("nsenter")
            .arg(format!("--net={}", network.path().display()))
            .arg("python3")
            .args(["-c", child_code])
            .arg(socket)
            .arg(uid.to_string())
            .arg(format!("/run/fail-patch-{}", network.identity().host_dev))
            .arg(format!("/run/fail-probe-{}", network.identity().host_dev))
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
        owner: Some(MachineOwner::Sandbox(logical)),
        clone_initialized: None,
        warm_profile: None,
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
            startup_inventory(instances.path(), cgroups.path(), Some(&expected), false).unwrap();
        assert!(departed.is_empty());
        assert_eq!(adopted[0].0, logical);
        assert_eq!(adopted[0].2.pid, child.id());
    }
    fs::write(cgroup.join("cgroup.procs"), "1\n").unwrap();
    assert!(startup_inventory(instances.path(), cgroups.path(), Some(&expected), false).is_err());
    fs::write(cgroup.join("cgroup.procs"), format!("{}\n", child.id())).unwrap();

    for fenced in [false, true] {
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
        let departed_logical = Uuid::new_v4();
        departed_record.owner = Some(MachineOwner::Sandbox(departed_logical));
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
                sandbox_id: departed_logical,
                instance_id: departed_id,
            },
        ];
        assert_eq!(
            startup_inventory(instances.path(), cgroups.path(), Some(&expected), false)
                .unwrap()
                .0
                .len(),
            2
        );
        departing.kill().unwrap();
        departing.wait().unwrap();
        fs::remove_dir_all(&departed_cgroup).unwrap();
        let (attached, departed) = startup_inventory(
            instances.path(),
            cgroups.path(),
            fenced.then_some(expected.as_slice()),
            false,
        )
        .unwrap();
        assert_eq!(departed, [departed_id]);
        let guard = format!("paperplanes_{}", network.identity().host_dev);
        assert!(
            Command::new("nft")
                .args(["delete", "table", "inet", &guard])
                .status()
                .unwrap()
                .success()
        );
        recover_networks(&host, instances.path(), &attached, &departed, false, 8).unwrap();
        assert!(network.internet_guard_matches(&host));
        assert!(network.internet_namespace_matches(&host));
        super::remove_jail(&jail, departed_id, None).unwrap();
        assert_eq!(attached.len(), 1);
        assert_eq!(attached[0].2.pid, child.id());
        assert!(!jail.exists());
        assert!(!departed_network.path().exists());
        assert!(network.path().exists());
    }
    let second_id = Uuid::new_v4();
    let second_network = Network::new(second_id, 1);
    second_network
        .create(&host, uid + 1, &record.config.egress)
        .unwrap();
    let mut second = record.clone();
    second.id = second_id;
    second.slot = 1;
    second.uid = uid + 1;
    second.network = second_network.clone();
    second.root = instances.path().join(second_id.to_string()).join("root");
    second.owner = Some(MachineOwner::Sandbox(second_id));
    fs::create_dir_all(&second.root).unwrap();
    let mut second_child = spawn_peer(&second.root.join("api.sock"), second.uid, &second_network);
    let group = cgroups.path().join(second_id.to_string());
    fs::create_dir(&group).unwrap();
    fs::write(
        group.join("cgroup.procs"),
        format!("{}\n", second_child.id()),
    )
    .unwrap();
    fs::write(group.join("cgroup.events"), "populated 1\nfrozen 0\n").unwrap();

    let first_device = network.identity().host_dev;
    let second_device = second_network.identity().host_dev;
    let nft = |args: &[&str]| assert!(Command::new("nft").args(args).status().unwrap().success());
    let link_up = |device: &str| {
        let out = Command::new("ip")
            .args(["-j", "link", "show", "dev", device])
            .output()
            .unwrap();
        assert!(out.status.success());
        let link: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        link[0]["flags"]
            .as_array()
            .unwrap()
            .iter()
            .any(|flag| flag == "UP")
    };
    let ip = |args: &[&str]| assert!(Command::new("ip").args(args).status().unwrap().success());
    let unrelated = "ppvfff00ffaa00";
    // A survivor created by an older version has no ownership label.
    ip(&["link", "set", "dev", &first_device, "alias", ""]);
    let record_path = directory.join("vm.json");
    let second_path = second.root.parent().unwrap().join("vm.json");
    let mut off = second.clone();
    off.config.egress.mode = pp_profile::EgressMode::DenyByDefault;
    off.config.egress.allowlist = ["192.0.2.7/32", "198.51.100.27/24"]
        .into_iter()
        .map(|host| pp_profile::EgressRule {
            host: host.into(),
            port: 443.try_into().unwrap(),
        })
        .collect();
    second_network
        .apply_egress(&host, &off.config.egress)
        .unwrap();
    super::write_json(&second_path, &off).unwrap();
    for missing_record in [true, false] {
        ip(&[
            "link",
            "add",
            unrelated,
            "type",
            "veth",
            "peer",
            "name",
            "unrelated",
        ]);
        ip(&["link", "set", "dev", unrelated, "up"]);
        assert!(link_up(&first_device));
        assert!(link_up(&second_device));
        nft(&[
            "delete",
            "table",
            "inet",
            &format!("paperplanes_{first_device}"),
        ]);
        let probe_flag = format!("/run/fail-probe-{first_device}");
        if missing_record {
            fs::remove_file(&record_path).unwrap();
        } else {
            fs::write(&probe_flag, "").unwrap();
        }
        let result = fence_inventory_error(
            startup_inventory(instances.path(), cgroups.path(), None, false),
            || host.fence_inventory_links(),
        );
        let error = result.err().unwrap();
        if missing_record {
            assert!(
                error
                    .to_string()
                    .contains("could not read the live VM record")
            );
            super::write_json(&record_path, &record).unwrap();
        } else {
            assert!(error.to_string().contains("could not verify live VM"));
            fs::remove_file(&probe_flag).unwrap();
        }
        assert!(!link_up(&first_device));
        assert!(!link_up(&second_device));
        assert!(link_up(unrelated));
        // Keep the unrelated fixture out of orphan reclamation, which uses
        // the runtime's reserved name range.
        ip(&["link", "del", unrelated]);
        let (attached, departed) = fence_inventory_error(
            startup_inventory(instances.path(), cgroups.path(), None, false),
            || host.fence_inventory_links(),
        )
        .unwrap();
        recover_networks(&host, instances.path(), &attached, &departed, false, 8).unwrap();
        assert!(link_up(&first_device));
        assert!(link_up(&second_device));
    }
    // Keep the shared chain and both membership sets, but remove the actual
    // host input guard. Recovery alone must reject this weaker firewall.
    host.fence_inventory_links().unwrap();
    nft(&["flush", "chain", "inet", "paperplanes_host", "input"]);
    let (survivors, departed) =
        startup_inventory(instances.path(), cgroups.path(), None, false).unwrap();
    let error =
        recover_networks(&host, instances.path(), &survivors, &departed, false, 8).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("invalid live-upgrade shared host firewall")
    );
    assert!(!link_up(&first_device));
    assert!(!link_up(&second_device));
    nft(&[
        "add",
        "rule",
        "inet",
        "paperplanes_host",
        "input",
        "iifname",
        "@sandbox_devices",
        "drop",
    ]);
    recover_networks(&host, instances.path(), &survivors, &departed, false, 8).unwrap();
    assert!(link_up(&first_device));
    assert!(link_up(&second_device));

    // Lowering the reserved share below 512 fences Internet without
    // taking an otherwise usable node or an Off sandbox out of service.
    let limited = host.with_test_sandbox_limit(128);
    recover_networks(&limited, instances.path(), &survivors, &departed, false, 8).unwrap();
    assert!(!link_up(&first_device));
    assert!(link_up(&second_device));
    let error = limited
        .check_egress_capacity(&record.config.egress)
        .unwrap_err();
    assert!(error.to_string().contains("needs at least 512"));
    assert!(matches!(
        super::driver_error(error),
        crate::VmmError::HostCapacity {
            resource: "internet_sandboxes",
            limit: 0,
            current: 0,
        }
    ));
    limited.check_egress_capacity(&off.config.egress).unwrap();
    let off_create = Network::new(Uuid::new_v4(), 2);
    off_create
        .create(&limited, uid + 2, &off.config.egress)
        .unwrap();
    off_create.remove(&limited).unwrap();
    recover_networks(&host, instances.path(), &survivors, &departed, false, 8).unwrap();

    // A claimed but uninitialized Off clone has a saved allowlist. Restore
    // the empty policy rather than making those destinations reachable.
    let mut pending_off = off.clone();
    pending_off.warm_profile = Some("agent".into());
    pending_off.clone_initialized = Some(false);
    super::write_json(&second_path, &pending_off).unwrap();
    let (pending, departed_pending) =
        startup_inventory(instances.path(), cgroups.path(), None, false).unwrap();
    recover_networks(
        &host,
        instances.path(),
        &pending,
        &departed_pending,
        false,
        8,
    )
    .unwrap();
    assert!(link_up(&second_device));
    assert!(second_network.closed_policy_matches(
        &host,
        &super::CLOSED_WARM_EGRESS,
        &Default::default()
    ));
    assert!(!second_network.closed_policy_matches(
        &host,
        &pending_off.config.egress,
        &Default::default()
    ));
    super::write_json(&second_path, &off).unwrap();

    // Off repair also works when the base filter table is missing entirely.
    let second_namespace = second_network.identity().namespace;
    ip(&[
        "netns",
        "exec",
        &second_namespace,
        "nft",
        "delete",
        "table",
        "inet",
        "paperplanes",
    ]);
    recover_networks(&host, instances.path(), &survivors, &departed, false, 8).unwrap();
    assert!(link_up(&second_device));
    ip(&[
        "netns",
        "exec",
        &second_namespace,
        "nft",
        "list",
        "chain",
        "inet",
        "paperplanes",
        "egress",
    ]);

    second_network
        .apply_egress(&host, &second.config.egress)
        .unwrap();
    super::write_json(&second_path, &second).unwrap();

    let attached = |second: &MachineRecord| {
        vec![
            (
                logical,
                record.clone(),
                super::probe_survivor(&record, cgroups.path()).unwrap(),
            ),
            (
                second_id,
                second.clone(),
                super::probe_survivor(second, cgroups.path()).unwrap(),
            ),
        ]
    };
    for device in [&first_device, &second_device] {
        nft(&["delete", "table", "inet", &format!("paperplanes_{device}")]);
    }
    nft(&[
        "delete",
        "element",
        "inet",
        "paperplanes_host",
        "sandbox_devices",
        "{",
        &format!("\"{second_device}\""),
        "}",
    ]);
    assert!(recover_networks(&host, instances.path(), &attached(&second), &[], false, 8).is_err());
    assert!(!link_up(&first_device));
    assert!(!link_up(&second_device));
    nft(&[
        "add",
        "element",
        "inet",
        "paperplanes_host",
        "sandbox_devices",
        "{",
        &format!("\"{second_device}\""),
        "}",
    ]);

    let failure = format!("/run/fail-patch-{first_device}");
    fs::write(&failure, "").unwrap();
    assert!(recover_networks(&host, instances.path(), &attached(&second), &[], false, 8).is_err());
    fs::remove_file(&failure).unwrap();
    assert!(!link_up(&first_device));
    assert!(link_up(&second_device));

    // An old-cap guard needs repair in both layers. The old warm clone
    // still has the egress chain that proves initialization completed.
    second_network
        .install_previous_internet_policy(&host)
        .unwrap();
    assert!(!second_network.internet_guard_matches(&host));
    assert!(!second_network.internet_namespace_matches(&host));
    let mut legacy = second.clone();
    legacy.warm_profile = Some("agent".into());
    let metadata = instances.path().join(second_id.to_string()).join("vm.json");
    super::write_json(&metadata, &legacy).unwrap();
    recover_networks(&host, instances.path(), &attached(&legacy), &[], false, 8).unwrap();
    assert!(link_up(&second_device));
    assert!(second_network.internet_guard_matches(&host));
    assert!(second_network.internet_namespace_matches(&host));
    assert_eq!(
        super::read_json::<MachineRecord>(&metadata)
            .unwrap()
            .clone_initialized,
        Some(true)
    );

    // Ownership, and even an installed host guard, do not prove the new
    // clone completed initialization. Its namespace must stay closed.
    let off = pp_profile::Egress {
        mode: pp_profile::EgressMode::DenyByDefault,
        allowlist: Vec::new(),
    };
    second_network.apply_egress(&host, &off).unwrap();
    let mut interrupted = legacy;
    interrupted.clone_initialized = Some(false);
    super::write_json(&metadata, &interrupted).unwrap();
    recover_networks(
        &host,
        instances.path(),
        &attached(&interrupted),
        &[],
        false,
        8,
    )
    .unwrap();
    assert!(!link_up(&second_device));
    assert!(link_up(&first_device));

    // The idle Internet clone has a closed namespace and deliberately no
    // host Internet guard. The startup fence may have brought its link down.
    let mut idle = interrupted.clone();
    idle.owner = Some(MachineOwner::Internal);
    nft(&[
        "delete",
        "table",
        "inet",
        &format!("paperplanes_{second_device}"),
    ]);
    assert!(
        second_network
            .apply_claimed_egress(&host, &idle.config.egress)
            .unwrap_err()
            .to_string()
            .contains("host link is down")
    );
    recover_networks(&host, instances.path(), &attached(&idle), &[], false, 8).unwrap();
    assert!(link_up(&second_device));
    assert!(second_network.closed_policy_matches(
        &host,
        &super::CLOSED_WARM_EGRESS,
        &Default::default()
    ));
    assert!(!second_network.internet_guard_matches(&host));
    second_network
        .apply_claimed_egress(&host, &idle.config.egress)
        .unwrap();
    assert!(second_network.internet_guard_matches(&host));

    // A temporary template from an earlier runtime could have an open link.
    // It must give up that Internet capacity before owned guests are repaired.
    let mut template = interrupted;
    template.owner = Some(MachineOwner::Internal);
    template.warm_profile = None;
    template.clone_initialized = None;
    second_network
        .install_previous_internet_policy(&host)
        .unwrap();
    assert!(
        Command::new("ip")
            .args(["link", "set", "dev", &second_device, "up"])
            .status()
            .unwrap()
            .success()
    );
    recover_networks(&host, instances.path(), &attached(&template), &[], false, 8).unwrap();
    assert!(!link_up(&second_device));
    assert!(link_up(&first_device));

    second_child.kill().unwrap();
    second_child.wait().unwrap();
    second_network.remove(&host).unwrap();

    let device = network.identity().host_dev;
    host.remove_host_device(&device).unwrap();
    // The peer namespace can disappear between enumeration and deletion.
    host.remove_host_device(&device).unwrap();
    host.verify_survivor_networks(&[&network], &[], false)
        .unwrap();
    assert!(network.path().exists());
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
#[ignore = "requires root in an isolated mount and network namespace; measures 96 and 200 live Off links"]
fn dense_startup_off_policy_verification() {
    use std::{
        collections::BTreeMap,
        ffi::CString,
        io::{BufRead, BufReader, Write},
        process::{Command, Stdio},
        time::Instant,
    };

    assert_eq!(std::env::var("PP_NETWORK_POOL_TEST").as_deref(), Ok("1"));
    let host = HostNetwork::lock(200).unwrap();
    host.install().unwrap();
    let instances = tempfile::tempdir().unwrap();
    let cgroups = tempfile::tempdir().unwrap();
    let profile = pp_profile::built_in_profiles().unwrap().remove(0);
    let image = crate::FakeVmm::default()
        .prepare_image(&profile.guest)
        .unwrap();
    // Fork one small controller per batch. Each child holds a distinct real
    // namespace with the same process identity used during early verification.
    let peer_code = r#"
import ctypes, json, os, signal, sys
libc = ctypes.CDLL(None)
children = []
try:
    for path, uid in json.loads(sys.stdin.readline()):
        read_fd, write_fd = os.pipe()
        parent = os.getpid()
        pid = os.fork()
        if pid == 0:
            os.close(read_fd)
            fd = os.open(path, os.O_RDONLY)
            assert libc.setns(fd, 0) == 0
            os.close(fd)
            os.setuid(uid)
            assert libc.prctl(1, signal.SIGKILL, 0, 0, 0) == 0
            assert os.getppid() == parent
            assert libc.prctl(15, b"firecracker", 0, 0, 0) == 0
            os.write(write_fd, b"1")
            os.close(write_fd)
            signal.pause()
            os._exit(0)
        children.append(pid)
        os.close(write_fd)
        assert os.read(read_fd, 1) == b"1"
        os.close(read_fd)
    print(json.dumps(children), flush=True)
    sys.stdin.read()
finally:
    for pid in children:
        try:
            os.kill(pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
    for pid in children:
        os.waitpid(pid, 0)
"#;
    let mut candidates = BTreeMap::new();
    let mut controllers = Vec::new();
    for (start, count) in [(0, 96u16), (96, 200)] {
        let mut batch = Vec::new();
        for slot in start..count {
            let id = Uuid::new_v4();
            let directory = instances.path().join(id.to_string());
            let root = directory.join("root");
            fs::create_dir_all(&root).unwrap();
            let network = Network::new(id, slot);
            let uid = UID_BASE + u32::from(slot);
            network
                .create(&host, uid, &super::CLOSED_WARM_EGRESS)
                .unwrap();
            let name = network.identity().host_dev;
            let raw_name = CString::new(name.as_str()).unwrap();
            let index = unsafe { libc::if_nametoindex(raw_name.as_ptr()) };
            assert_ne!(index, 0);
            candidates.insert(name, (u64::from(index), false));
            batch.push((id, network.path(), uid));
            super::write_json(
                &directory.join("vm.json"),
                &MachineRecord {
                    id,
                    slot,
                    uid,
                    root,
                    network,
                    config: MachineConfig {
                        image: image.clone(),
                        resources: profile.resources.clone(),
                        max_per_node: None,
                        placement: None,
                        egress: super::CLOSED_WARM_EGRESS.clone(),
                        readiness: Vec::new(),
                    },
                    swap_mib: 0,
                    numa_node: None,
                    disk_rate_limit: None,
                    reserved_disk_mib: 0,
                    owner: Some(MachineOwner::Sandbox(id)),
                    clone_initialized: None,
                    warm_profile: None,
                },
            )
            .unwrap();
        }
        let mut actor = Command::new("python3")
            .args(["-u", "-c", peer_code])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let control = actor.stdin.as_mut().unwrap();
        let commands: Vec<_> = batch.iter().map(|(_, path, uid)| (path, uid)).collect();
        writeln!(control, "{}", serde_json::to_string(&commands).unwrap()).unwrap();
        let mut ready = String::new();
        BufReader::new(actor.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        let pids: Vec<u32> = serde_json::from_str(&ready).unwrap();
        assert_eq!(pids.len(), batch.len());
        for ((id, _, _), pid) in batch.into_iter().zip(pids) {
            let group = cgroups.path().join(id.to_string());
            fs::create_dir(&group).unwrap();
            fs::write(group.join("cgroup.events"), "populated 1\nfrozen 0\n").unwrap();
            fs::write(group.join("cgroup.procs"), pid.to_string()).unwrap();
        }
        controllers.push(actor);

        let started = Instant::now();
        let serial = super::verify_startup_sandboxes_with_workers(
            instances.path().to_owned(),
            cgroups.path().to_owned(),
            None,
            candidates.clone(),
            1,
        );
        println!(
            "{count} Off links, one worker (proofs only): {}/{} in {:.1} ms",
            serial.len(),
            count,
            started.elapsed().as_secs_f64() * 1000.0
        );
        for trial in 1..=3 {
            let started = Instant::now();
            let mut verified = 0;
            super::network::fence_unverified_startup_links(200, |candidates| {
                let proofs = super::verify_startup_sandboxes(
                    instances.path().to_owned(),
                    cgroups.path().to_owned(),
                    None,
                    candidates,
                );
                verified = proofs.len();
                proofs
            })
            .unwrap();
            println!(
                "{count} Off links, full startup check, trial {trial}: {verified}/{count} in {:.1} ms",
                started.elapsed().as_secs_f64() * 1000.0
            );
            assert_eq!(verified, usize::from(count));
        }
    }
    for mut actor in controllers {
        drop(actor.stdin.take());
        assert!(actor.wait().unwrap().success());
    }
}

#[test]
#[ignore = "called by the isolated systemd restart fixture"]
fn systemd_restart_keeps_the_survivor_network() {
    use std::{os::unix::fs::MetadataExt, path::PathBuf, process::Command, thread};

    let fixture = PathBuf::from(std::env::var_os("PP_NETNS_RESTART_FIXTURE").unwrap());
    let read_id = |name| -> Uuid {
        fs::read_to_string(fixture.join(name))
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    };
    let first = read_id("instance");
    let second = read_id("next-instance");
    let jails = fixture.join("sandbox/jails/firecracker");
    let phase = fs::read_to_string(fixture.join("phase")).unwrap();
    let phase = phase.trim();
    let cgroups = fixture.join("cgroups");
    let first_link = Network::new(first, 0).identity().host_dev;
    let second_link = Network::new(second, 1).identity().host_dev;
    let link_up = |device: &str| {
        let output = Command::new("ip")
            .args(["-j", "link", "show", "dev", device])
            .output()
            .unwrap();
        assert!(output.status.success());
        let links: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        links[0]["flags"]
            .as_array()
            .unwrap()
            .iter()
            .any(|flag| flag == "UP")
    };
    let early = super::network::fence_unverified_startup_links(96, |candidates| {
        super::verify_startup_sandboxes(jails.clone(), cgroups.clone(), None, candidates)
    });
    if phase == "bad-link-dump" {
        assert!(early.is_err());
        fs::write(fixture.join("fallback-fenced"), "fenced\n").unwrap();
        return;
    }
    early.unwrap();

    if phase == "off-drift" {
        assert!(link_up(&first_link), "healthy Internet link was fenced");
        assert!(
            !link_up(&second_link),
            "Off link with altered live rules was left up"
        );
    }

    if phase == "unreadable-firewall" {
        assert!(!link_up(&first_link));
        assert!(!link_up(&second_link));
        fs::write(fixture.join("unreadable-fenced"), "fenced\n").unwrap();
        return;
    }
    if phase == "hung-api" {
        assert!(!link_up(&first_link));
        assert!(link_up(&second_link));
        let started = std::time::Instant::now();
        let error = startup_inventory(&jails, &cgroups, None, false)
            .err()
            .unwrap();
        assert!(error.to_string().contains("could not verify live VM"));
        assert!(started.elapsed() < Duration::from_secs(4));
        fs::write(fixture.join("hung-fenced"), "fenced\n").unwrap();
        return;
    }
    if matches!(phase, "first" | "second") {
        assert!(link_up(&first_link), "healthy Internet link was fenced");
        if phase == "second" {
            assert!(link_up(&second_link), "healthy Off link was fenced");
        }
    }

    let error = fs::File::create("/run/paperplanes-host/write-test").unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::EROFS));
    let host = HostNetwork::lock(96).unwrap();
    let mount_ns = fs::read_link("/proc/self/ns/mnt").unwrap();
    let record_mount = || {
        fs::write(
            fixture.join("mount-ns"),
            mount_ns.as_os_str().as_encoded_bytes(),
        )
        .unwrap();
    };
    let prepare = |id: Uuid, slot: u16, ready: &str| {
        let instance = jails.join(id.to_string());
        let root = instance.join("root");
        let network = Network::new(id, slot);
        let uid = UID_BASE + u32::from(slot);
        let mut profile = pp_profile::built_in_profiles().unwrap().remove(0);
        if slot == 0 {
            profile.egress.mode = pp_profile::EgressMode::Internet;
        }
        // Leave a valid Internet host guard on the Off fixture. The
        // recorded Off mode still requires checking the live namespace.
        let mut initial_egress = profile.egress.clone();
        initial_egress.mode = pp_profile::EgressMode::Internet;
        network.create(&host, uid, &initial_egress).unwrap();
        if profile.egress.mode != initial_egress.mode {
            network.apply_egress(&host, &profile.egress).unwrap();
        }
        fs::create_dir_all(&root).unwrap();
        let record = MachineRecord {
            id,
            uid,
            slot,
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
            owner: Some(MachineOwner::Sandbox(id)),
            clone_initialized: None,
            warm_profile: None,
        };
        super::write_json(&instance.join("vm.json"), &record).unwrap();
        fs::write(fixture.join(format!("{ready}-uid")), uid.to_string()).unwrap();
        fs::write(fixture.join(ready), "ready\n").unwrap();
    };

    if phase != "prepare" {
        if matches!(phase, "first" | "second") {
            // The fixture pins the previous namespace inode for these starts.
            assert_ne!(
                mount_ns.as_os_str().as_encoded_bytes(),
                fs::read(fixture.join("mount-ns")).unwrap(),
            );
        }
        let (adopted, departed) = startup_inventory(&jails, &cgroups, None, false).unwrap();
        assert!(departed.is_empty());
        let expected = if phase == "first" {
            HashSet::from([first])
        } else {
            HashSet::from([first, second])
        };
        assert_eq!(
            adopted.iter().map(|(id, _, _)| *id).collect::<HashSet<_>>(),
            expected
        );
        for (_, record, _) in &adopted {
            let network = &record.network;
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
        }
        recover_networks(&host, &jails, &adopted, &departed, false, 8).unwrap();
        if matches!(phase, "resume" | "off-drift") {
            assert!(link_up(&first_link));
            assert!(link_up(&second_link));
        }
        for (_, record, peer) in &adopted {
            let bound = fs::metadata(record.network.path()).unwrap();
            let live = peer.network_namespace().unwrap().metadata().unwrap();
            assert_eq!((bound.dev(), bound.ino()), (live.dev(), live.ino()));
        }
    }

    record_mount();
    match phase {
        "prepare" => {
            host.install().unwrap();
            prepare(first, 0, "ready");
        }
        "first" => prepare(second, 1, "second-ready"),
        "second" | "resume" | "off-drift" => {
            fs::write(fixture.join("passed"), "passed\n").unwrap();
            return;
        }
        _ => panic!("unexpected restart phase"),
    }
    loop {
        thread::park();
    }
}
