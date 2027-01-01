//! Finds anything on this node that could hold customer data. Known names are
//! listed here, so storage added later blocks retirement until it is listed.
use super::*;
use pp_api::elastic::{BlockReason, Blockers};
use std::collections::BTreeSet;
use std::ffi::OsStr;

/// Shared images, templates and the directories that are checked entry by entry.
const KNOWN_DIRECTORIES: [&str; 6] = [
    "base-images",
    "jails",
    "launch-assets",
    "retained",
    "snapshots",
    "warm-snapshots",
];

/// Reasons with the sandbox or file they were found for. A sandbox seen in two
/// places while it moves still counts once per reason.
#[derive(Default)]
struct Found(BTreeSet<(BlockReason, String)>);

impl Found {
    fn add(&mut self, reason: BlockReason, item: impl ToString) {
        self.0.insert((reason, item.to_string()));
    }

    fn blockers(self) -> Blockers {
        let mut blockers = Blockers::default();
        for (reason, _) in self.0 {
            blockers.add(reason, 1);
        }
        blockers
    }
}

fn is_uuid(name: &str) -> bool {
    name.parse::<Uuid>().is_ok()
}

fn entries(directory: &Path) -> io::Result<Vec<(String, PathBuf)>> {
    fs::read_dir(directory)?
        .map(|entry| {
            let entry = entry?;
            Ok((
                entry.file_name().to_string_lossy().into_owned(),
                entry.path(),
            ))
        })
        .collect()
}

fn scan_volume(volume: &Path, binary: &OsStr, found: &mut Found) -> io::Result<()> {
    for (name, path) in entries(volume)? {
        let known = KNOWN_DIRECTORIES.contains(&name.as_str())
            || name == "lost+found" && entries(&path)?.is_empty();
        if !known {
            found.add(BlockReason::Unclassified, &name);
        }
    }
    // Jails made by another Firecracker build sit beside the current ones.
    for (name, path) in entries(&volume.join("jails"))? {
        if name.as_str() != binary && (!path.is_dir() || !entries(&path)?.is_empty()) {
            found.add(BlockReason::Unclassified, &name);
        }
    }
    Ok(())
}

fn scan_snapshots(directory: &Path, found: &mut Found) -> io::Result<()> {
    for (name, _) in entries(directory)? {
        let reason = if name.starts_with(backup::STAGING_PREFIX)
            || name.starts_with(crate::FINAL_DISK_PREFIX)
        {
            BlockReason::BackupUnfinished
        } else if is_uuid(&name) {
            BlockReason::LocalDisk
        } else {
            BlockReason::Unclassified
        };
        found.add(reason, name);
    }
    Ok(())
}

/// Returns the plain jails, which only the live machine list can explain.
fn scan_jails(directory: &Path, found: &mut Found) -> io::Result<Vec<Uuid>> {
    let mut jails = Vec::new();
    for (name, path) in entries(directory)? {
        if let Ok(id) = name.parse() {
            jails.push(id);
        } else if name.strip_suffix(".deleting").is_some_and(is_uuid) {
            found.add(BlockReason::Deleting, name);
        } else if name.strip_suffix(".held-recovery").is_some_and(is_uuid) {
            found.add(BlockReason::Quarantined, name);
        } else if name
            .split_once(".quarantined-")
            .is_some_and(|(physical, suffix)| is_uuid(physical) && is_uuid(suffix))
        {
            if !unused_pool_jail(&path) {
                found.add(BlockReason::Quarantined, name);
            }
        } else {
            found.add(BlockReason::Unclassified, name);
        }
    }
    Ok(jails)
}

/// A pool VM that no sandbox ever adopted. Any doubt means it was adopted.
fn unused_pool_jail(path: &Path) -> bool {
    matches!(retained::hosted_lease_sandbox(path), Ok(None))
        && sleep::journal_sandbox(path).is_none()
        && read_json::<MachineRecord>(&path.join("vm.json"))
            .is_ok_and(|record| record.owner == Some(MachineOwner::Internal))
}

