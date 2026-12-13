use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs::{self, File},
    io,
    path::Path,
};
use uuid::Uuid;

const HANDOFF_FILE: &str = "upgrade-handoff.json";
const VERSION: u32 = 3;

pub(super) fn refill_allowed(fence: &Path) -> bool {
    matches!(fs::symlink_metadata(fence), Err(error) if error.kind() == io::ErrorKind::NotFound)
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum HandoffState {
    Pending,
    RollbackPending,
    Committed,
    RolledBack,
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
    pub fn for_startup(state_dir: &Path, boot_id: Uuid, fenced: bool) -> io::Result<Option<Self>> {
        let handoff = match fs::read(state_dir.join(HANDOFF_FILE)) {
            Ok(contents) => serde_json::from_slice::<Self>(&contents).map_err(io::Error::other)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound && !fenced => return Ok(None),
            Err(error) => return Err(error),
        };
        if handoff.version != VERSION {
            return Err(io::Error::other("unsupported upgrade handoff version"));
        }
        if handoff.boot_id != boot_id && !handoff.requires_all(fenced) {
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

    pub fn requires_all(&self, fenced: bool) -> bool {
        fenced
            || matches!(
                self.state,
                HandoffState::Pending | HandoffState::RollbackPending
            )
    }

    pub fn can_reclaim_orphans(&self, fenced: bool) -> bool {
        self.state == HandoffState::RollbackPending || !self.requires_all(fenced)
    }

    pub fn acknowledge(mut self, state_dir: &Path) -> io::Result<()> {
        if !matches!(
            self.state,
            HandoffState::Pending | HandoffState::RollbackPending
        ) {
            return Ok(());
        }
        self.acknowledged_survivors = Some(
            self.survivors
                .iter()
                .map(|entry| entry.sandbox_id)
                .collect(),
        );
        let mut temp = tempfile::NamedTempFile::new_in(state_dir)?;
        serde_json::to_writer_pretty(&mut temp, &self).map_err(io::Error::other)?;
        temp.as_file().sync_all()?;
        temp.persist(state_dir.join(HANDOFF_FILE))
            .map_err(|error| error.error)?;
        File::open(state_dir)?.sync_all()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            let recovered = UpgradeHandoff::for_startup(state.path(), boot, false)
                .unwrap()
                .unwrap();
            assert_eq!(recovered.survivors[0].instance_id, instance);
            assert!(recovered.requires_all(true));
            assert!(!recovered.requires_all(false));
            assert!(
                UpgradeHandoff::for_startup(state.path(), Uuid::new_v4(), false)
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
        assert!(UpgradeHandoff::for_startup(state.path(), boot_id, true).is_err());
        fs::write(&handoff, "not JSON").unwrap();
        assert!(UpgradeHandoff::for_startup(state.path(), boot_id, true).is_err());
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
            assert!(UpgradeHandoff::for_startup(state.path(), boot_id, true).is_err());
        }
    }
}
