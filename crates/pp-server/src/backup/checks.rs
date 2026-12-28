//! Node-local index of completed backup checks. Disk identity is always verified separately.

use super::{BackupError, MIB, Manifest};
use pp_api::{SandboxState, StateSnapshot};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{self, Read as _, Write as _},
    num::NonZeroU64,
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
        write_record(
            dir,
            &snapshot.source.id.to_string(),
            &Self {
                attempt,
                snapshot: snapshot.id,
                at_ms,
                verified_at_ms: Some(verified_at_ms),
                stopped_snapshot: (snapshot.account_id.is_some()
                    && snapshot.source.state == SandboxState::Dead)
                    .then(|| snapshot.summary()),
            },
        )
        .map_err(|_| BackupError::Capture)
    }
}

#[derive(Deserialize, Serialize)]
pub(super) struct Publication {
    pub(super) sequence: NonZeroU64,
    pub(super) snapshot: Option<PublicationSnapshot>,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
pub(super) struct PublicationSnapshot {
    pub(super) id: Uuid,
    pub(super) sequence: NonZeroU64,
    pub(super) confirmed: bool,
}

impl Publication {
    pub(super) fn load(dir: &Path, key: &str) -> io::Result<Option<Self>> {
        let file = match File::open(dir.join(key)) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        serde_json::from_reader(file.take(MIB))
            .map(Some)
            .map_err(Into::into)
    }

    pub(super) fn reserve(
        dir: &Path,
        key: &str,
        id: Uuid,
    ) -> Result<(Self, Option<PublicationSnapshot>), BackupError> {
        let last = Self::load(dir, key).map_err(|_| BackupError::Capture)?;
        let sequence = last
            .as_ref()
            .map_or(Some(NonZeroU64::MIN), |last| last.sequence.checked_add(1))
            .ok_or(BackupError::Limit)?;
        let publication = Self {
            sequence,
            snapshot: Some(PublicationSnapshot {
                id,
                sequence,
                confirmed: false,
            }),
        };
        // Reserve before sending the PUT. A crash or a lost reply then
        // requires inventory and can never reuse the same sequence.
        publication.save(dir, key)?;
        // Persist the index directory entry on first use as well as the record.
        if let Some(parent) = dir.parent().filter(|parent| !parent.as_os_str().is_empty()) {
            File::open(parent)
                .and_then(|parent| parent.sync_all())
                .map_err(|_| BackupError::Capture)?;
        }
        Ok((publication, last.and_then(|last| last.snapshot)))
    }

    pub(super) fn save(&self, dir: &Path, key: &str) -> Result<(), BackupError> {
        write_record(dir, key, self).map_err(|_| BackupError::Capture)
    }
}

fn write_record(dir: &Path, key: &str, record: &impl Serialize) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(file.as_file_mut(), record)?;
    file.flush()?;
    file.as_file().sync_all()?;
    file.persist(dir.join(key))?;
    File::open(dir)?.sync_all()
}
