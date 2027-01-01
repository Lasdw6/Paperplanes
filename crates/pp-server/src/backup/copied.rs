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
        let away = vmm.sleep_away(sandbox)?;
        if let Some(away) = away.filter(|away| away.stage != AwayStage::Leaving) {
            let layout = DiskLayout {
                bytes: 0,
                base_sha256: None,
            };
            return Ok((Captured::Away(away), layout, pp_vmm::unix_millis()?));
        }
        let (disk, layout, captured_at_ms) = vmm.capture_disk(sandbox)?;
        Ok((Captured::File(disk), layout, captured_at_ms))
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
        let (store, handle) = (self.store()?, Handle::current());
        if handle.block_on(store.sleep_record_digest(&folder))? != away.record_sha256 {
            return Err(BackupError::Corrupt);
        }
        let record = handle.block_on(store.sleep_record(&folder))?;
        record.ok_or(BackupError::Missing)
    }
}

#[cfg(test)]
mod tests;
