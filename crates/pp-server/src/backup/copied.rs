//! A backup of a sleeping sandbox whose files count only in the storage.
//!
//! Its disk blocks are there already, and the copy of the sleep names them. So the backup
//! only has to name them too, and the sandbox goes on sleeping.

use super::{
    sleep_copy::{CopyFolder, SleepRecord},
    *,
};
use pp_vmm::{AwayStage, BackupDisk, DiskLayout, SleepAway};

pub(super) enum Captured {
    File(BackupDisk),
    Away(SleepAway),
}

impl Captured {
    pub(super) fn file(&mut self) -> Option<&mut File> {
        match self {
            Self::File(disk) => Some(disk.file.as_file_mut()),
            Self::Away(_) => None,
        }
    }
}

impl BackupService {
    /// For a sandbox that is away, the layout is only known once the copy was read.
    pub(super) fn capture_source(
        &self,
        vmm: &dyn Vmm,
        sandbox: Uuid,
    ) -> Result<(Captured, DiskLayout, u64), VmmError> {
        if let Some(copied) = self.copied_source(vmm, sandbox)? {
            return Ok(copied);
        }
        match vmm.capture_disk(sandbox) {
            Ok((disk, layout, captured_at_ms)) => {
                Ok((Captured::File(disk), layout, captured_at_ms))
            }
            // Its files can have left since the first look.
            Err(error) => self.copied_source(vmm, sandbox)?.ok_or(error),
        }
    }

    fn copied_source(
        &self,
        vmm: &dyn Vmm,
        sandbox: Uuid,
    ) -> Result<Option<(Captured, DiskLayout, u64)>, VmmError> {
        let away = match vmm.sleep_away(sandbox) {
            Ok(Some(away)) if away.stage != AwayStage::Leaving => away,
            Ok(_) => return Ok(None),
            Err(error) => {
                // The disk can be whole all the same. If it is not here, its capture fails.
                tracing::warn!(%sandbox, %error, "could not read where the files of a sandbox are");
                return Ok(None);
            }
        };
        let layout = DiskLayout {
            bytes: 0,
            base_sha256: None,
        };
        let captured_at_ms = pp_vmm::unix_millis()?;
        Ok(Some((Captured::Away(away), layout, captured_at_ms)))
    }

    /// See `complete_capture_while`.
    pub(super) fn back_up_copy(
        &self,
        may_go_on: &dyn Fn() -> Result<(), BackupError>,
        away: &SleepAway,
        manifest: &mut Manifest,
        placement: Option<&CapturePlacement>,
        reuse_unchanged: bool,
    ) -> Result<Instant, BackupError> {
        let record = self
            .record_of_copy(manifest.source.id, away)
            .inspect_err(|error| {
                tracing::warn!(sandbox = %manifest.source.id, copy = %away.copy, ?error,
                    "could not read the copy of a sleeping sandbox for its backup");
                self.record(Err(*error), RecoveryErrorClass::Backup);
            })?;
        manifest.disk = record.disk.disk;
        let disk = Disk::Copied(&record.disk.chunks);
        self.complete_capture_while(may_go_on, disk, manifest, None, placement, reuse_unchanged)
    }

    pub(super) fn record_of_copy(
        &self,
        sandbox: Uuid,
        away: &SleepAway,
    ) -> Result<SleepRecord, BackupError> {
        let folder = CopyFolder {
            sandbox,
            generation: away.generation,
            copy: away.copy,
        };
        let store = self.store()?;
        Handle::current().block_on(store.released_record(&folder, &away.record_sha256))
    }
}

#[cfg(test)]
mod tests;
