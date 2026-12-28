//! Node-local index of completed backup checks. Disk identity is always verified separately.

use super::{BackupError, MIB, Manifest};
use pp_api::{SandboxState, StateSnapshot};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{Read as _, Write as _},
    path::Path,
};
use uuid::Uuid;

#[derive(Deserialize, Serialize)]
pub(super) struct Checked {
    pub(super) attempt: Uuid,
    pub(super) snapshot: Uuid,
    pub(super) at_ms: u64,
    #[serde(default)]
    pub(super) verified_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) stopped_snapshot: Option<StateSnapshot>,
}

impl Checked {
    pub(super) fn load(dir: &Path, sandbox: Uuid) -> Option<Self> {
        let file = File::open(dir.join(sandbox.to_string())).ok()?;
        let mut json = Vec::new();
        file.take(MIB).read_to_end(&mut json).ok()?;
        serde_json::from_slice(&json).ok()
    }

    pub(super) fn clear(dir: &Path, sandbox: Uuid) -> Result<(), BackupError> {
        match std::fs::remove_file(dir.join(sandbox.to_string())) {
            Ok(()) => File::open(dir)
                .and_then(|directory| directory.sync_all())
                .map_err(|_| BackupError::Capture),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(BackupError::Capture),
        }
    }

    pub(super) fn save(
        dir: &Path,
        attempt: Uuid,
        snapshot: &Manifest,
        at_ms: u64,
        verified_at_ms: u64,
    ) -> Result<(), BackupError> {
        let save = || -> std::io::Result<()> {
            std::fs::create_dir_all(dir)?;
            let mut file = tempfile::NamedTempFile::new_in(dir)?;
            serde_json::to_writer(
                file.as_file_mut(),
                &Self {
                    attempt,
                    snapshot: snapshot.id,
                    at_ms,
                    verified_at_ms: Some(verified_at_ms),
                    stopped_snapshot: (snapshot.account_id.is_some()
                        && snapshot.source.state == SandboxState::Dead)
                        .then(|| snapshot.summary()),
                },
            )?;
            file.flush()?;
            file.as_file().sync_all()?;
            file.persist(dir.join(snapshot.source.id.to_string()))?;
            File::open(dir)?.sync_all()
        };
        save().map_err(|_| BackupError::Capture)
    }
}
