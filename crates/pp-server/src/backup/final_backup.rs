//! The last backup of a sandbox that is being deleted.
//!
//! The delete removes the sandbox's disk, so the copy that was made for this backup is the
//! last one. It stays in a file until the backup is stored, also over a restart. Nothing
//! else waits for it: neither the delete nor the backups of other sandboxes.

use super::{checks::write_record, *};
use pp_api::SandboxState;
use std::fs;

pub(super) const DIRECTORY: &str = "final";
/// Backups that will never be stored, so that a restart does not hide them.
pub(super) const LOST_DIRECTORY: &str = "lost";
const SHOW_LOST_MS: u64 = 7 * 24 * 60 * 60 * 1000;
const FIRST_RETRY: Duration = Duration::from_secs(60);
const LAST_RETRY: Duration = Duration::from_secs(10 * 60);
/// Every try reads the whole disk again before it knows that it still has to wait.
const WAIT_FOR_CLEANUP: Duration = Duration::from_secs(60 * 60);

/// Saved before the delete can go on.
#[derive(Deserialize, Serialize)]
struct Kept {
    /// Without disk blocks.
    manifest: Manifest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    placement: Option<CapturePlacement>,
    reuse_unchanged: bool,
    disk: PathBuf,
}

#[derive(Deserialize, Serialize)]
struct Lost {
    at_ms: u64,
    backup: StateSnapshot,
}

/// The kept disks, and when to try them next.
#[derive(Default)]
pub(super) struct Finals {
    waiting: HashMap<Uuid, Waiting>,
    /// When each one was lost.
    lost: HashMap<Uuid, u64>,
}

struct Waiting {
    /// The sandbox was stopped, so its disk cannot have changed since.
    stopped: Option<(Uuid, Option<NonZeroU64>)>,
    next: Instant,
    tries: u32,
    /// An upload under this ID may have reached the storage.
    sent: bool,
}

impl Waiting {
    fn new(kept: &Kept, sent: bool) -> Self {
        Self {
            stopped: stopped(&kept.manifest, kept.placement.as_ref()),
            next: Instant::now(),
            tries: 0,
            sent,
        }
    }
}

fn stopped(
    manifest: &Manifest,
    placement: Option<&CapturePlacement>,
) -> Option<(Uuid, Option<NonZeroU64>)> {
    let source = &manifest.source;
    (source.state == SandboxState::Dead)
        .then(|| (source.id, placement.map(|placement| placement.generation)))
}

fn recent(at_ms: u64) -> bool {
    pp_vmm::unix_millis().is_ok_and(|now| now.saturating_sub(at_ms) < SHOW_LOST_MS)
}

/// Names of finished records. A dotfile is one that was never finished.
fn records(dir: &Path) -> io::Result<Vec<String>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let names = entries.map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()));
    names
        .filter(|name| name.as_ref().map_or(true, |name| !name.starts_with('.')))
        .collect()
}

impl BackupService {
    fn finals(&self) -> std::sync::MutexGuard<'_, Finals> {
        self.finals
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    fn finals_dir(&self) -> Option<PathBuf> {
        Some(self.checks_dir.as_deref()?.join(DIRECTORY))
    }

    fn lost_dir(&self) -> Option<PathBuf> {
        Some(self.checks_dir.as_deref()?.join(LOST_DIRECTORY))
    }

    /// Final backups that are not stored yet, and those of the last days that never will be.
    pub(super) fn final_backups(&self) -> (u32, u32) {
        let mut finals = self.finals();
        finals.lost.retain(|_, at_ms| recent(*at_ms));
        (finals.waiting.len() as u32, finals.lost.len() as u32)
    }

    pub(super) fn keeps_final(&self, id: Uuid) -> bool {
        self.finals().waiting.contains_key(&id)
    }

