use super::*;
use crate::firecracker::{
    DiskBudget, HostLimits,
    host::{LaunchCredits, cgroup_root},
};
use std::{
    collections::HashSet,
    env,
    num::{NonZeroU16, NonZeroU32, NonZeroUsize},
    process::{Child, Command},
};

struct Fixture {
    directory: PathBuf,
    sandbox: PathBuf,
    jailer: PathBuf,
    firecracker: PathBuf,
}

impl Fixture {
    fn from_env() -> Self {
        let directory =
            PathBuf::from(env::var_os("PP_WARM_POOL_TEST_DIR").expect("dedicated test directory"));
        Self {
            sandbox: directory.join("s"),
            directory,
            jailer: PathBuf::from(env::var_os("PP_WARM_POOL_TEST_JAILER").expect("test jailer")),
            firecracker: PathBuf::from(
                env::var_os("PP_WARM_POOL_TEST_FIRECRACKER").expect("test Firecracker"),
            ),
        }
    }

    fn open(&self) -> Arc<Firecracker> {
        self.open_with_density(2)
    }

    fn open_with_density(&self, density: u32) -> Arc<Firecracker> {
        self.open_with_disk_limits(density, None)
    }

    fn open_with_disk_limits(&self, density: u32, iops: Option<u32>) -> Arc<Firecracker> {
        let database = self.directory.join("db");
        fs::create_dir_all(&database).unwrap();
        Arc::new(
            Firecracker::open(
                &self.directory.join("assets"),
                &self.directory.join("state"),
                &self.sandbox,
                &database,
                &self.jailer,
                &self.firecracker,
                HostLimits {
                    memory_reserve_mib: 0,
                    disk_reserve_mib: 0,
                    disk_budget: DiskBudget {
                        bandwidth_mib_per_sec: NonZeroU32::new(500).unwrap(),
                        read_mib_per_sec: None,
                        write_mib_per_sec: None,
                        read_iops: iops,
                        write_iops: iops,
                        burst_credit_mib: 3_072,
                        peak_mib_per_sec: None,
                        ops_per_sec: None,
                        active_sandboxes: NonZeroU32::new(density).unwrap(),
                        max_weight_vcpus: NonZeroU16::MIN,
                    },
                    network_setup_concurrency: NonZeroUsize::new(2).unwrap(),
                },
            )
            .unwrap(),
        )
    }

    fn jails(&self) -> PathBuf {
        self.sandbox.join("jails").join(
            self.firecracker
                .canonicalize()
                .unwrap()
                .file_name()
                .unwrap(),
        )
    }
}

struct CrashChild(Child);

