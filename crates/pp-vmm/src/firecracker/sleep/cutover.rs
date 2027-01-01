use super::*;
use std::collections::BTreeMap;

#[derive(Serialize)]
struct Sleeper {
    sandbox_id: Uuid,
    lease: VmLease,
    disk_mib: u64,
    checkpoint_expires_at_ms: u64,
    boot_id: Uuid,
    guest_protocol: u32,
    verify_bytes: u64,
    // Keep proofs opaque to the executor. It compares them without interpreting
    // node file formats, inode stamps, or the checkpoint digest.
    evidence: serde_json::Value,
}

#[derive(Deserialize)]
struct HeldSleeper {
    sandbox_id: Uuid,
}

pub(super) fn held_cohort() -> io::Result<HashMap<Uuid, Uuid>> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Hold {
        Sleepers {
            sleepers: HashMap<Uuid, HeldSleeper>,
        },
        Retained(String),
    }

    let path = Path::new(crate::RETAINED_CUTOVER_FILE);
    let hold = match fs::symlink_metadata(path) {
        Ok(metadata)
            if metadata.is_file() && metadata.uid() == 0 && metadata.mode() & 0o022 == 0 =>
        {
            read_json(path)?
        }
        Ok(_) => return Err(io::Error::other("unsafe retained cutover hold")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let Some(extra) = std::env::var_os("PP_ADDITIONAL_RETAINED_CUTOVER_HOLD") else {
                return Ok(HashMap::new());
            };
            let Ok(hold) = read_json(Path::new(&extra)) else {
                return Ok(HashMap::new());
            };
            hold
        }
        Err(error) => return Err(error),
    };
    match hold {
        Hold::Sleepers { sleepers } => Ok(sleepers
            .into_iter()
            .map(|(instance, sleeper)| (instance, sleeper.sandbox_id))
            .collect()),
        Hold::Retained(operation) if !operation.is_empty() => Ok(HashMap::new()),
        Hold::Retained(_) => Err(io::Error::other("invalid retained cutover hold")),
    }
}

