use super::*;
use std::collections::BTreeMap;

#[derive(Serialize)]
struct Sleeper {
    sandbox_id: Uuid,
    lease: VmLease,
    disk_mib: u64,
    checkpoint_expires_at_ms: u64,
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
            cpu_model: host_cpu_model()?,
        },
        firecracker,
        verify_data,
        verified_bases: rootfs::VerifiedBases::default(),
    };
    let mut sleepers = BTreeMap::new();
    let mut identities = HashSet::new();
    let mut slots = HashSet::new();

    for entry in fs::read_dir(&instances)? {
        let entry = entry?;
        let path = entry.path();
        let filename = entry.file_name();
        if filename.to_string_lossy().contains(".quarantined-")
            || filename.to_string_lossy().ends_with(".deleting")
        {
            if read_journal(&path)?.is_some_and(|journal| journal.phase != Phase::Awake) {
                return Err(io::Error::other(format!(
                    "unresolved sleep checkpoint in {}",
                    path.display()
                )));
            }
            continue;
        }
        let Some(physical) = filename.to_str().and_then(|name| name.parse::<Uuid>().ok()) else {
            continue;
        };
        let Some(journal) = read_journal(&path)? else {
            continue;
        };
        if journal.phase == Phase::Awake {
            continue;
        }
        let (record, sleeper) = check
            .sleeper(&path, physical, &journal)
            .map_err(|error| io::Error::other(format!("sandbox {}: {error}", journal.id)))?;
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

struct CheckpointCheck {
    cgroups: PathBuf,
    boot: Uuid,
    metadata: SnapshotMetadata,
    firecracker: PathBuf,
    verify_data: bool,
    verified_bases: rootfs::VerifiedBases,
}

impl CheckpointCheck {
    fn sleeper(
        &self,
        path: &Path,
        physical: Uuid,
        journal: &Journal,
    ) -> io::Result<(MachineRecord, Sleeper)> {
        if journal.phase != Phase::Asleep
            || journal.id.is_nil()
            || survivor_populated(&self.cgroups, physical)?
        {
            return Err(io::Error::other(
                "checkpoint is uncommitted, failed, or has a live process",
            ));
        }
        let record: MachineRecord = read_json(&path.join("vm.json"))?;
        validate_machine_record(path, physical, &record)?;
        if record.owner != Some(MachineOwner::Sandbox(journal.id)) {
            return Err(io::Error::other("checkpoint and VM owners differ"));
        }
        let disk_mib = disk_mib(&record.config.resources);
        let lease = journal
            .lease
            .ok_or_else(|| io::Error::other("missing hosted lease"))?;
        if retained::held_sleep_lease(path, self.boot)?
            != Some((journal.id, lease.lease, lease.boot_ms, disk_mib))
            || lease.window.deadline(lease.lease) != Some(lease.boot_ms)
        {
            return Err(io::Error::other("checkpoint and lease marker disagree"));
        }
        if journal.compatibility
            != Compatibility::current(
                self.boot,
                &self.metadata,
                &self.firecracker,
                &record.root,
                false,
            )?
        {
            return Err(io::Error::other(
                "checkpoint reader, Firecracker, CPU, boot or guest kernel differs",
            ));
        }
        if !fs::symlink_metadata(&record.root)?.is_dir() {
            return Err(io::Error::other("invalid checkpoint root directory"));
        }
        let disk = record.root.join(rootfs::writable_drive(
            record.config.image.rootfs_sha256.is_some(),
        ));
        let disk_stat = fs::symlink_metadata(&disk)?;
        if !disk_stat.is_file()
            || disk_stat.uid() != record.uid
            || disk_stat.len() != disk_mib * 1024 * 1024
        {
            return Err(io::Error::other("invalid checkpoint writable disk"));
        }
        let mut directory_paths = vec![
            path.join(JOURNAL),
            path.join("vm.json"),
            path.join("retain.json"),
            disk,
            record.root.join(KERNEL),
            record.root.join(SLEEP_MEMORY),
            record.root.join(SLEEP_VMSTATE),
        ];
        if let Some(digest) = &record.config.image.rootfs_sha256 {
            let lower = record.root.join(rootfs::base_name(digest)?);
            let meta = fs::symlink_metadata(&lower)?;
            if !meta.is_file() || meta.uid() != 0 || meta.mode() & 0o7777 != 0o444 {
                return Err(io::Error::other("invalid checkpoint base image"));
            }
            if self.verify_data {
                self.verified_bases
                    .open(&lower, digest, CreateCheck::default())?;
            }
            directory_paths.push(lower);
        }
        let observe_files = || -> io::Result<Vec<_>> {
            directory_paths
                .iter()
                .map(|file| {
                    let meta = fs::symlink_metadata(file)?;
                    if !meta.is_file() {
                        return Err(io::Error::other(format!(
                            "invalid checkpoint file {}",
                            file.display()
                        )));
                    }
                    Ok((FileStamp::read(file)?, meta.ctime(), meta.ctime_nsec()))
                })
                .collect()
        };
        let files = observe_files()?;
        if self.verify_data
            && (!check_snapshot_files(&record.root, record.uid, journal, &Mutex::new(None))?
                || files != observe_files()?)
        {
            return Err(io::Error::other("checkpoint files could not be verified"));
        }
        let sleeper = Sleeper {
            sandbox_id: journal.id,
            lease: lease.lease,
            disk_mib,
            checkpoint_expires_at_ms: journal.asleep_until_ms,
            evidence: serde_json::json!({"journal": journal, "files": files}),
        };
        Ok((record, sleeper))
    }
}