    /// Copies the disk and answers. The upload needs its turn, the copy does not.
    pub(super) fn capture_final(
        self: &Arc<Self>,
        vmm: &dyn Vmm,
        mut manifest: Manifest,
        placement: Option<CapturePlacement>,
        options: &CaptureOptions,
    ) -> Result<Reply, BackupError> {
        let (id, sandbox) = (manifest.id, manifest.source.id);
        {
            let access = self
                .disk_access
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if access.deleting.contains_key(&sandbox) || access.capture == Some(sandbox) {
                return Ok(Reply::CaptureBusy);
            }
        }
        if let Some(placement) = &placement {
            vmm.check_placement_capture(sandbox, placement.generation.get())
                .map_err(|_| BackupError::Busy)?;
        }
        if let Some(disk) = stopped(&manifest, placement.as_ref()) {
            let finals = self.finals();
            let mut waiting = finals.waiting.iter();
            let same = waiting.find(|(_, waiting)| waiting.stopped == Some(disk));
            let kept = same.map(|(id, _)| *id);
            drop(finals);
            if let Some(job) =
                kept.and_then(|id| self.jobs().iter().find(|job| job.id == id).cloned())
            {
                return Ok(Reply::Snapshot(job));
            }
        }
        let (mut disk, layout, captured_at_ms) = match vmm.capture_disk(sandbox) {
            Ok(captured) => captured,
            Err(VmmError::SleepBusy) => return Ok(Reply::CaptureBusy),
            Err(error) => {
                tracing::error!(%sandbox, %error, "could not copy the disk for the final backup");
                self.final_backup_lost(&manifest.summary(), BackupError::Capture);
                return Err(BackupError::Capture);
            }
        };
        if layout.bytes > MAX_DISK_BYTES {
            self.final_backup_lost(&manifest.summary(), BackupError::Limit);
            return Err(BackupError::Limit);
        }
        (manifest.disk, manifest.captured_at_ms) = (layout, captured_at_ms);
        let mut summary = manifest.summary();
        summary.status = BackupStatus::Pending;
        summary.uploaded_bytes = None;
        if options.remember {
            self.record_accepted(&summary, manifest.account_id.is_some())?;
        }
        let kept = Kept {
            disk: disk.file.path().with_file_name(format!("final-{id}")),
            manifest,
            placement,
            reuse_unchanged: options.reuse_unchanged,
        };
        let saved = self.keep(&kept, disk.file.path(), disk.file.as_file());
        self.jobs().push_front(summary.clone());
        let service = Arc::clone(self);
        if let Err(error) = saved {
            tracing::error!(%sandbox, %error, "could not keep the disk for the final backup; there is only one try");
            tokio::task::spawn_blocking(move || {
                let ended = service.upload_final(kept, disk.file.as_file_mut());
                service.final_backup_ended(id, ended, true);
            });
        } else {
            self.finals().waiting.insert(id, Waiting::new(&kept, false));
            tokio::task::spawn_blocking(move || service.upload_finals());
        }
        Ok(Reply::Snapshot(summary))
    }

    fn keep(&self, kept: &Kept, staged: &Path, file: &File) -> io::Result<()> {
        let dir = self.finals_dir().ok_or(io::ErrorKind::NotFound)?;
        file.sync_all()?;
        let saved = write_record(&dir, &kept.manifest.id.to_string(), kept)
            .and_then(|()| File::open(dir.parent().expect("inside the checks"))?.sync_all())
            .and_then(|()| {
                fs::hard_link(staged, &kept.disk)?;
                File::open(kept.disk.parent().ok_or(io::ErrorKind::NotFound)?)?.sync_all()
            });
        if saved.is_err() {
            self.forget_final(kept);
        }
        saved
    }

    /// The disk goes first. A record without one is from a delete that never got an answer.
    fn forget_final(&self, kept: &Kept) {
        let Some(dir) = self.finals_dir() else {
            return;
        };
        for path in [&kept.disk, &dir.join(kept.manifest.id.to_string())] {
            if let Err(error) = fs::remove_file(path)
                && error.kind() != io::ErrorKind::NotFound
            {
                tracing::warn!(path = %path.display(), %error, "could not remove what a final backup left");
                return;
            }
        }
    }

    fn load_final(&self, id: &str) -> io::Result<Kept> {
        let dir = self.finals_dir().ok_or(io::ErrorKind::NotFound)?;
        serde_json::from_reader(File::open(dir.join(id))?).map_err(Into::into)
    }