/// Read the current sleeper cohort and validate an unspent checkpoint without
/// the node mutating, normalizing, or waking any jail.
pub(in crate::firecracker) fn verify(
    sandbox_dir: &Path,
    firecracker: &Path,
    verify_data: bool,
    rollback: bool,
    isolated: Option<(Uuid, Uuid)>,
) -> io::Result<String> {
    let firecracker = firecracker.canonicalize()?;
    let name = firecracker
        .file_name()
        .ok_or_else(|| io::Error::other("invalid Firecracker path"))?;
    let instances = sandbox_dir.join("jails").join(name);
    let check = CheckpointCheck {
        cgroups: host::cgroup_root(),
        boot: crate::machine_boot_id()?,
        metadata: SnapshotMetadata {
            format_version: SNAPSHOT_FORMAT_VERSION.into(),
            vmm: "firecracker".into(),
            vmm_version: FIRECRACKER_VERSION.into(),
            cpu_model: if rollback {
                String::new()
            } else {
                host_cpu_model()?
            },
        },
        firecracker,
        verify_data,
        rollback,
        verified_bases: rootfs::VerifiedBases::default(),
    };
    let mut sleepers = BTreeMap::new();
    if let Some((physical, sandbox)) = isolated {
        let original = instances.join(physical.to_string());
        let path = instances.join(format!("{sandbox}.held-recovery"));
        // Reader setup and host inspection failures do not establish checkpoint damage.
        if !fs::symlink_metadata(&path)?.is_dir() {
            return Err(io::Error::other("invalid set-aside checkpoint directory"));
        }
        if survivor_populated(&check.cgroups, physical)? {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "sleep transition in progress",
            ));
        }
        let result = (|| {
            let journal = read_journal(&path)
                .map_err(|error| named_checkpoint_error("sleep.json", error))?
                .ok_or_else(|| io::Error::other("missing sleep.json"))?;
            if journal.id != sandbox {
                return Err(io::Error::other(
                    "sleep journal belongs to a different sandbox",
                ));
            }
            check.sleeper(&path, physical, &journal, Some(&original))
        })();
        let (_, proof) = result.map_err(|error| {
            let error = checkpoint_error(sandbox, error);
            if is_storage_error(&error)
                || matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Unsupported
                )
            {
                error
            } else {
                io::Error::other(IsolatedCheckpointDamage(error))
            }
        })?;
        sleepers.insert(physical, proof);
        return serde_json::to_string(&sleepers).map_err(io::Error::other);
    }
    let mut identities = HashSet::new();
    let mut slots = HashSet::new();

    for entry in fs::read_dir(&instances)? {
        let entry = entry?;
        let path = entry.path();
        let filename = entry.file_name();
        if filename.to_string_lossy().ends_with(".held-recovery") {
            continue;
        }
        if filename.to_string_lossy().ends_with(".deleting") {
            check_deleting_jail(&path)?;
            continue;
        }
        if filename.to_string_lossy().contains(".quarantined-") {
            if read_journal(&path)?.is_some_and(|journal| journal.phase != Phase::Awake) {
                return Err(io::Error::other(format!(
                    "unresolved sleep checkpoint in {}; see the isolated-jail recovery steps in docs/sleep-wake.md",
                    path.display()
                )));
            }
            continue;
        }
        let Some(physical) = filename.to_str().and_then(|name| name.parse::<Uuid>().ok()) else {
            continue;
        };
        let Some(journal) = read_journal(&path).map_err(|error| {
            checkpoint_error(physical, named_checkpoint_error("sleep.json", error))
        })?
        else {
            continue;
        };
        if journal.phase == Phase::Awake {
            continue;
        }
        let (record, sleeper) = check
            .sleeper(&path, physical, &journal, None)
            .map_err(|error| checkpoint_error(journal.id, error))?;
        if !identities.insert(sleeper.sandbox_id) || !slots.insert(record.slot) {
            return Err(io::Error::other(format!(
                "duplicate sleeping sandbox {}",
                journal.id
            )));
        }
        sleepers.insert(physical, sleeper);
    }
    serde_json::to_string(&sleepers).map_err(io::Error::other)
}

fn check_deleting_jail(path: &Path) -> io::Result<()> {
    let journal = path.join(JOURNAL);
    match fs::symlink_metadata(&journal) {
        Ok(metadata) if metadata.is_file() => {
            // Startup retries deletion of tombstones without reattaching them.
            // An awake marker contains no sleeping checkpoint to recover.
            let data = match fs::read(&journal) {
                Ok(data) => data,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(error) => return Err(error),
            };
            if serde_json::from_slice::<serde_json::Value>(&data).is_ok_and(|value| {
                value.get("phase").and_then(serde_json::Value::as_str) == Some("awake")
            }) {
                return Ok(());
            }
        }
        Ok(_) => {}
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(());
        }
        Err(error) => return Err(error),
    }
    Err(io::Error::new(
        io::ErrorKind::WouldBlock,
        format!("sleeping jail removal in progress: {}", path.display()),
    ))
}

#[derive(Debug, thiserror::Error)]
#[error(transparent)]
struct IsolatedCheckpointDamage(io::Error);

pub(in crate::firecracker) fn is_isolated_checkpoint_damage(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|source| source.is::<IsolatedCheckpointDamage>())
}

fn checkpoint_error(id: Uuid, error: io::Error) -> io::Error {
    named_checkpoint_error(id, error)
}

fn named_checkpoint_error(name: impl std::fmt::Display, error: io::Error) -> io::Error {
    let kind = if is_storage_error(&error) {
        io::ErrorKind::TimedOut
    } else {
        error.kind()
    };
    io::Error::new(kind, format!("{name}: {error}"))
}

/// A missing checkpoint component or invalid record needs investigation.
/// Device and transport read failures can be retried with the hold in place.
pub(in crate::firecracker) fn is_storage_error(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::TimedOut
        || error.raw_os_error().is_some_and(|errno| {
            !matches!(
                errno,
                libc::ENOENT | libc::ENOTDIR | libc::EISDIR | libc::ELOOP
            )
        })
}

