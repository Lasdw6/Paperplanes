use super::*;
use crate::{PlacementLease, PlacementPreparation};
use pp_api::SandboxRecordProblem;
use std::os::unix::fs::MetadataExt;

const BAD: Uuid = Uuid::from_u128(1);
const GOOD: Uuid = Uuid::from_u128(2);

fn after_node_crash(test: &str, problem: SandboxRecordProblem) {
    let fixture = Fixture::from_env();
    let ready = fixture.directory.join("record-test-ready");
    if env::var_os("PP_RECORD_TEST_CHILD").is_some() {
        let vmm = fixture.open();
        let (_, config) = profile_and_config(&vmm);
        for id in [BAD, GOOD] {
            vmm.create(id, &config).unwrap();
            vmm.start(id).unwrap();
            exec(&vmm, id, "printf kept > /root/record-test-file; sync");
        }
        // The bad guest stops writing while the test changes its host record.
        vmm.pause(BAD).unwrap();
        fs::write(&ready, b"ready").unwrap();
        loop {
            thread::park();
        }
    }
    let mut child = CrashChild(
        Command::new(env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                test.strip_prefix("pp_vmm::").unwrap(),
            ])
            .env("PP_RECORD_TEST_CHILD", "1")
            .spawn()
            .unwrap(),
    );
    wait_for(|| {
        assert!(child.0.try_wait().unwrap().is_none(), "guest setup exited");
        ready.exists()
    });
    let jail = fixture.jails().join(BAD.to_string());
    let record = jail.join("vm.json");
    let disk = [rootfs::UPPER, rootfs::LEGACY_ROOT]
        .into_iter()
        .map(|name| jail.join("root").join(name))
        .find(|path| path.is_file())
        .unwrap();
    let disk_before = fs::metadata(&disk).unwrap();
    match problem {
        SandboxRecordProblem::UnreadableRecord => {
            fs::write(&record, b"truncated {").unwrap();
            File::open(&record).unwrap().sync_all().unwrap();
        }
        SandboxRecordProblem::MissingRecord => fs::remove_file(&record).unwrap(),
    }
    File::open(&jail).unwrap().sync_all().unwrap();
    child.kill();

    for _ in 0..2 {
        let vmm = fixture.open();
        let issues = vmm.sandbox_record_issues();
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].sandbox_id, BAD);
        assert_eq!(issues[0].problem, problem);
        let disk_mib = disk_before.len().div_ceil(MIB);
        assert_eq!(issues[0].disk_mib, Some(disk_mib));
        assert!(vmm.retained_disk_mib.load(Ordering::Acquire) >= disk_mib);
        assert_eq!(exec(&vmm, GOOD, "cat /root/record-test-file"), "kept");
        let (_, config) = profile_and_config(&vmm);
        assert!(matches!(
            vmm.create(BAD, &config),
            Err(VmmError::AlreadyExists(BAD))
        ));
        assert!(vmm.delete(BAD).is_err());
        assert_eq!(fs::metadata(&disk).unwrap().ino(), disk_before.ino());
        let read = Command::new("debugfs")
            .args([
                "-R",
                if disk.ends_with(rootfs::UPPER) {
                    "cat /upper/root/record-test-file"
                } else {
                    "cat /root/record-test-file"
                },
            ])
            .arg(&disk)
            .output()
            .unwrap();
        assert_eq!(
            read.stdout,
            b"kept",
            "{}",
            String::from_utf8_lossy(&read.stderr)
        );
        match problem {
            SandboxRecordProblem::UnreadableRecord => {
                assert_eq!(fs::read(&record).unwrap(), b"truncated {")
            }
            SandboxRecordProblem::MissingRecord => assert!(!record.exists()),
        }
    }
    fixture.open().delete(GOOD).unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated XFS fixture"]
fn unreadable_record_does_not_prevent_node_restart() {
    after_node_crash(
        concat!(
            module_path!(),
            "::unreadable_record_does_not_prevent_node_restart"
        ),
        SandboxRecordProblem::UnreadableRecord,
    );
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated XFS fixture"]
fn missing_record_keeps_the_disk_across_node_crashes() {
    after_node_crash(
        concat!(
            module_path!(),
            "::missing_record_keeps_the_disk_across_node_crashes"
        ),
        SandboxRecordProblem::MissingRecord,
    );
}

#[test]
#[ignore = "requires an isolated root-owned XFS fixture"]
fn expired_restore_leaves_no_intent_to_recover() {
    let fixture = Fixture::from_env();
    let vmm = fixture.open();
    let now = crate::unix_millis().unwrap();
    let order = PlacementLease {
        generation: 2,
        boot_id: vmm.boot_id,
        lease: VmLease {
            revision: 2,
            expires_at_ms: now,
        },
        maximum_expires_at_ms: now + 60_000,
    };
    assert!(matches!(
        vmm.prepare_placement(BAD, order, false).unwrap(),
        PlacementPreparation::Stopped
    ));
    assert!(!vmm.placement_path(BAD).exists());
    drop(vmm);

    let vmm = fixture.open();
    let mut retry = order;
    retry.lease.expires_at_ms = now + 60_000;
    assert!(matches!(
        vmm.prepare_placement(BAD, retry, false).unwrap(),
        PlacementPreparation::New
    ));
}