    /// What an earlier process could not store.
    pub(super) fn find_final_backups(&self) -> io::Result<()> {
        let (Some(dir), Some(lost_dir)) = (self.finals_dir(), self.lost_dir()) else {
            return Ok(());
        };
        for name in records(&lost_dir)? {
            self.find_lost(&lost_dir.join(name))?;
        }
        for name in records(&dir)? {
            let kept = match self.load_final(&name) {
                Ok(kept) => kept,
                Err(error) => {
                    tracing::error!(name, %error, "could not read the record of a final backup; its disk stays");
                    let now = pp_vmm::unix_millis().unwrap_or(u64::MAX);
                    self.finals().lost.insert(Uuid::new_v4(), now);
                    continue;
                }
            };
            if !kept.disk.try_exists()? {
                self.forget_final(&kept);
                continue;
            }
            let mut summary = kept.manifest.summary();
            summary.status = BackupStatus::Pending;
            summary.uploaded_bytes = None;
            self.jobs().push_back(summary);
            let waiting = Waiting::new(&kept, true);
            self.finals().waiting.insert(kept.manifest.id, waiting);
        }
        Ok(())
    }

    fn find_lost(&self, path: &Path) -> io::Result<()> {
        let lost: Option<Lost> = serde_json::from_reader(File::open(path)?).ok();
        let Some(lost) = lost.filter(|lost| recent(lost.at_ms)) else {
            return fs::remove_file(path);
        };
        self.finals().lost.insert(lost.backup.id, lost.at_ms);
        self.jobs().push_back(lost.backup);
        Ok(())
    }

    /// One after the other. Returns when nothing is due.
    pub(super) fn upload_finals(&self) {
        // Another thread is at it.
        let Ok(_worker) = self.final_worker.try_lock() else {
            return;
        };
        while !self.stopping.load(Ordering::Acquire) {
            let now = Instant::now();
            let due = {
                let finals = self.finals();
                let due = finals
                    .waiting
                    .iter()
                    .filter(|(_, waiting)| waiting.next <= now);
                due.min_by_key(|(_, waiting)| waiting.next)
                    .map(|(id, waiting)| (*id, waiting.sent))
            };
            let Some((id, sent)) = due else {
                return;
            };
            self.try_final(id, sent);
        }
    }

    fn try_final(&self, mut id: Uuid, sent: bool) {
        let kept = self.load_final(&id.to_string()).and_then(|kept| {
            let file = File::open(&kept.disk)?;
            Ok((kept, file))
        });
        let (mut kept, mut file) = match kept {
            Ok(kept) => kept,
            Err(error) => {
                tracing::error!(snapshot = %id, %error, "could not read the disk of a final backup");
                self.final_backup_ended(id, Err(BackupError::Capture), false);
                return;
            }
        };
        if sent {
            match self.final_backup_stored(&kept.manifest) {
                Ok(true) => {
                    self.forget_final(&kept);
                    self.final_backup_ended(id, Ok(()), false);
                    return;
                }
                // The old ID can be fenced, or its upload can still arrive.
                Ok(false) => match self.rename_final(&mut kept) {
                    Ok(renamed) => id = renamed,
                    Err(error) => {
                        tracing::warn!(snapshot = %id, %error, "could not record the next try of a final backup");
                        self.final_backup_ended(id, Err(BackupError::Capture), false);
                        return;
                    }
                },
                Err(error) => {
                    self.final_backup_ended(id, Err(error), false);
                    return;
                }
            }
        }
        let ended = self.upload_final(kept, &mut file);
        if matches!(ended, Ok(()) | Err(BackupError::Limit))
            && let Ok(kept) = self.load_final(&id.to_string())
        {
            self.forget_final(&kept);
        }
        self.final_backup_ended(id, ended, ended == Err(BackupError::Limit));
    }