fn scan_retained(directory: &Path, found: &mut Found) -> io::Result<()> {
    for (name, _) in entries(directory)? {
        let (id, suffix) = name.split_once('.').unwrap_or((name.as_str(), ""));
        let reason = match suffix {
            _ if !is_uuid(id) => BlockReason::Unclassified,
            "" | "placement-source" => BlockReason::LocalDisk,
            "deleting" | "delete.json" | "placement-discard" | "placement-discard.json" => {
                BlockReason::Deleting
            }
            _ => BlockReason::Unclassified,
        };
        if reason == BlockReason::Unclassified {
            found.add(reason, &name);
        } else {
            found.add(reason, id);
        }
    }
    Ok(())
}

/// A journal records generations, not data: the disks it speaks of are found
/// above and a running launch holds a create claim. An unreadable one could
/// describe anything.
fn scan_journals(state: &Path, found: &mut Found) -> io::Result<()> {
    for (name, path) in entries(state)? {
        if name.starts_with("placement-")
            && name.ends_with(".json")
            && read_json::<serde_json::Value>(&path).is_err()
        {
            found.add(BlockReason::Unclassified, name);
        }
    }
    Ok(())
}

impl Firecracker {
    fn scan_machines(&self, found: &mut Found) -> Result<HashSet<Uuid>, VmmError> {
        let mut jails = HashSet::new();
        for (id, vm) in self.machines()?.iter() {
            jails.insert(vm.record.id);
            if vm.internal.load(Ordering::Acquire) {
                continue;
            }
            let reason = if vm.removing.load(Ordering::Acquire) {
                BlockReason::Deleting
            } else if vm.exited.load(Ordering::Acquire) {
                BlockReason::Stopped
            } else if vm.sleep_state().is_some() {
                BlockReason::Sleeping
            } else {
                BlockReason::Awake
            };
            found.add(reason, id);
        }
        Ok(jails)
    }

