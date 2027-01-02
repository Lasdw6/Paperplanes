//! Backups that a caller was told about, kept on disk until each one has ended.
//! Without this, a restart forgets an upload whose sandbox was already deleted.
use super::{
    BackupService,
    checks::{PublicationWriter, write_record},
    fence, s3,
};
use pp_api::{BackupError, BackupStatus, StateSnapshot};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io,
    path::PathBuf,
    time::Instant,
};
use uuid::Uuid;

pub(super) const DIRECTORY: &str = "accepted";

#[derive(Deserialize, Serialize)]
struct Accepted {
    snapshot: StateSnapshot,
    hosted: bool,
    writer: PublicationWriter,
}

impl BackupService {
    fn accepted_dir(&self) -> Option<PathBuf> {
        Some(self.checks_dir.as_deref()?.join(DIRECTORY))
    }

    /// Saved before the caller gets an answer, so no accepted backup is unknown.
    pub(super) fn record_accepted(
        &self,
        snapshot: &StateSnapshot,
        hosted: bool,
    ) -> Result<(), BackupError> {
        let dir = self.accepted_dir().ok_or(BackupError::Capture)?;
        let record = Accepted {
            snapshot: snapshot.clone(),
            hosted,
            writer: PublicationWriter {
                boot: crate::machine_boot_id(),
                process: fence::local_process(),
                closed: false,
            },
        };
        write_record(&dir, &snapshot.id.to_string(), &record)
            .and_then(|()| File::open(dir.parent().expect("inside the checks"))?.sync_all())
            .map_err(|error| {
                tracing::warn!(snapshot = %snapshot.id, %error, "could not record the backup");
                BackupError::Capture
            })
    }

