//! Backup work that would be lost if this server went away now.
use super::{BackupService, accepted::DIRECTORY, checks::Publication, fence, final_backup};
use pp_api::{
    BackupStatus,
    elastic::{BlockReason, Blockers},
};
use std::io;

impl BackupService {
    pub(crate) fn retirement_blockers(&self) -> io::Result<Blockers> {
        let mut blockers = Blockers::default();
        let accepted = self.unsettled_accepted()?;
        let pending = self
            .jobs()
            .iter()
            .filter(|job| job.status == BackupStatus::Pending && !self.keeps_final(job.id))
            .count();
        let (busy, deleting) = {
            let access = self
                .disk_access
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            (
                access.capture.is_some() || access.upload.is_some(),
                access.deleting.len(),
            )
        };
        let interrupted = self.live_publications()?;
        blockers.add(
            BlockReason::BackupUnfinished,
            u32::try_from(pending.max(accepted).max(usize::from(busy)) + interrupted)
                .unwrap_or(u32::MAX),
        );
        blockers.add(BlockReason::FinalBackupWaiting, self.final_backups().0);
        blockers.add(
            BlockReason::Deleting,
            u32::try_from(deleting).unwrap_or(u32::MAX),
        );
        Ok(blockers)
    }

    /// Uploads by another process that may still be running. A writer that
    /// exited cannot finish, and the disk it was copying is counted separately.
    fn live_publications(&self) -> io::Result<usize> {
        let Some(dir) = self.checks_dir.as_deref() else {
            return Ok(0);
        };
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(error) => return Err(error),
        };
        let folders = [
            DIRECTORY,
            final_backup::DIRECTORY,
            final_backup::LOST_DIRECTORY,
        ];
        let mut live = 0;
        for entry in entries {
            let name = entry?.file_name();
            // The folders with accepted and final backups are counted above. Completed
            // checks are named by sandbox, and dotfiles are the unsaved half of an atomic
            // write. Neither describes an upload.
            let Some(key) = name.to_str().filter(|name| {
                !name.starts_with('.')
                    && !folders.contains(name)
                    && name.parse::<uuid::Uuid>().is_err()
            }) else {
                continue;
            };
            if let Some(record) = Publication::load(dir, key)?
                && record.snapshot.is_some_and(|snapshot| !snapshot.confirmed)
                && record.writer.as_ref().is_none_or(|writer| {
                    !writer.closed
                        && !fence::publication_writer_quiesced(writer.boot, writer.process.as_ref())
                })
            {
                live += 1;
            }
        }
        Ok(live)
    }
}
