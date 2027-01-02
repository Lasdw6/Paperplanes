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
        generation: NonZeroU64,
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
                    .then(|| snapshot.summary(generation)),
            },
        )
        .map_err(|_| BackupError::Capture)
    }
}

#[derive(Deserialize, Serialize)]
pub(super) struct Publication {
    pub(super) sequence: NonZeroU64,
    pub(super) snapshot: Option<PublicationSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) previous: Option<PublicationSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) writer: Option<PublicationWriter>,
}

#[derive(Deserialize, Serialize)]
pub(super) struct PublicationWriter {
    pub(super) boot: Option<Uuid>,
    pub(super) process: Option<super::fence::LocalProcess>,
    #[serde(default)]
    pub(super) closed: bool,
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

    pub(super) fn latest(
        dir: &Path,
        prefix: &str,
        through: NonZeroU64,
    ) -> io::Result<Option<(NonZeroU64, String, Self)>> {
        let exact = format!("{prefix}{through}");
        if let Some(record) = Self::load(dir, &exact)?
            && record.snapshot.is_some()
        {
            return Ok(Some((through, exact, record)));
        }
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut best = None;
        for entry in entries {
            let key = entry?.file_name();
            let Some((key, generation)) = key.to_str().and_then(|key| {
                let generation = key.strip_prefix(prefix)?.parse::<NonZeroU64>().ok()?;
                Some((key, generation))
            }) else {
                continue;
            };
            if generation < through
                && best
                    .as_ref()
                    .is_none_or(|(found, _, _)| generation > *found)
                && let Some(record) = Self::load(dir, key)?
                && record.snapshot.is_some()
            {
                best = Some((generation, key.to_owned(), record));
            }
        }
        Ok(best)
    }

    pub(super) fn reserve(
        dir: &Path,
        key: &str,
        id: Uuid,
        last: Option<Self>,
        seed: Option<NonZeroU64>,
    ) -> Result<Self, BackupError> {
        let high_water = last.as_ref().map(|last| last.sequence).max(seed);
        let sequence = high_water
            .map_or(Some(NonZeroU64::MIN), |last| last.checked_add(1))
            .ok_or(BackupError::Limit)?;
        let publication = Self {
            sequence,
            snapshot: Some(PublicationSnapshot {
                id,
                sequence,
                confirmed: false,
            }),
            previous: last.and_then(|last| last.snapshot),
            writer: Some(PublicationWriter {
                boot: crate::machine_boot_id(),
                process: super::fence::local_process(),
                closed: false,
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
        Ok(publication)
    }

    pub(super) fn save(&self, dir: &Path, key: &str) -> Result<(), BackupError> {
        write_record(dir, key, self).map_err(|_| BackupError::Capture)
    }
}

pub(super) fn write_record(dir: &Path, key: &str, record: &impl Serialize) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(file.as_file_mut(), record)?;
    file.flush()?;
    file.as_file().sync_all()?;
    file.persist(dir.join(key))?;
    File::open(dir)?.sync_all()
}