    /// The backup is stored, or its failure can be read. A record that stays
    /// behind is settled from storage by the next inventory.
    pub(super) fn forget_accepted(&self, id: Uuid) {
        let Some(dir) = self.accepted_dir() else {
            return;
        };
        if let Err(error) = fs::remove_file(dir.join(id.to_string()))
            && error.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(snapshot = %id, %error, "could not clear the backup record");
        }
    }

    /// Accepted backups with no known end. One that an earlier process left
    /// behind ends here: it is in storage, or it is given up and reads as failed.
    pub(super) fn unsettled_accepted(&self) -> io::Result<usize> {
        let Some(dir) = self.accepted_dir() else {
            return Ok(0);
        };
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(error) => return Err(error),
        };
        let mut unsettled = 0;
        for entry in entries {
            let entry = entry?;
            // Dotfiles are records that were never finished, so never accepted.
            if entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            let record = match File::open(entry.path()) {
                Ok(file) => serde_json::from_reader::<_, Accepted>(file)?,
                // Its upload ended while this was reading.
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            let id = record.snapshot.id;
            if self.lost_final(id) {
                self.forget_accepted(id);
                continue;
            }
            // Counted as a final backup.
            if !self.keeps_final(id) && !self.settle_accepted(record) {
                unsettled += 1;
            }
        }
        Ok(unsettled)
    }

    fn settle_accepted(&self, record: Accepted) -> bool {
        let mut snapshot = record.snapshot;
        let id = snapshot.id;
        let ours = |job: &StateSnapshot| job.id == id;
        if self.jobs().iter().any(ours)
            || self.keeps_final(id)
            || !fence::publication_writer_quiesced(
                record.writer.boot,
                record.writer.process.as_ref(),
            )
        {
            return false;
        }
        match self.lookup(id, record.hosted.then_some(snapshot.source.id)) {
            Ok(_) => {}
            Err(BackupError::Missing) => {
                // A request that was already sent can still arrive.
                let first_missing = *self
                    .missing_publications
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .entry(id)
                    .or_insert_with(Instant::now);
                if first_missing.elapsed() < s3::PUBLICATION_GRACE {
                    return false;
                }
                tracing::warn!(snapshot = %id, sandbox = %snapshot.source.id, "gave up a backup that a restart interrupted");
                snapshot.status = BackupStatus::Failed;
                snapshot.error = Some(BackupError::Capture);
                let mut jobs = self.jobs();
                jobs.push_front(snapshot);
                self.shorten(&mut jobs);
            }
            Err(_) => return false,
        }
        self.missing_publications
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&id);
        self.forget_accepted(id);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backup::{INITIAL_GENERATION, tests::manifest};
    use std::{path::Path, sync::Arc};

    fn service(address: std::net::SocketAddr, dir: &Path) -> Arc<BackupService> {
        let mut service = BackupService::with_test_store(address);
        service.checks_dir = Some(dir.join("backup-checks"));
        Arc::new(service)
    }

    fn unsettled(service: &Arc<BackupService>) -> impl Future<Output = usize> {
        let service = Arc::clone(service);
        async move {
            tokio::task::spawn_blocking(move || service.unsettled_accepted().unwrap())
                .await
                .unwrap()
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_interrupted_backup_blocks_until_storage_says_that_it_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let mut snapshot = manifest().summary(INITIAL_GENERATION);
        snapshot.status = BackupStatus::Pending;
        let id = snapshot.id;

        let unreachable = service("127.0.0.1:1".parse().unwrap(), dir.path());
        assert_eq!(unsettled(&unreachable).await, 0);
        unreachable.record_accepted(&snapshot, true).unwrap();
        unreachable.jobs().push_front(snapshot.clone());
        assert_eq!(unsettled(&unreachable).await, 1, "its upload is running");

        // A new process has no memory of it, and storage cannot be asked.
        let restarted = service("127.0.0.1:1".parse().unwrap(), dir.path());
        assert_eq!(unsettled(&restarted).await, 1);
        let census = Arc::clone(&restarted);
        let blockers = tokio::task::spawn_blocking(move || census.retirement_blockers().unwrap());
        assert_eq!(
            blockers.await.unwrap().to_vec(),
            [pp_api::elastic::Blocker {
                reason: pp_api::elastic::BlockReason::BackupUnfinished,
                count: 1,
            }]
        );
        assert!(restarted.jobs().is_empty());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let missing = "<Error><Code>NoSuchKey</Code></Error>";
            let app = axum::Router::new()
                .fallback(move || async move { (axum::http::StatusCode::NOT_FOUND, missing) });
            axum::serve(listener, app).await.unwrap();
        });
        let restarted = service(address, dir.path());
        assert_eq!(unsettled(&restarted).await, 1, "a sent request can arrive");
        restarted
            .missing_publications
            .lock()
            .unwrap()
            .insert(id, Instant::now() - s3::PUBLICATION_GRACE);
        assert_eq!(unsettled(&restarted).await, 0);
        let given_up = restarted.jobs()[0].clone();
        assert_eq!(given_up.id, id);
        assert_eq!(given_up.status, BackupStatus::Failed);
        assert_eq!(unsettled(&restarted).await, 0);
        assert_eq!(restarted.jobs().len(), 1);
        assert!(restarted.retirement_blockers().unwrap().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_damaged_record_is_an_error_and_an_ended_backup_leaves_none() {
        let dir = tempfile::tempdir().unwrap();
        let service = service("127.0.0.1:1".parse().unwrap(), dir.path());
        let snapshot = manifest().summary(INITIAL_GENERATION);
        service.record_accepted(&snapshot, false).unwrap();
        service.forget_accepted(snapshot.id);
        service.forget_accepted(snapshot.id);
        assert!(service.retirement_blockers().unwrap().is_empty());
        let accepted = service.accepted_dir().unwrap();
        fs::write(accepted.join(".tmp123"), "{").unwrap();
        assert!(service.retirement_blockers().unwrap().is_empty());
        fs::write(accepted.join(snapshot.id.to_string()), "{").unwrap();
        assert!(service.retirement_blockers().is_err());
    }
}