    fn final_backup_stored(&self, manifest: &Manifest) -> Result<bool, BackupError> {
        let source = manifest.account_id.as_ref().map(|_| manifest.source.id);
        match Handle::current().block_on(self.store()?.manifest(manifest.id, source)) {
            Ok(_) => Ok(true),
            Err(BackupError::Missing) => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn rename_final(&self, kept: &mut Kept) -> io::Result<Uuid> {
        let dir = self.finals_dir().ok_or(io::ErrorKind::NotFound)?;
        let (old, new) = (kept.manifest.id, Uuid::new_v4());
        kept.manifest.id = new;
        // A crash in between leaves two records of one disk, and at worst two backups.
        write_record(&dir, &new.to_string(), kept)?;
        fs::remove_file(dir.join(old.to_string()))?;
        let mut finals = self.finals();
        if let Some(waiting) = finals.waiting.remove(&old) {
            finals.waiting.insert(new, waiting);
        }
        drop(finals);
        if let Some(job) = self.jobs().iter_mut().find(|job| job.id == old) {
            job.id = new;
        }
        self.forget_accepted(old);
        Ok(new)
    }

    fn upload_final(&self, kept: Kept, file: &mut File) -> Result<(), BackupError> {
        let Ok(_turn) = Handle::current().block_on(Arc::clone(&self.transfer).acquire_owned())
        else {
            return Err(BackupError::Busy);
        };
        let mut manifest = kept.manifest;
        let base = self.bases().take(manifest.source.id);
        let placement = kept.placement.as_ref();
        self.complete_capture(
            file,
            &mut manifest,
            base.as_ref(),
            placement,
            kept.reuse_unchanged,
        )
        .map(drop)
    }

    /// `over`: there is no next try.
    fn final_backup_ended(&self, id: Uuid, ended: Result<(), BackupError>, over: bool) {
        match ended {
            Ok(()) => {
                self.finals().waiting.remove(&id);
                self.jobs().retain(|job| job.id != id);
                self.forget_accepted(id);
                tracing::info!(snapshot = %id, "final backup stored");
            }
            Err(error) if over => {
                self.finals().waiting.remove(&id);
                let summary = self.jobs().iter().find(|job| job.id == id).cloned();
                if let Some(summary) = summary {
                    self.final_backup_lost(&summary, error);
                }
                self.forget_accepted(id);
            }
            Err(error) => {
                let mut finals = self.finals();
                let Some(waiting) = finals.waiting.get_mut(&id) else {
                    return;
                };
                let pause = match error {
                    BackupError::UnfinishedCleanup => WAIT_FOR_CLEANUP,
                    _ => (FIRST_RETRY * (1 << waiting.tries.min(4))).min(LAST_RETRY),
                };
                waiting.next = Instant::now() + pause;
                waiting.tries += 1;
                // These two come before the backup is published.
                waiting.sent |=
                    !matches!(error, BackupError::UnfinishedCleanup | BackupError::Busy);
                tracing::warn!(snapshot = %id, ?error, retry_seconds = pause.as_secs(),
                    "final backup not stored yet; its disk is kept");
            }
        }
    }

    /// The customer sees this in the list of backups and in backup health.
    fn final_backup_lost(&self, backup: &StateSnapshot, error: BackupError) {
        tracing::error!(sandbox = %backup.source.id, snapshot = %backup.id, ?error, "final backup lost");
        let at_ms = pp_vmm::unix_millis().unwrap_or(backup.captured_at_ms);
        let mut backup = StateSnapshot {
            status: BackupStatus::Failed,
            error: Some(error),
            uploaded_bytes: None,
            ..backup.clone()
        };
        if backup.captured_at_ms == 0 {
            backup.captured_at_ms = at_ms;
        }
        self.finals().lost.insert(backup.id, at_ms);
        self.record_missed_final_capture();
        let mut jobs = self.jobs();
        jobs.retain(|job| job.id != backup.id);
        jobs.push_front(backup.clone());
        drop(jobs);
        if let Some(dir) = self.lost_dir()
            && let Err(error) = write_record(&dir, &backup.id.to_string(), &Lost { at_ms, backup })
        {
            tracing::error!(%error, "could not record a lost final backup; a restart hides it");
        }
    }
}

#[cfg(test)]
mod tests;