struct CheckpointCheck {
    cgroups: PathBuf,
    boot: Uuid,
    metadata: SnapshotMetadata,
    firecracker: PathBuf,
    verify_data: bool,
    rollback: bool,
    verified_bases: rootfs::VerifiedBases,
}

impl CheckpointCheck {
    fn sleeper(
        &self,
        path: &Path,
        physical: Uuid,
        journal: &Journal,
        original: Option<&Path>,
    ) -> io::Result<(MachineRecord, Sleeper)> {
        if matches!(
            journal.phase,
            Phase::Capturing | Phase::AbortingCapture | Phase::Loading | Phase::Waking
        ) || (original.is_none() && survivor_populated(&self.cgroups, physical)?)
        {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "sleep transition in progress",
            ));
        }
        if journal.phase != Phase::Asleep || journal.id.is_nil() {
            return Err(io::Error::other("checkpoint is failed or has no owner"));
        }
        let mut record: MachineRecord = read_json(&path.join("vm.json"))
            .map_err(|error| named_checkpoint_error("vm.json", error))?;
        if let Some(original) = original {
            if record.root != original.join("root") {
                return Err(io::Error::other(
                    "VM root is unrelated to the held instance",
                ));
            }
            record.root = path.join("root");
        }
        validate_machine_record(path, physical, &record)?;
        if record.owner != Some(MachineOwner::Sandbox(journal.id)) {
            return Err(io::Error::other("checkpoint and VM owners differ"));
        }
        let reserved_mib = disk_mib(&record.config.resources);
        let lease = journal
            .lease
            .ok_or_else(|| io::Error::other("missing hosted lease"))?;
        let rebooted = self.rollback && journal.compatibility.boot_id != self.boot;
        let boot = if rebooted {
            journal.compatibility.boot_id
        } else {
            self.boot
        };
        let marker = retained::held_sleep_lease(path, boot)
            .map_err(|error| named_checkpoint_error("retain.json", error))?;
        if marker.is_some_and(|(id, record, _, disk)| {
            id == journal.id && disk == reserved_mib && record.revision != lease.lease.revision
        }) {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "hosted lease update in progress",
            ));
        }
        if marker != Some((journal.id, lease.lease, lease.boot_ms, reserved_mib))
            || lease.window.deadline(lease.lease) != Some(lease.boot_ms)
        {
            return Err(io::Error::other("checkpoint and lease marker disagree"));
        }
        let disk_only = journal.disk_only();
        if !rebooted && !disk_only {
            let cpu_model = if self.rollback {
                host_cpu_model()
            } else {
                Ok(self.metadata.cpu_model.clone())
            };
            require_cutover_format(&journal.compatibility, record.config.image.agent_protocol)?;
            let compatibility = cpu_model.and_then(|cpu_model| {
                Compatibility::current(
                    boot,
                    &SnapshotMetadata {
                        cpu_model,
                        ..self.metadata.clone()
                    },
                    &self.firecracker,
                    &record.root,
                    journal.compatibility.checkpoint_format,
                    record.config.image.agent_protocol,
                )
            });
            let compatibility = compatibility.map_err(|error| {
                if original.is_some() && !is_storage_error(&error) {
                    io::Error::new(io::ErrorKind::Unsupported, error)
                } else {
                    error
                }
            })?;
            if journal.compatibility != compatibility {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "checkpoint reader, Firecracker, CPU, boot or guest kernel differs",
                ));
            }
        }
        if !fs::symlink_metadata(&record.root)?.is_dir() {
            return Err(io::Error::other("invalid checkpoint root directory"));
        }
        let removed = journal.files_removed();
        let disk = (!removed)
            .then(|| rootfs::verify_writable_disk(&record.root, &record.config, record.uid))
            .transpose()
            .map_err(|error| named_checkpoint_error("writable disk", error))?;
        // Keep the cutover estimate conservative, including for sparse files.
        let mut verify_bytes = journal.memory_bytes.saturating_add(journal.state_bytes);
        let mut directory_paths = vec![
            (path.join(JOURNAL), true),
            (path.join("vm.json"), true),
            (path.join("retain.json"), true),
        ];
        directory_paths.extend(disk.map(|disk| (disk, true)));
        if rebooted || disk_only || removed {
            // The old image cannot resume, or there is none here. Keep the journal
            // and its boot ID. Verify the writable disk, if it is here, and its owner.
            let files = directory_paths
                .iter()
                .map(|(file, private)| file_evidence(file, *private))
                .collect::<io::Result<_>>()?;
            let proof = checkpoint_evidence(journal, lease.lease, &record, 0, files);
            return Ok((record, proof));
        }
        directory_paths.extend([
            (record.root.join(KERNEL), false),
            (record.root.join(SLEEP_MEMORY), true),
            (record.root.join(SLEEP_VMSTATE), true),
        ]);
        if let Some(digest) = &record.config.image.rootfs_sha256 {
            let lower = record.root.join(rootfs::base_name(digest)?);
            let meta = fs::symlink_metadata(&lower)?;
            if !meta.is_file() || meta.uid() != 0 || meta.mode() & 0o7777 != 0o444 {
                return Err(io::Error::other("invalid checkpoint base image"));
            }
            verify_bytes = verify_bytes.saturating_add(meta.len());
            if self.verify_data {
                self.verified_bases
                    .open(&lower, digest, CreateCheck::default())?;
            }
            directory_paths.push((lower, false));
        }
        let observe_files = || -> io::Result<Vec<_>> {
            directory_paths
                .iter()
                .map(|(file, private)| file_evidence(file, *private))
                .collect()
        };
        let files = observe_files()?;
        if self.verify_data
            && (!check_snapshot_files(&record.root, record.uid, journal, &Mutex::new(None))?
                || files != observe_files()?)
        {
            return Err(io::Error::other("checkpoint files could not be verified"));
        }
        let sleeper = checkpoint_evidence(journal, lease.lease, &record, verify_bytes, files);
        Ok((record, sleeper))
    }
}

