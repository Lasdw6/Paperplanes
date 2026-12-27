//! Node-local index of completed backup checks. Disk identity is always verified separately.

use super::{BackupError, MIB, Manifest};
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
}

impl Checked {
    pub(super) fn load(dir: &Path, sandbox: Uuid) -> Option<Self> {
        let file = File::open(dir.join(sandbox.to_string())).ok()?;
        let mut json = Vec::new();
        file.take(MIB).read_to_end(&mut json).ok()?;
        serde_json::from_slice(&json).ok()
    }

    pub(super) fn save(
        dir: &Path,
        attempt: Uuid,
        snapshot: &Manifest,
        at_ms: u64,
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