impl CrashChild {
    fn kill(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Drop for CrashChild {
    fn drop(&mut self) {
        self.kill();
    }
}

fn wait_for(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !condition() {
        assert!(Instant::now() < deadline, "test condition timed out");
        thread::sleep(Duration::from_millis(20));
    }
}

fn profile_and_config(vmm: &Firecracker) -> (Profile, MachineConfig) {
    let mut profile = pp_profile::built_in_profiles().unwrap().remove(0);
    profile.resources.memory_mb = 256_u32.try_into().unwrap();
    let image = vmm.prepare_image(&profile.guest).unwrap();
    let image_mib = fs::metadata(&image.image_ref)
        .unwrap()
        .len()
        .div_ceil(1024 * 1024);
    profile.resources.disk_mb = u32::try_from(image_mib.max(256))
        .unwrap()
        .try_into()
        .unwrap();
    profile.resources.disk_io = Some(pp_profile::DiskIo {
        peak_mib_per_sec: NonZeroU32::new(300),
        ..pp_profile::DiskIo::default()
    });
    profile.admission.max_per_node = 2_u32.try_into().unwrap();
    profile.egress.allowlist = vec![pp_profile::EgressRule {
        host: "1.1.1.1/32".into(),
        port: 443_u16.try_into().unwrap(),
    }];
    profile.start = StartMode::Warm {
        pool_size: None,
        warmup: vec![vec![
            "/bin/sh".into(),
            "-ec".into(),
            "cat /etc/machine-id > /root/warmup-id".into(),
        ]],
    };
    let config = MachineConfig {
        image,
        resources: profile.resources.clone(),
        max_per_node: Some(profile.admission.max_per_node),
        egress: profile.egress.clone(),
        readiness: profile.readiness.clone(),
    };
    (profile, config)
}

fn start(vmm: &Firecracker, profile: &Profile, config: &MachineConfig) -> Uuid {
    let id = Uuid::new_v4();
    let StartMode::Warm { warmup, .. } = &profile.start else {
        unreachable!()
    };
    vmm.start_warm(id, &profile.id, warmup, config, CreateCheck::default())
        .unwrap();
    id
}

fn exec(vmm: &Firecracker, id: Uuid, command: &str) -> String {
    exec_with_timeout(vmm, id, command, 2_000)
}

fn exec_with_timeout(vmm: &Firecracker, id: Uuid, command: &str, timeout_ms: u32) -> String {
    let request = Request::exec(pp_api::ExecRequest {
        argv: vec!["/bin/sh".into(), "-ec".into(), command.into()],
        timeout_ms: Some(timeout_ms),
    });
    let Reply::Exec(reply) = vmm.guest(id, request).unwrap() else {
        panic!("expected an exec reply");
    };
    assert_eq!(reply.result.exit_code, 0, "{}", reply.result.stderr);
    reply.result.stdout
}

/// Uses the same isolated fixture as the warm pool test.
#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn disk_credits_burst_then_return_to_the_sustained_share() {
    let fixture = Fixture::from_env();
    // Leave enough physical IOPS for the guest bandwidth bucket to set the pace.
    let vmm = fixture.open_with_disk_limits(4, Some(12_000));
    let (_, mut config) = profile_and_config(&vmm);
    config.resources.disk_mb = NonZeroU32::new(4_096).unwrap();
    config.resources.disk_io = None;
    config.max_per_node = NonZeroU32::new(4);
    let id = Uuid::new_v4();
    vmm.create(id, &config).unwrap();
    vmm.start(id).unwrap();
    assert_disk_burst_and_sustained_share(&vmm, id);
    vmm.delete(id).unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn adopted_clone_uses_customer_disk_budget_after_template_prefetch() {
    let fixture = Fixture::from_env();
    let vmm = fixture.open_with_disk_limits(4, Some(12_000));
    let (mut profile, mut config) = profile_and_config(&vmm);
    // The two warm-clone drives split this sustained rate. Writes to the
    // private upper drive should settle near 125 MiB/s.
    config.resources.disk_mb = NonZeroU32::new(4_096).unwrap();
    config.resources.disk_io = Some(pp_profile::DiskIo {
        bandwidth_mib_per_sec: NonZeroU32::new(250),
        peak_mib_per_sec: NonZeroU32::new(300),
        ..pp_profile::DiskIo::default()
    });
    profile.resources = config.resources.clone();
    profile.start = StartMode::Warm {
        pool_size: Some(1),
        warmup: vec![vec!["node".into(), "-v".into()]],
    };
    vmm.prepare_warm_profiles(std::slice::from_ref(&profile))
        .unwrap();
    let slot = vmm.warm.slot(&profile.id).unwrap();
    let pooled = slot.cache.lock().unwrap().pool[0];
    assert_eq!(
        vmm.machine(pooled)
            .unwrap()
            .disk_rate_limit()
            .unwrap()
            .refillable_credit_mib,
        0
    );
    let limits = cgroup_root().join(pooled.to_string()).join("io.max");
    let before = fs::read_to_string(&limits).unwrap();
    assert!(before.contains("rbps=314572800 wbps=314572800"));
    let id = start(&vmm, &profile, &config);
    let machine = vmm.machine(id).unwrap();
    assert_eq!(machine.record.id, pooled);
    assert_eq!(fs::read_to_string(limits).unwrap(), before);
    assert_eq!(
        machine.disk_rate_limit().unwrap().refillable_credit_mib,
        3_072
    );
    assert!(exec(&vmm, id, "node -v").starts_with('v'));
    assert_disk_burst_and_sustained_share(&vmm, id);
    vmm.delete(id).unwrap();
    vmm.shutdown_warm_pool().unwrap();
}

fn assert_disk_burst_and_sustained_share(vmm: &Firecracker, id: Uuid) {
    // Keep the virtio queue busy with concurrent direct writes. Reuse the
    // same 2 GiB of extents and use one flush after the measured windows.
    let output = exec_with_timeout(
        vmm,
        id,
        r#"
            write_window() {
                start=$(date +%s%N)
                pids=
                for stream in 1 2 3 4; do
                    dd if=/dev/zero of="/root/disk-credits-$stream" bs=1M count=512 \
                        oflag=direct conv=notrunc status=none &
                    pids="$pids $!"
                done
                for pid in $pids; do wait "$pid"; done
                end=$(date +%s%N)
                printf '%s\n' "$((end - start))"
            }
            for segment in 1 2 3 4 5 6; do write_window; done
            sync
        "#,
        165_000,
    );
    let rates = output
        .lines()
        .map(|line| 2_048.0 * 1e9 / line.parse::<f64>().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(rates.len(), 6);
    println!("2 GiB write windows (MiB/s): {rates:.1?}");
    assert!(rates[0] > 175.0, "initial write should spend credits");
    assert!(
        (110.0..=140.0).contains(&rates[5]),
        "sustained writes should converge to 125 MiB/s"
    );
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn manual_snapshot_restore_accounts_for_saved_credits() {
    let fixture = Fixture::from_env();
    let vmm = fixture.open_with_density(4);
    let (_, config) = profile_and_config(&vmm);
    let original = Uuid::new_v4();
    vmm.create(original, &config).unwrap();
    vmm.start(original).unwrap();
    exec(
        &vmm,
        original,
        "printf snapshot > /root/snapshot-marker; sync",
    );
    vmm.pause(original).unwrap();
    let snapshot = vmm.snapshot(original).unwrap();
    vmm.delete(original).unwrap();

    for expected in [3_072, 0] {
        if expected == 0 {
            let no_credits = DiskBudget {
                burst_credit_mib: 0,
                ..vmm.limits.disk_budget
            };
            *vmm.launch_credits.lock().unwrap() = LaunchCredits::new(&no_credits, Instant::now());
        }
        let restored = Uuid::new_v4();
        vmm.restore(restored, &snapshot).unwrap();
        let limit = vmm.machine(restored).unwrap().disk_rate_limit().unwrap();
        assert_eq!(limit.refillable_credit_mib, expected);
        vmm.resume(restored).unwrap();
        assert_eq!(
            exec(&vmm, restored, "cat /root/snapshot-marker"),
            "snapshot"
        );
        vmm.delete(restored).unwrap();
    }
}

fn namespace_has_egress(vm: &Machine) -> bool {
    let namespace = vm.record.network.path();
    let output = Command::new("ip")
        .args(["netns", "exec"])
        .arg(namespace.file_name().unwrap())
        .args(["nft", "list", "chain", "inet", "paperplanes", "egress"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .contains("1.1.1.1")
}

/// Run as root in a dedicated Linux network and mount namespace on a KVM host.
/// The fixture has assets/ with linux-x86_64.vmlinux and a protocol-4 agent
/// rootfs alias to an immutable base image under s/base-images/. The empty
/// sandbox filesystem s/ must be mounted separately from the fixture directory.
#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn warm_pool_clone_isolation_refill_and_crash_recovery() {
    let fixture = Fixture::from_env();
    let ready = fixture.directory.join("child-ready");
    if env::var_os("PP_WARM_POOL_CRASH_CHILD").is_some() {
        let vmm = fixture.open();
        let (profile, config) = profile_and_config(&vmm);
        vmm.prepare_warm_profiles(std::slice::from_ref(&profile))
            .unwrap();
        start(&vmm, &profile, &config);
        fs::write(ready, b"ready").unwrap();
        loop {
            thread::park();
        }
    }

    let mut child = CrashChild(Command::new(env::current_exe().unwrap())
        .args(["--ignored", "--exact", "firecracker::warm::metal_tests::warm_pool_clone_isolation_refill_and_crash_recovery"])
        .env("PP_WARM_POOL_CRASH_CHILD", "1")
        .spawn().unwrap());
    wait_for(|| {
        assert!(
            child.0.try_wait().unwrap().is_none(),
            "crash fixture child exited"
        );
        ready.exists()
    });
    let jails = fixture.jails();
    assert_eq!(fs::read_dir(&jails).unwrap().count(), 2);
    let interrupted = jails.join(Uuid::new_v4().to_string());
    fs::create_dir(&interrupted).unwrap();
    fs::write(interrupted.join("vm.tmp"), b"{").unwrap();
    child.kill();

    let vmm = fixture.open();
    assert_eq!(fs::read_dir(&jails).unwrap().count(), 0);
    assert!(vmm.inventory().unwrap().is_empty());

    let (profile, config) = profile_and_config(&vmm);
    let cold = Uuid::new_v4();
    let mut cold_config = config.clone();
    cold_config.image.agent_protocol = 0;
    vmm.create(cold, &cold_config).unwrap();
    vmm.start(cold).unwrap();
    let cold_hostname = exec(&vmm, cold, "hostname; getent ahostsv4 \"$(hostname)\"");
    let mut cold_lines = cold_hostname.lines();
    assert_eq!(cold_lines.next(), Some("paperplanes"));
    assert_eq!(
        cold_lines
            .next()
            .unwrap()
            .split_whitespace()
            .collect::<Vec<_>>(),
        ["127.0.1.1", "STREAM", "paperplanes"]
    );
    vmm.pause(cold).unwrap();
    let snapshot = vmm.snapshot(cold).unwrap();
    let restored = Uuid::new_v4();
    vmm.restore(restored, &snapshot).unwrap();
    vmm.resume(restored).unwrap();
    assert_eq!(exec(&vmm, restored, "hostname"), "paperplanes\n");
    vmm.delete(restored).unwrap();
    vmm.delete(cold).unwrap();
    let mut legacy = config.clone();
    legacy.image.agent_protocol = pp_guest::CLONE_PROTOCOL - 1;
    assert!(
        vmm.start_warm(
            Uuid::new_v4(),
            &profile.id,
            &[],
            &legacy,
            CreateCheck::default()
        )
        .is_err()
    );
    assert_eq!(fs::read_dir(&jails).unwrap().count(), 0);

    vmm.prepare_warm_profiles(std::slice::from_ref(&profile))
        .unwrap();
    let slot = vmm.warm.slot(&profile.id).unwrap();
    let initial: HashSet<_> = slot.cache.lock().unwrap().pool.iter().copied().collect();
    assert_eq!(initial.len(), 2);
    for &idle in &initial {
        assert!(vmm.guest(idle, Request::Health).is_err());
        assert!(!namespace_has_egress(&vmm.machine(idle).unwrap()));
    }
    let (first, second) = thread::scope(|scope| {
        let first = scope.spawn(|| start(&vmm, &profile, &config));
        let second = scope.spawn(|| start(&vmm, &profile, &config));
        (first.join().unwrap(), second.join().unwrap())
    });
    assert!(slot.cache.lock().unwrap().pool.is_empty());
    let first_host = vmm.machine(first).unwrap().record.id;
    let second_host = vmm.machine(second).unwrap().record.id;
    assert!(namespace_has_egress(&vmm.machine(first).unwrap()));
    assert!(namespace_has_egress(&vmm.machine(second).unwrap()));
    assert_eq!(HashSet::from([first_host, second_host]), initial);
    for id in [first_host, second_host] {
        let limits = fs::read_to_string(cgroup_root().join(id.to_string()).join("io.max")).unwrap();
        assert!(limits.contains("rbps=314572800 wbps=314572800"), "{limits}");
    }
    assert_eq!(
        vmm.inventory().unwrap().into_iter().collect::<HashSet<_>>(),
        HashSet::from([first, second])
    );

    let identity_and_entropy = |id: Uuid| {
        let output = exec(
            &vmm,
            id,
            "cmp /etc/machine-id /root/warmup-id; cmp /etc/machine-id /var/lib/dbus/machine-id; cat /etc/machine-id; hostname; getent ahostsv4 \"$(hostname)\" | grep STREAM; date +%s; cat /proc/sys/kernel/random/boot_id; od -An -N32 -tx1 /dev/urandom",
        );
        let mut lines = output.lines();
        let identity = id.simple().to_string();
        assert_eq!(lines.next(), Some(identity.as_str()));
        assert_eq!(lines.next(), Some(format!("pp-{identity}").as_str()));
        assert_eq!(
            lines.next().unwrap().split_whitespace().collect::<Vec<_>>(),
            ["127.0.1.1", "STREAM", &format!("pp-{identity}")]
        );
        let guest_seconds = lines.next().unwrap().parse::<u64>().unwrap();
        assert!((unix_time_ns().unwrap() / 1_000_000_000).abs_diff(guest_seconds) < 5);
        let boot_id = lines.next().unwrap().parse::<Uuid>().unwrap();
        let bytes = lines.flat_map(str::split_whitespace).collect::<Vec<_>>();
        assert_eq!(bytes.len(), 32);
        (boot_id, bytes.join(""))
    };
    let (first_boot, first_bytes) = identity_and_entropy(first);
    let (second_boot, second_bytes) = identity_and_entropy(second);
    assert_ne!(first_boot, second_boot);
    assert_ne!(first_bytes, second_bytes);
    assert_ne!(
        vmm.machine(first).unwrap().record.network.path(),
        vmm.machine(second).unwrap().record.network.path()
    );
    exec(&vmm, first, "printf first > /root/first-clone");
    exec(
        &vmm,
        second,
        "test ! -e /root/first-clone; printf second > /root/second-clone",
    );
    assert!(!slot.cache.lock().unwrap().can_refill(2, 2, 2));
    assert!(matches!(
        vmm.start_warm(
            Uuid::new_v4(),
            &profile.id,
            &[],
            &config,
            CreateCheck::default()
        ),
        Err(VmmError::HostCapacity {
            resource: WARM_PROFILE_SLOTS,
            limit: 2,
            current: 2
        })
    ));
    assert_eq!(fs::read_dir(&jails).unwrap().count(), 2);
    vmm.delete(first).unwrap();

    wait_for(|| slot.cache.lock().unwrap().pool.len() == 1);
    let replacement_host = slot.cache.lock().unwrap().pool[0];
    assert!(!initial.contains(&replacement_host));
    let replacement = start(&vmm, &profile, &config);
    assert_eq!(
        vmm.machine(replacement).unwrap().record.id,
        replacement_host
    );
    assert_ne!(
        identity_and_entropy(second),
        identity_and_entropy(replacement)
    );
    exec(
        &vmm,
        replacement,
        "test ! -e /root/first-clone && test ! -e /root/second-clone",
    );
    vmm.delete(second).unwrap();
    wait_for(|| slot.cache.lock().unwrap().pool.len() == 1);
    vmm.shutdown_warm_pool().unwrap();
    assert_eq!(fs::read_dir(&jails).unwrap().count(), 1);
    assert_eq!(vmm.inventory().unwrap(), vec![replacement]);
    vmm.delete(replacement).unwrap();
    assert!(vmm.inventory().unwrap().is_empty());
}