fn checkpoint_evidence(
    journal: &Journal,
    lease: VmLease,
    record: &MachineRecord,
    verify_bytes: u64,
    files: Vec<(FileStamp, Option<(i64, i64)>)>,
) -> Sleeper {
    Sleeper {
        sandbox_id: journal.id,
        lease,
        disk_mib: rootfs::writable_bytes(&record.config) / host::MIB,
        checkpoint_expires_at_ms: journal.asleep_until_ms,
        boot_id: journal.compatibility.boot_id,
        guest_protocol: record.config.image.agent_protocol,
        verify_bytes,
        evidence: serde_json::json!({"files": files}),
    }
}

// Kernel and base-image hardlinks are shared with other jails. Adding or
// removing a link changes ctime without modifying the checkpoint's asset.
fn file_evidence(file: &Path, private: bool) -> io::Result<(FileStamp, Option<(i64, i64)>)> {
    let meta = fs::symlink_metadata(file)?;
    if !meta.is_file() {
        return Err(io::Error::other(format!(
            "invalid checkpoint file {}",
            file.display()
        )));
    }
    Ok((
        FileStamp::read(file)?,
        private.then_some((meta.ctime(), meta.ctime_nsec())),
    ))
}

fn require_cutover_format(compatibility: &Compatibility, guest_protocol: u32) -> io::Result<()> {
    if compatibility.checkpoint_format.is_none() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "held cutover requires a versioned sleep checkpoint",
        ));
    }
    require_wake_format(compatibility, guest_protocol)
        .map_err(|error| io::Error::new(io::ErrorKind::Unsupported, error))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Write, num::NonZeroU32};

    #[test]
    fn deleting_jail_checkpoint_guards_match_executor() {
        #[derive(Deserialize)]
        struct Case {
            name: String,
            journal: Option<String>,
            blocked: bool,
        }

        let cases: Vec<Case> = serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../install/sleep-deleting-jail-fixtures.json"
        )))
        .unwrap();
        for case in cases {
            let root = tempfile::tempdir().unwrap();
            let firecracker = root.path().join("firecracker");
            fs::File::create(&firecracker).unwrap();
            let instances = root.path().join("jails/firecracker");
            let jail = instances.join("00000000-0000-4000-8000-000000000001.deleting");
            fs::create_dir_all(&jail).unwrap();
            let marker = jail.join(JOURNAL);
            if let Some(journal) = case.journal {
                if case.name == "symlink to awake" {
                    let source = root.path().join("journal");
                    fs::write(&source, journal).unwrap();
                    std::os::unix::fs::symlink(source, marker).unwrap();
                } else {
                    fs::write(marker, journal).unwrap();
                }
            }
            let result = verify(root.path(), &firecracker, false, true, None);
            if case.blocked {
                let error = result.expect_err(&case.name);
                assert_eq!(error.kind(), io::ErrorKind::WouldBlock, "{}", case.name);
            } else {
                assert_eq!(result.unwrap(), "{}", "{}", case.name);
            }
            assert!(jail.exists());
            assert!(
                crate::firecracker::vm_entries(&instances)
                    .unwrap()
                    .is_empty()
            );
            crate::firecracker::cleanup_deleted_jails(&instances).unwrap();
            assert!(!jail.exists());
        }
    }

    fn fixture_record(physical: Uuid, sandbox: Uuid, directory: &Path) -> MachineRecord {
        let profile = pp_profile::built_in_profiles().unwrap().remove(0);
        let mut config = MachineConfig {
            placement: None,
            image: crate::FakeVmm::default()
                .prepare_image(&profile.guest)
                .unwrap(),
            resources: profile.resources,
            max_per_node: None,
            egress: profile.egress,
            readiness: profile.readiness,
        };
        config.image.agent_protocol = 4;
        config.image.rootfs_sha256 = Some("a".repeat(64));
        config.resources.disk_mb = NonZeroU32::new(16).unwrap();
        MachineRecord {
            id: physical,
            slot: 0,
            uid: UID_BASE,
            root: directory.join("root"),
            network: Network::new(physical, 0),
            config,
            swap_mib: 0,
            numa_node: None,
            disk_rate_limit: None,
            reserved_disk_mib: 0,
            owner: Some(MachineOwner::Sandbox(sandbox)),
            warm_profile: None,
            clone_initialized: None,
        }
    }

    #[test]
    #[ignore = "requires a root-owned jail, for example in `unshare -r`"]
    fn a_sleeper_whose_files_are_in_the_storage_needs_none_here() {
        let temp = tempfile::tempdir().unwrap();
        let (physical, sandbox) = (Uuid::new_v4(), Uuid::new_v4());
        let jail = temp.path().join(physical.to_string());
        let record = fixture_record(physical, sandbox, &jail);
        fs::create_dir_all(&record.root).unwrap();
        fs::write(record.root.join(KERNEL), b"kernel").unwrap();
        let firecracker = temp.path().join("firecracker");
        fs::write(&firecracker, b"firecracker").unwrap();
        write_json(&jail.join("vm.json"), &record).unwrap();
        let check = CheckpointCheck {
            cgroups: temp.path().join("cgroups"),
            boot: crate::machine_boot_id().unwrap(),
            metadata: SnapshotMetadata {
                format_version: SNAPSHOT_FORMAT_VERSION.into(),
                vmm: "firecracker".into(),
                vmm_version: FIRECRACKER_VERSION.into(),
                cpu_model: host_cpu_model().unwrap(),
            },
            firecracker,
            verify_data: true,
            rollback: false,
            verified_bases: rootfs::VerifiedBases::default(),
        };
        let window = leases::LeaseWindow::new(3600).unwrap();
        let lease = VmLease {
            revision: 2,
            expires_at_ms: window.wall_ms + 3_600_000,
        };
        let boot_ms = window.deadline(lease).unwrap();
        let mark = json!({
            "sandbox_id": sandbox, "disk_mib": disk_mib(&record.config.resources),
            "lease": lease, "boot_deadline": {"boot_id": check.boot, "expires_at_ms": boot_ms}
        });
        write_json(&jail.join("retain.json"), &mark).unwrap();
        let mut journal: Journal = serde_json::from_str(include_str!("format-1.json")).unwrap();
        journal.id = sandbox;
        journal.compatibility = Compatibility::current(
            check.boot,
            &check.metadata,
            &check.firecracker,
            &record.root,
            Some(DENSE_CHECKPOINT_FORMAT),
            record.config.image.agent_protocol,
        )
        .unwrap();
        journal.lease = Some(SleepLease {
            lease,
            window,
            boot_ms,
        });
        for (stage, passes) in [
            (crate::AwayStage::Leaving, false),
            (crate::AwayStage::Away, false),
            (crate::AwayStage::Removed, true),
        ] {
            journal.away = Some(crate::SleepAway {
                copy: Uuid::new_v4(),
                host_id: "host-1".into(),
                generation: 3.try_into().unwrap(),
                record_sha256: "1".repeat(64),
                claim: Uuid::new_v4(),
                stage,
            });
            journal.save(&jail).unwrap();
            match check.sleeper(&jail, physical, &journal, None) {
                Ok((_, sleeper)) => {
                    assert!(passes);
                    assert_eq!(sleeper.sandbox_id, sandbox);
                    assert_eq!(sleeper.verify_bytes, 0);
                }
                Err(error) => {
                    assert!(!passes, "{error}");
                    assert!(error.to_string().contains("writable disk"), "{error}");
                }
            }
        }
    }

    #[test]
    fn format_one_keeps_its_evidence_and_new_formats_refuse_wake() {
        let journal: Journal = serde_json::from_str(include_str!("format-1.json")).unwrap();
        let lease = journal.lease.unwrap();
        assert_eq!(lease.window.deadline(lease.lease), Some(61000));
        assert_eq!(journal.phase, Phase::Asleep);
        assert_eq!(journal.memory_bytes, 1024);
        assert_eq!(journal.state_bytes, 64);
        assert_eq!(journal.compatibility.checkpoint_format, Some(1));
        assert_eq!(journal.compatibility.guest_protocol, Some(4));
        assert!(require_wake_format(&journal.compatibility, 4).is_ok());
        let mut future = journal.compatibility.clone();
        future.checkpoint_format = Some(super::super::super::SLEEP_CHECKPOINT_FORMAT + 1);
        assert!(matches!(
            require_wake_format(&future, 4),
            Err(VmmError::SleepCheckpointIncompatible)
        ));
        assert!(matches!(
            require_wake_format(&journal.compatibility, 5),
            Err(VmmError::SleepCheckpointIncompatible)
        ));

        assert!(require_cutover_format(&journal.compatibility, 4).is_ok());
        assert!(require_cutover_format(&future, 4).is_err());
        let mut unversioned = journal.compatibility.clone();
        unversioned.checkpoint_format = None;
        assert!(require_wake_format(&unversioned, 4).is_ok());
        assert_eq!(
            require_cutover_format(&unversioned, 4).unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );

        let record = fixture_record(Uuid::nil(), journal.id, Path::new("/fixture"));
        let evidence = checkpoint_evidence(&journal, lease.lease, &record, 1088, vec![]);
        assert_eq!(
            serde_json::to_value(evidence).unwrap(),
            json!({
                "sandbox_id": "00000000-0000-4000-8000-000000000001",
                "lease": {"revision": 2, "expires_at_ms": 160000},
                "disk_mib": 16,
                "checkpoint_expires_at_ms": 170000,
                "boot_id": "00000000-0000-4000-8000-000000000002",
                "guest_protocol": 4,
                "verify_bytes": 1088,
                "evidence": {"files": []}
            })
        );
    }

    #[test]
    #[ignore = "root fixture driven by install/test_host_ops.py"]
    fn executor_fixture() {
        use sha2::{Digest, Sha256};

        assert_eq!(unsafe { libc::geteuid() }, 0);
        let sandbox_dir = PathBuf::from(std::env::var_os("PP_SLEEP_FIXTURE_DIR").unwrap());
        let binary = PathBuf::from(std::env::var_os("PP_SLEEP_FIXTURE_FIRECRACKER").unwrap());
        let instances = sandbox_dir.join("jails").join(binary.file_name().unwrap());
        let sandbox: Uuid = std::env::var("PP_SLEEP_FIXTURE_ID")
            .unwrap()
            .parse()
            .unwrap();
        let boot = crate::machine_boot_id().unwrap();
        if std::env::var_os("PP_ADDITIONAL_RETAINED_CUTOVER_HOLD").is_some() {
            assert!(crate::retained_cutover_held());
            let recovered =
                super::super::recover(&instances, &host::cgroup_root(), boot, &HashSet::new())
                    .unwrap();
            assert_eq!(recovered.len(), 1);
            assert_eq!(recovered[0].1.id, sandbox);
            assert_eq!(recovered[0].1.phase, Phase::Asleep);
            assert_eq!(
                recovered[0].1.compatibility.boot_id != boot,
                std::env::var_os("PP_SLEEP_FIXTURE_REBOOTED").is_some()
            );
            return;
        }

        let physical = Uuid::new_v4();
        let jail = instances.join(physical.to_string());
        let mut record = fixture_record(physical, sandbox, &jail);
        fs::create_dir_all(&record.root).unwrap();
        let base_bytes = b"base image";
        let digest = format!("{:x}", Sha256::digest(base_bytes));
        let base = record.root.join(rootfs::base_name(&digest).unwrap());
        fs::write(&base, base_bytes).unwrap();
        fs::set_permissions(&base, fs::Permissions::from_mode(0o444)).unwrap();
        record.config.image.rootfs_sha256 = Some(digest);

        let owned_file = |name, bytes: &[u8]| {
            let file = File::create(record.root.join(name)).unwrap();
            file.set_permissions(fs::Permissions::from_mode(0o600))
                .unwrap();
            fchown(&file, Some(record.uid), Some(record.uid)).unwrap();
            (&file).write_all(bytes).unwrap();
            file
        };
        owned_file(rootfs::UPPER, b"writable disk")
            .set_len(rootfs::writable_bytes(&record.config))
            .unwrap();
        let memory = b"memory fixture";
        let state = b"state fixture";
        owned_file(SLEEP_MEMORY, memory);
        owned_file(SLEEP_VMSTATE, state);
        fs::write(record.root.join(KERNEL), b"kernel").unwrap();
        write_json(&jail.join("vm.json"), &record).unwrap();

        let window = leases::LeaseWindow::new(3600).unwrap();
        let lease = VmLease {
            revision: 2,
            expires_at_ms: window.wall_ms + 3_600_000,
        };
        let boot_ms = window.deadline(lease).unwrap();
        let mark = json!({
            "sandbox_id": sandbox, "disk_mib": disk_mib(&record.config.resources),
            "lease": lease, "boot_deadline": {"boot_id": boot, "expires_at_ms": boot_ms}
        });
        write_json(&jail.join("retain.json"), &mark).unwrap();
        let compatibility = Compatibility::current(
            boot,
            &SnapshotMetadata {
                format_version: SNAPSHOT_FORMAT_VERSION.into(),
                vmm: "firecracker".into(),
                vmm_version: FIRECRACKER_VERSION.into(),
                cpu_model: host_cpu_model().unwrap(),
            },
            &binary,
            &record.root,
            Some(DENSE_CHECKPOINT_FORMAT),
            record.config.image.agent_protocol,
        )
        .unwrap();
        Journal {
            id: sandbox,
            phase: Phase::Asleep,
            compatibility,
            memory_bytes: memory.len() as u64,
            stored_memory_bytes: None,
            pause_ms: 0,
            mapped_mib: 0,
            original_disk_mib: None,
            state_bytes: state.len() as u64,
            boot: 1,
            asleep_until_ms: lease.expires_at_ms,
            parked_at_ms: Some(window.wall_ms),
            digests: Some(snapshot_digests(&record.root, false).unwrap()),
            lease: Some(SleepLease {
                lease,
                window,
                boot_ms,
            }),
            cold_attempts: 0,
            retry_cold_at_ms: 0,
            resume_checkpoint: false,
            guest_wake_attempts: 0,
            cold_boot: None,
            on_wake: None,
            memory_dropped: false,
            away: None,
        }
        .save(&jail)
        .unwrap();
    }

    #[test]
    #[ignore = "requires a root-owned sleep journal"]
    fn wake_rejects_a_future_format_even_with_memory_loss_allowed() {
        assert_eq!(unsafe { libc::geteuid() }, 0);
        let temp = tempfile::tempdir().unwrap();
        let node = retained::hold_tests::fixture_driver(temp.path());
        let mut journal: Journal = serde_json::from_str(include_str!("format-1.json")).unwrap();
        journal.compatibility.checkpoint_format =
            Some(super::super::super::SLEEP_CHECKPOINT_FORMAT + 1);
        journal.compatibility.boot_id = node.boot_id;
        journal.lease = None;
        let id = journal.id;
        let physical = Uuid::new_v4();
        let directory = node.instances().join(physical.to_string());
        let record = fixture_record(physical, id, &directory);
        fs::create_dir_all(&record.root).unwrap();
        journal.save(&directory).unwrap();
        node.load_sleepers(vec![(record, journal)]).unwrap();
        assert!(matches!(
            node.wake(id, true),
            Err(VmmError::SleepCheckpointIncompatible)
        ));
        assert_eq!(
            read_journal(&directory).unwrap().unwrap().phase,
            Phase::Asleep
        );
    }

    #[test]
    #[ignore = "requires a root-owned sleeper recovery record"]
    fn quarantined_sleeper_does_not_report_missing_or_release_its_disk() {
        assert_eq!(unsafe { libc::geteuid() }, 0);
        let temp = tempfile::tempdir().unwrap();
        let node = retained::hold_tests::fixture_driver(temp.path());
        let id = Uuid::new_v4();
        let directory = node.instances().join(format!("{id}.held-recovery"));
        fs::create_dir_all(&directory).unwrap();
        let lease = VmLease {
            revision: 2,
            expires_at_ms: crate::unix_millis().unwrap() + 60_000,
        };
        write_json(
            &directory.join("held-recovery.json"),
            &json!({"sandbox_id": id, "lease": lease}),
        )
        .unwrap();
        assert_eq!(
            node.hosted_lease_status(id).unwrap(),
            LeaseStatus::Quarantined { expired: false }
        );
        assert!(!node.confirm_hosted_disk_missing(id).unwrap());
        assert!(!node.release_hosted_disk(id).unwrap());
        assert!(node.delete(id).is_err());
        let expired = VmLease {
            revision: 2,
            expires_at_ms: 1,
        };
        write_json(
            &directory.join("held-recovery.json"),
            &json!({"sandbox_id": id, "lease": expired}),
        )
        .unwrap();
        assert_eq!(
            node.hosted_lease_status(id).unwrap(),
            LeaseStatus::Quarantined { expired: true }
        );
        assert!(directory.is_dir());
    }

    #[test]
    fn os_read_failure_from_the_sleep_journal_is_retryable() {
        let io = io::Error::from_raw_os_error(libc::EIO);
        let error = decode_journal(Err(io)).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EIO));
        assert!(is_storage_error(&error));
        let damaged = decode_journal(Ok(b"corrupt journal".to_vec())).unwrap_err();
        assert!(!is_storage_error(&damaged));
    }

    #[test]
    fn shared_checkpoint_assets_tolerate_new_hardlinks() {
        let temp = tempfile::tempdir().unwrap();
        let kernel = temp.path().join("kernel");
        fs::write(&kernel, b"kernel").unwrap();
        let before = file_evidence(&kernel, false).unwrap();
        std::thread::sleep(Duration::from_millis(10));
        fs::hard_link(&kernel, temp.path().join("other-jail-kernel")).unwrap();
        assert_eq!(file_evidence(&kernel, false).unwrap(), before);
        fs::write(&kernel, b"new kernel contents").unwrap();
        assert_ne!(file_evidence(&kernel, false).unwrap(), before);
    }
}
