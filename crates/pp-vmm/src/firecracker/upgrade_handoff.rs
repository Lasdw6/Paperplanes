use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io,
    os::unix::fs::OpenOptionsExt,
    path::Path,
};
use uuid::Uuid;

const HANDOFF_FILE: &str = "upgrade-handoff.json";
const COMPLETED_FILE: &str = "upgrade-handoff.completed.json";
const VERSION: u32 = 4;

pub(super) fn refill_allowed(fence: &Path) -> bool {
    matches!(fs::symlink_metadata(fence), Err(error) if error.kind() == io::ErrorKind::NotFound)
}

fn lock_handoff(state_dir: &Path) -> io::Result<File> {
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(state_dir.join("upgrade-handoff.lock"))?;
    lock.lock().map_err(io::Error::other)?;
    Ok(lock)
}

/// Retire the handoff before any ordinary operation can allocate resources
/// beyond its cohort. The completed file remains available as upgrade evidence.
pub(super) fn admit_resources(state_dir: &Path, fence: &Path, boot_id: Uuid) -> io::Result<bool> {
    if !refill_allowed(fence) {
        return Ok(false);
    }
    if !state_dir.join(HANDOFF_FILE).try_exists()? {
        return Ok(true);
    }
    let _lock = lock_handoff(state_dir)?;
    if !refill_allowed(fence) {
        return Ok(false);
    }
    let Some(handoff) = UpgradeHandoff::read(state_dir)? else {
        return Ok(true);
    };
    if handoff.boot_id == boot_id {
        if !handoff.state.terminal() {
            return Ok(false);
        }
        fs::rename(state_dir.join(HANDOFF_FILE), state_dir.join(COMPLETED_FILE))?;
        File::open(state_dir)?.sync_all()?;
    }
    Ok(true)
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum HandoffState {
    Pending,
    RollbackPending,
    Committed,
    RolledBack,
    ColdRollback,
    RollbackDegraded,
}

impl HandoffState {
    fn terminal(self) -> bool {
        matches!(
            self,
            Self::Committed | Self::RolledBack | Self::ColdRollback
        )
    }
}

#[derive(Deserialize, Serialize)]
pub(super) struct Survivor {
    pub sandbox_id: Uuid,
    pub instance_id: Uuid,
}

#[derive(Deserialize, Serialize)]
pub(super) struct UpgradeHandoff {
    version: u32,
    operation_id: Uuid,
    boot_id: Uuid,
    pub survivors: Vec<Survivor>,
    #[serde(skip_serializing_if = "Option::is_none")]
    acknowledged_survivors: Option<Vec<Uuid>>,
    state: HandoffState,
}

impl UpgradeHandoff {
    fn read(state_dir: &Path) -> io::Result<Option<Self>> {
        match fs::read(state_dir.join(HANDOFF_FILE)) {
            Ok(contents) => serde_json::from_slice(&contents)
                .map(Some)
                .map_err(io::Error::other),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub fn for_startup(state_dir: &Path, boot_id: Uuid, fence: &Path) -> io::Result<Option<Self>> {
        let _lock = lock_handoff(state_dir)?;
        Self::startup_inventory(state_dir, boot_id, !refill_allowed(fence))
    }

    fn startup_inventory(
        state_dir: &Path,
        boot_id: Uuid,
        fenced: bool,
    ) -> io::Result<Option<Self>> {
        let Some(handoff) = Self::read(state_dir)? else {
            if fenced {
                return Err(io::Error::other("upgrade fence has no durable handoff"));
            }
            return Ok(None);
        };
        if handoff.state == HandoffState::RollbackDegraded {
            return Err(io::Error::other(
                "live-upgrade rollback is degraded; use the installer to recover",
            ));
        }
        if handoff.boot_id != boot_id && !fenced {
            return Ok(None);
        }
        if handoff.version != VERSION {
            return Err(io::Error::other("unsupported upgrade handoff version"));
        }
        if handoff.boot_id == boot_id
            && handoff.state == HandoffState::ColdRollback
            && handoff.survivors.is_empty()
            && !handoff.operation_id.is_nil()
        {
            return Ok(None);
        }
        if handoff.boot_id != boot_id
            || handoff.operation_id.is_nil()
            || handoff.survivors.is_empty()
        {
            return Err(io::Error::other(
                "no valid live-upgrade inventory for this boot",
            ));
        }
        let mut logical = HashSet::new();
        let mut physical = HashSet::new();
        for entry in &handoff.survivors {
            if entry.sandbox_id.is_nil()
                || entry.instance_id.is_nil()
                || !logical.insert(entry.sandbox_id)
                || !physical.insert(entry.instance_id)
            {
                return Err(io::Error::other("ambiguous live-upgrade inventory"));
            }
        }
        Ok(Some(handoff))
    }

    pub fn can_reclaim_orphans(&self) -> bool {
        self.state == HandoffState::RollbackPending
    }

    pub fn acknowledge(&self, state_dir: &Path, mut attached: Vec<Uuid>) -> io::Result<()> {
        let _lock = lock_handoff(state_dir)?;
        let Some(mut current) = Self::read(state_dir)? else {
            return Ok(());
        };
        if current.operation_id != self.operation_id
            || current.boot_id != self.boot_id
            || current.state != self.state
        {
            return Ok(());
        }
        attached.sort_unstable();
        current.acknowledged_survivors = Some(attached);
        current.write(state_dir)
    }

    pub fn record_departure(
        state_dir: &Path,
        boot_id: Uuid,
        sandbox_id: Uuid,
        instance_id: Uuid,
    ) -> io::Result<()> {
        if !state_dir.join(HANDOFF_FILE).try_exists()? {
            return Ok(());
        }
        let _lock = lock_handoff(state_dir)?;
        let Some(mut current) = Self::read(state_dir)? else {
            return Ok(());
        };
        if current.boot_id == boot_id
            && current
                .survivors
                .iter()
                .any(|entry| entry.sandbox_id == sandbox_id && entry.instance_id == instance_id)
            && let Some(attached) = current.acknowledged_survivors.as_mut()
            && let Some(index) = attached.iter().position(|id| *id == sandbox_id)
        {
            attached.remove(index);
            current.write(state_dir)?;
        }
        Ok(())
    }

    fn write(&self, state_dir: &Path) -> io::Result<()> {
        let mut temp = tempfile::NamedTempFile::new_in(state_dir)?;
        serde_json::to_writer_pretty(&mut temp, self).map_err(io::Error::other)?;
        temp.as_file().sync_all()?;
        temp.persist(state_dir.join(HANDOFF_FILE))
            .map_err(|error| error.error)?;
        File::open(state_dir)?.sync_all()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_fixture(dir: &Path, boot: Uuid, op: Uuid, phase: &str, sandbox: Uuid) {
        fs::write(
            dir.join(HANDOFF_FILE),
            serde_json::json!({
                "version": VERSION, "boot_id": boot, "operation_id": op, "state": phase,
                "survivors": [{"sandbox_id": sandbox, "instance_id": sandbox}],
            })
            .to_string(),
        )
        .unwrap();
    }

    #[test]
    fn stale_ack_does_not_overwrite_terminal_or_replaced_handoff() {
        let state = tempfile::tempdir().unwrap();
        let boot = Uuid::new_v4();
        let op = Uuid::new_v4();
        let sandbox = Uuid::new_v4();
        for (pending, next, next_op) in [
            ("pending", "committed", op),
            ("rollback_pending", "rolled_back", op),
            ("pending", "pending", Uuid::new_v4()),
        ] {
            write_fixture(state.path(), boot, op, pending, sandbox);
            let stale = UpgradeHandoff::startup_inventory(state.path(), boot, true)
                .unwrap()
                .unwrap();
            write_fixture(state.path(), boot, next_op, next, sandbox);
            let before = fs::read(state.path().join(HANDOFF_FILE)).unwrap();
            stale.acknowledge(state.path(), vec![sandbox]).unwrap();
            assert_eq!(fs::read(state.path().join(HANDOFF_FILE)).unwrap(), before);
        }
    }

    #[test]
    fn acknowledgement_tracks_departures_without_changing_the_protected_cohort() {
        let state = tempfile::tempdir().unwrap();
        let boot = Uuid::new_v4();
        let op = Uuid::new_v4();
        let sandbox = Uuid::new_v4();
        for phase in ["pending", "rollback_pending", "committed", "rolled_back"] {
            write_fixture(state.path(), boot, op, phase, sandbox);
            let handoff = UpgradeHandoff::startup_inventory(state.path(), boot, true)
                .unwrap()
                .unwrap();
            handoff.acknowledge(state.path(), vec![sandbox]).unwrap();
            UpgradeHandoff::record_departure(state.path(), boot, sandbox, Uuid::new_v4()).unwrap();
            let attached = UpgradeHandoff::read(state.path()).unwrap().unwrap();
            assert_eq!(attached.acknowledged_survivors, Some(vec![sandbox]));
            UpgradeHandoff::record_departure(state.path(), boot, sandbox, sandbox).unwrap();
            let departed = UpgradeHandoff::read(state.path()).unwrap().unwrap();
            assert_eq!(departed.acknowledged_survivors, Some(vec![]));
            assert_eq!(departed.survivors[0].sandbox_id, sandbox);
            assert_eq!(departed.operation_id, op);
        }
    }

    #[test]
    fn a_pending_record_from_another_boot_allows_unfenced_cold_startup() {
        let state = tempfile::tempdir().unwrap();
        for phase in ["pending", "rollback_pending"] {
            write_fixture(
                state.path(),
                Uuid::new_v4(),
                Uuid::new_v4(),
                phase,
                Uuid::new_v4(),
            );
            let boot = Uuid::new_v4();
            assert!(
                UpgradeHandoff::startup_inventory(state.path(), boot, false)
                    .unwrap()
                    .is_none()
            );
            assert!(UpgradeHandoff::startup_inventory(state.path(), boot, true).is_err());
        }
    }

    #[test]
    fn terminal_handoff_cannot_reclaim_and_retires_before_admitting_new_resources() {
        let state = tempfile::tempdir().unwrap();
        let fence = state.path().join(".paperplanes-upgrade");
        let boot = Uuid::new_v4();
        for phase in ["committed", "rolled_back"] {
            let op = Uuid::new_v4();
            write_fixture(state.path(), boot, op, phase, Uuid::new_v4());
            let active = UpgradeHandoff::startup_inventory(state.path(), boot, false)
                .unwrap()
                .unwrap();
            assert!(!active.can_reclaim_orphans());
            fs::write(&fence, "").unwrap();
            assert!(!admit_resources(state.path(), &fence, boot).unwrap());
            assert!(state.path().join(HANDOFF_FILE).exists());
            fs::remove_file(&fence).unwrap();
            assert!(admit_resources(state.path(), &fence, boot).unwrap());
            assert!(
                UpgradeHandoff::startup_inventory(state.path(), boot, false)
                    .unwrap()
                    .is_none()
            );
            let archived: UpgradeHandoff =
                serde_json::from_slice(&fs::read(state.path().join(COMPLETED_FILE)).unwrap())
                    .unwrap();
            assert_eq!(archived.operation_id, op);
            // A node restart after the new admission uses ordinary recovery,
            // with no stale terminal cohort narrowing its inventory.
            assert!(admit_resources(state.path(), &fence, boot).unwrap());
        }
    }

    #[test]
    fn automatic_restart_during_commit_reloads_the_same_boot_handoff_after_unfencing() {
        let state = tempfile::tempdir().unwrap();
        let boot = Uuid::new_v4();
        let sandbox = Uuid::new_v4();
        let instance = Uuid::new_v4();
        for phase in ["committed", "rolled_back"] {
            fs::write(
                state.path().join(HANDOFF_FILE),
                serde_json::json!({
                    "version": VERSION, "operation_id": Uuid::new_v4(), "boot_id": boot,
                    "state": phase, "survivors": [{"sandbox_id": sandbox, "instance_id": instance}],
                })
                .to_string(),
            )
            .unwrap();
            let recovered = UpgradeHandoff::startup_inventory(state.path(), boot, false)
                .unwrap()
                .unwrap();
            assert_eq!(recovered.survivors[0].instance_id, instance);
            assert!(
                UpgradeHandoff::startup_inventory(state.path(), Uuid::new_v4(), false)
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[test]
    fn fenced_startup_rejects_missing_malformed_and_ambiguous_inventory() {
        let state = tempfile::tempdir().unwrap();
        let boot_id = Uuid::new_v4();
        let handoff = state.path().join(HANDOFF_FILE);
        assert!(UpgradeHandoff::startup_inventory(state.path(), boot_id, true).is_err());
        fs::write(&handoff, "not JSON").unwrap();
        assert!(UpgradeHandoff::startup_inventory(state.path(), boot_id, true).is_err());
        let first = Uuid::new_v4();
        let second = Uuid::new_v4();
        for survivors in [
            serde_json::json!([]),
            serde_json::json!([
                {"sandbox_id": first, "instance_id": first},
                {"sandbox_id": second, "instance_id": first},
            ]),
        ] {
            fs::write(
                &handoff,
                serde_json::json!({
                    "version": VERSION, "operation_id": Uuid::new_v4(), "boot_id": boot_id,
                    "state": "pending", "survivors": survivors,
                })
                .to_string(),
            )
            .unwrap();
            assert!(UpgradeHandoff::startup_inventory(state.path(), boot_id, true).is_err());
        }
    }
}
