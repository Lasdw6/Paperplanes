use super::*;
use pp_api::{SandboxRecordIssue, SandboxRecordProblem};

pub(super) const OWNER: &str = "sandbox-id.json";

pub(super) fn scan_jails(instances: &Path, cgroups: &Path) -> io::Result<Vec<SandboxRecordIssue>> {
    let mut issues = Vec::new();
    for (instance_id, jail) in vm_entries(instances)? {
        let record_path = jail.join("vm.json");
        let record = read_record::<MachineRecord>(&record_path).and_then(|record| {
            validate_machine_record(&jail, instance_id, &record)?;
            retained::jail_retention_owner(&jail)?;
            Ok(())
        });
        let Err(error) = record else { continue };
        let disk_mib = disk_charge(&jail);
        let populated = survivor_populated(cgroups, instance_id)?;
        // A crash may leave an empty jail before any data is written.
        if error.kind() == io::ErrorKind::NotFound && disk_mib == Some(0) && !populated {
            continue;
        }
        let sandbox_id = owner(&jail, instance_id)
            .or_else(|| retained::jail_retention_owner(&jail).ok().flatten())
            .unwrap_or(instance_id);
        // Without a record, we cannot verify the VM or safely bring its links
        // back. Stop its cgroup before shared network recovery. Leave the jail
        // in place so a crash at any point leaves the same disk discoverable.
        if populated {
            host::remove_cgroup_at(&cgroups.join(instance_id.to_string()))?;
        }
        issues.push(report(sandbox_id, Some(instance_id), disk_mib, &error));
    }
    Ok(issues)
}

/// The sandbox that a jail names outside its lease record.
pub(super) fn owner(jail: &Path, instance_id: Uuid) -> Option<Uuid> {
    match read_record::<MachineRecord>(&jail.join("vm.json")) {
        Ok(record) if record.id == instance_id => match record.owner {
            Some(MachineOwner::Sandbox(id)) => Some(id),
            _ => None,
        },
        _ => read_record(&jail.join(OWNER)).ok(),
    }
    .filter(|id| !id.is_nil())
}

pub(super) fn read_record<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<T> {
    let stat = fs::symlink_metadata(path)?;
    if !stat.is_file() {
        return Err(io::Error::other("record is not a regular file"));
    }
    read_json(path)
}

/// A missing drive is distinguishable from a drive we cannot inspect. Charge
/// the known logical size of writable drives and allocated checkpoint blocks.
pub(super) fn disk_charge(jail: &Path) -> Option<u64> {
    match fs::symlink_metadata(jail) {
        Ok(stat) if stat.is_dir() => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Some(0),
        _ => return None,
    }
    let root = jail.join("root");
    match fs::symlink_metadata(&root) {
        Ok(stat) if stat.is_dir() => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Some(0),
        _ => return None,
    }
    let mut bytes = 0_u64;
    let mut unknown_size = false;
    for (name, writable) in [
        (rootfs::UPPER, true),
        (rootfs::LEGACY_ROOT, true),
        ("snapshot-memory", false),
        ("snapshot-state", false),
        (sleep::SLEEP_MEMORY, false),
        (sleep::SLEEP_VMSTATE, false),
    ] {
        match fs::symlink_metadata(root.join(name)) {
            Ok(stat) if stat.is_file() => {
                bytes = bytes.saturating_add(if writable {
                    // Even a zero-byte file is a disk that must be kept.
                    stat.len().max(1)
                } else {
                    stat.blocks().saturating_mul(512).max(1)
                });
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            _ => unknown_size = true,
        }
    }
    (!unknown_size || bytes > 0).then_some(bytes.div_ceil(MIB))
}

pub(super) fn report(
    sandbox_id: Uuid,
    instance_id: Option<Uuid>,
    disk_mib: Option<u64>,
    error: &io::Error,
) -> SandboxRecordIssue {
    let problem = if error.kind() == io::ErrorKind::NotFound {
        tracing::error!(sandbox = %sandbox_id, ?instance_id, ?disk_mib, "sandbox record is missing; kept its files");
        SandboxRecordProblem::MissingRecord
    } else {
        tracing::error!(sandbox = %sandbox_id, ?instance_id, ?disk_mib, %error, "sandbox record could not be read; kept its files");
        SandboxRecordProblem::UnreadableRecord
    };
    SandboxRecordIssue {
        sandbox_id,
        instance_id,
        problem,
        disk_mib,
    }
}