    pub(super) fn retirement_census(&self) -> Result<Blockers, VmmError> {
        let mut found = Found::default();
        let mut tracked = self.scan_machines(&mut found)?;
        let volume = self.jails.parent().expect("jails are inside the volume");
        let binary = self.binary.file_name().expect("validated binary name");
        // Data moves from staging to a jail, then to a retained disk. Scanning
        // in that order means a move during the scan is seen at least once.
        let jails = (|| {
            scan_volume(volume, binary, &mut found)?;
            scan_snapshots(&self.snapshots, &mut found)?;
            let jails = scan_jails(&self.instances(), &mut found)?;
            scan_retained(&self.retained_dir, &mut found)?;
            scan_journals(&self.upgrade_state, &mut found)?;
            Ok(jails)
        })()
        .map_err(driver_error)?;
        // Machines are read again last, so one adopted from the pool meanwhile
        // is reported and one that left was already counted.
        tracked.extend(self.scan_machines(&mut found)?);
        for jail in jails {
            if !tracked.contains(&jail) {
                found.add(BlockReason::Unclassified, jail);
            }
        }
        Ok(found.blockers())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "00000000-0000-4000-8000-000000000001";
    const OTHER: &str = "00000000-0000-4000-8000-000000000002";

    fn reasons(scan: impl FnOnce(&Path, &mut Found), names: &[&str]) -> Vec<(BlockReason, u32)> {
        let directory = tempfile::tempdir().unwrap();
        for name in names {
            fs::create_dir(directory.path().join(name)).unwrap();
        }
        let mut found = Found::default();
        scan(directory.path(), &mut found);
        found
            .blockers()
            .to_vec()
            .into_iter()
            .map(|blocker| (blocker.reason, blocker.count))
            .collect()
    }

    #[test]
    fn every_name_the_node_writes_for_a_sandbox_blocks() {
        use BlockReason::*;
        let retained =
            |names: &[&str]| reasons(|path, found| scan_retained(path, found).unwrap(), names);
        assert!(retained(&[]).is_empty());
        assert_eq!(retained(&[ID]), [(LocalDisk, 1)]);
        assert_eq!(
            retained(&[&format!("{ID}.placement-source")]),
            [(LocalDisk, 1)]
        );
        assert_eq!(
            retained(&[&format!("{ID}.deleting"), &format!("{ID}.delete.json")]),
            [(Deleting, 1)]
        );
        assert_eq!(
            retained(&[&format!("{ID}.placement-discard")]),
            [(Deleting, 1)]
        );
        assert_eq!(
            retained(&["notes", &format!("{ID}.new-suffix")]),
            [(Unclassified, 2)]
        );

        let jails = |names: &[&str]| {
            reasons(
                |path, found| {
                    scan_jails(path, found).unwrap();
                },
                names,
            )
        };
        assert_eq!(jails(&[&format!("{ID}.deleting")]), [(Deleting, 1)]);
        assert_eq!(
            jails(&[
                &format!("{ID}.held-recovery"),
                &format!("{ID}.quarantined-{OTHER}")
            ]),
            [(Quarantined, 2)]
        );
        assert_eq!(
            jails(&["leftover", &format!("{ID}.quarantined-x")]),
            [(Unclassified, 2)]
        );

        let snapshots =
            |names: &[&str]| reasons(|path, found| scan_snapshots(path, found).unwrap(), names);
        assert_eq!(
            snapshots(&[ID, ".state-backup-abc", &format!("final-{ID}"), "other"]),
            [(LocalDisk, 1), (BackupUnfinished, 2), (Unclassified, 1)]
        );
    }

    #[test]
    fn a_plain_jail_is_returned_for_the_machine_list_to_explain() {
        let directory = tempfile::tempdir().unwrap();
        fs::create_dir(directory.path().join(ID)).unwrap();
        let mut found = Found::default();
        assert_eq!(
            scan_jails(directory.path(), &mut found).unwrap(),
            [ID.parse::<Uuid>().unwrap()]
        );
        assert!(found.blockers().is_empty());
    }

    #[test]
    fn unknown_storage_on_the_volume_blocks() {
        let volume = |extra: &[&str]| {
            let mut names = KNOWN_DIRECTORIES.to_vec();
            names.extend(["lost+found", "jails/firecracker"]);
            names.extend(extra);
            reasons(
                |path, found| scan_volume(path, OsStr::new("firecracker"), found).unwrap(),
                &names,
            )
        };
        let unclassified = [(BlockReason::Unclassified, 1)];
        assert!(volume(&[]).is_empty());
        assert_eq!(volume(&["lost+found/#123"]), unclassified);
        assert_eq!(volume(&["customer-copy"]), unclassified);
        // An empty directory from an earlier build holds nothing.
        assert!(volume(&["jails/firecracker-old"]).is_empty());
        assert_eq!(
            volume(&["jails/firecracker-old", "jails/firecracker-old/jail"]),
            unclassified
        );
    }

    #[test]
    fn only_an_unreadable_journal_blocks() {
        let state = tempfile::tempdir().unwrap();
        fs::write(state.path().join("node-boot.json"), "{}").unwrap();
        fs::write(
            state.path().join(format!("placement-{ID}.json")),
            r#"{"generation":2}"#,
        )
        .unwrap();
        let mut found = Found::default();
        scan_journals(state.path(), &mut found).unwrap();
        assert!(found.blockers().is_empty());
        fs::write(state.path().join(format!("placement-{OTHER}.json")), "{").unwrap();
        let mut found = Found::default();
        scan_journals(state.path(), &mut found).unwrap();
        assert_eq!(found.blockers().count(BlockReason::Unclassified), 1);
    }
}
