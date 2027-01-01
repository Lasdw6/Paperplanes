//! The last backup of a sandbox that is being deleted.
//!
//! The delete removes the sandbox's disk, so the copy that was made for this backup is the
//! last one. It stays in a file until the backup is stored, also over a restart. Nothing
//! else waits for it: neither the delete nor the backups and restores of other sandboxes.

use super::{checks::write_record, *};
use pp_api::SandboxState;
use pp_vmm::{FINAL_DISK_PREFIX, SleepAway};
use std::fs;

pub(super) const DIRECTORY: &str = "final";
/// Backups that will never be stored, so that a restart does not hide them.
pub(super) const LOST_DIRECTORY: &str = "lost";
const SHOW_LOST_MS: u64 = 7 * 24 * 60 * 60 * 1000;
const FIRST_RETRY: Duration = Duration::from_secs(60);
const LAST_RETRY: Duration = Duration::from_secs(10 * 60);
/// Every try reads the whole disk again before it knows that it still has to wait. So it
/// waits until a cleanup has ended, and this long if the storage does not say so.
const WAIT_FOR_CLEANUP: Duration = Duration::from_secs(24 * 60 * 60);
/// Between two uploads, so that a cleanup finds its turn too.
const GAP: Duration = Duration::from_millis(if cfg!(test) { 300 } else { 5000 });
const WAIT: Duration = Duration::from_millis(200);
/// The server must still have room for another sandbox of the default size.
const DEFAULT_SANDBOX_MIB: u64 = 4096;
const LONGEST_LIST_OF_JOBS: usize = 128;

/// Saved before the delete can go on.
#[derive(Deserialize, Serialize)]
struct Kept {
    /// Without disk blocks.
    manifest: Manifest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    placement: Option<CapturePlacement>,
    reuse_unchanged: bool,
    /// Missing if the sandbox slept in the storage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    disk: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    away: Option<SleepAway>,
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

/// The cleanups that did not finish: how many, and when their last deletes are settled.
type Unfinished = (u32, Option<u64>);

struct Waiting {
    sandbox: Uuid,
    /// Its disk is only in the storage.
    away: bool,
    /// The cleanups of which one may still delete a block of this backup.
    refused_for: Option<Unfinished>,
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
            sandbox: kept.manifest.source.id,
            away: kept.away.is_some(),
            refused_for: None,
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

    /// The copy of this sleeping sandbox is needed for a backup that is not stored yet.
    pub(super) fn final_needs_copy(&self, sandbox: Uuid) -> bool {
        let finals = self.finals();
        let mut waiting = finals.waiting.values();
        waiting.any(|final_| final_.away && final_.sandbox == sandbox)
    }

    /// Drops the oldest jobs, but none whose disk is kept.
    pub(super) fn shorten(&self, jobs: &mut VecDeque<StateSnapshot>) {
        let finals = self.finals();
        let mut left = LONGEST_LIST_OF_JOBS;
        jobs.retain(|job| {
            let fits = left > 0;
            left = left.saturating_sub(1);
            fits || finals.waiting.contains_key(&job.id)
        });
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
        let (mut disk, layout, captured_at_ms) = match self.capture_source(vmm, sandbox) {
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
        let room = match &disk {
            Captured::File(_) => vmm.has_free_disk(DEFAULT_SANDBOX_MIB),
            Captured::Away(_) => Ok(true),
        };
        match room {
            Ok(true) => {}
            Ok(false) => {
                tracing::error!(%sandbox, "no room to keep the disk for the final backup");
                self.final_backup_lost(&summary, BackupError::Capture);
                return Err(BackupError::Capture);
            }
            // Better too many copies than a lost one.
            Err(error) => tracing::warn!(%error, "could not read the free disk room"),
        }
        if options.remember
            && let Err(error) = self.record_accepted(&summary, manifest.account_id.is_some())
        {
            // The record of the kept disk says the same.
            tracing::warn!(%sandbox, ?error, "could not record that the final backup was accepted");
        }
        let (file, away) = match &disk {
            Captured::File(disk) => (Some(disk.file.path()), None),
            Captured::Away(away) => (None, Some(away.clone())),
        };
        let kept = Kept {
            disk: file.map(|file| file.with_file_name(format!("{FINAL_DISK_PREFIX}{id}"))),
            away,
            manifest,
            placement,
            reuse_unchanged: options.reuse_unchanged,
        };
        let service = Arc::clone(self);
        let files = self.final_files();
        let saved = self.keep(&kept, &disk);
        self.jobs().push_front(summary.clone());
        if saved.is_ok() {
            self.finals().waiting.insert(id, Waiting::new(&kept, false));
        }
        drop(files);
        if let Err(error) = saved {
            tracing::error!(%sandbox, %error, "could not keep the disk for the final backup; there is only one try");
            tokio::task::spawn_blocking(move || {
                let ended = service.upload_final(kept, disk.file(), false);
                service.final_backup_ended(id, ended, true);
            });
        } else {
            tokio::task::spawn_blocking(move || service.upload_finals());
        }
        Ok(Reply::Snapshot(summary))
    }

    fn keep(&self, kept: &Kept, staged: &Captured) -> io::Result<()> {
        let dir = self.finals_dir().ok_or(io::ErrorKind::NotFound)?;
        if let Captured::File(staged) = staged {
            staged.file.as_file().sync_all()?;
        }
        let saved = write_record(&dir, &kept.manifest.id.to_string(), kept)
            .and_then(|()| File::open(dir.parent().expect("inside the checks"))?.sync_all())
            .and_then(|()| {
                let (Captured::File(staged), Some(disk)) = (staged, &kept.disk) else {
                    return Ok(());
                };
                fs::hard_link(staged.file.path(), disk)?;
                File::open(disk.parent().ok_or(io::ErrorKind::NotFound)?)?.sync_all()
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
        let record = dir.join(kept.manifest.id.to_string());
        for path in kept.disk.iter().chain([&record]) {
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
                    let id = name.parse().unwrap_or_else(|_| Uuid::new_v4());
                    self.finals().lost.insert(id, now);
                    continue;
                }
            };
            if let Some(disk) = &kept.disk
                && !disk.try_exists()?
            {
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
        while self.due_final().is_some() {
            if !self.wait_for_others() {
                return;
            }
            // It could have been given up in the meantime.
            if let Some((id, sent)) = self.due_final() {
                self.try_final(id, sent);
                self.pause_finals();
            }
        }
    }

    fn due_final(&self) -> Option<(Uuid, bool)> {
        let unfinished = self.unfinished_cleanups();
        let now = Instant::now();
        let finals = self.finals();
        let due = finals.waiting.iter().filter(|(_, waiting)| {
            let ended = waiting.refused_for.is_some() && unfinished.is_some();
            waiting.next <= now || ended && waiting.refused_for != unfinished
        });
        due.min_by_key(|(_, waiting)| waiting.next)
            .map(|(id, waiting)| (*id, waiting.sent))
    }

    /// From the last successful look at the storage.
    fn unfinished_cleanups(&self) -> Option<Unfinished> {
        let recovery = self
            .recovery
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        match &recovery.coordination {
            Some(Ok(seen)) => Some((seen.unfinished_cleanups, seen.deletes_settle_at_ms)),
            _ => None,
        }
    }

    /// Other backups and restores never ask for a turn that a final backup has. It waits
    /// for them instead. Returns false if this process stops.
    fn wait_for_others(&self) -> bool {
        while !self.stopping.load(Ordering::Acquire) {
            if self.transfer.available_permits() != 0 {
                return true;
            }
            thread::sleep(WAIT);
        }
        false
    }

    fn pause_finals(&self) {
        let until = Instant::now() + GAP;
        while !self.stopping.load(Ordering::Acquire)
            && let Some(left) = until.checked_duration_since(Instant::now())
        {
            thread::sleep(left.min(WAIT));
        }
    }

    fn try_final(&self, mut id: Uuid, sent: bool) {
        let kept = self.load_final(&id.to_string()).and_then(|kept| {
            let file = kept.disk.as_ref().map(File::open).transpose()?;
            Ok((kept, file))
        });
        let (mut kept, mut file) = match kept {
            Ok(kept) => kept,
            // A crash during `rename_final` leaves two records of one disk. The other one
            // has been stored, or this one was given up.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.drop_final(id);
                return;
            }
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
        let ended = self.upload_final(kept, file.as_mut(), true);
        if matches!(ended, Ok(()) | Err(BackupError::Limit))
            && let Ok(kept) = self.load_final(&id.to_string())
        {
            self.forget_final(&kept);
        }
        self.final_backup_ended(id, ended, ended == Err(BackupError::Limit));
    }

    fn drop_final(&self, id: Uuid) {
        let _files = self.final_files();
        if self.finals().waiting.remove(&id).is_none() {
            return;
        }
        tracing::info!(snapshot = %id, "the disk of this final backup is gone");
        if let Some(dir) = self.finals_dir()
            && let Err(error) = fs::remove_file(dir.join(id.to_string()))
            && error.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(snapshot = %id, %error, "could not remove the record of a final backup");
        }
        self.jobs().retain(|job| job.id != id);
        self.forget_accepted(id);
    }

    fn final_files(&self) -> std::sync::RwLockReadGuard<'_, ()> {
        self.final_files
            .read()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// What is waiting, after the last backups in `give_up` were recorded as lost.
    pub(super) fn list_final_backups(
        &self,
        vmm: &dyn Vmm,
        give_up: Option<GiveUp>,
    ) -> Result<FinalBackups, BackupError> {
        let given_up = match give_up {
            Some(which) => self.give_up_finals(vmm, which)?,
            None => 0,
        };
        let mut sandbox_ids: Vec<_> = {
            let finals = self.finals();
            finals
                .waiting
                .values()
                .map(|final_| final_.sandbox)
                .collect()
        };
        sandbox_ids.sort_unstable();
        Ok(FinalBackups {
            waiting: sandbox_ids.len() as u32,
            given_up,
            sandbox_ids,
        })
    }

    fn give_up_finals(&self, vmm: &dyn Vmm, which: GiveUp) -> Result<u32, BackupError> {
        let _files = self
            .final_files
            .write()
            .unwrap_or_else(|error| error.into_inner());
        let chosen: Vec<_> = {
            let finals = self.finals();
            let chosen = finals.waiting.iter().filter(|(_, waiting)| match which {
                GiveUp::All => true,
                GiveUp::Sandbox(id) => waiting.sandbox == id,
            });
            chosen.map(|(id, _)| *id).collect()
        };
        for id in &chosen {
            // The loss is recorded first. An upload that is running ends at its next block.
            let kept = self.load_final(&id.to_string());
            let job = self.jobs().iter().find(|job| job.id == *id).cloned();
            let summary = job.or_else(|| Some(kept.as_ref().ok()?.manifest.summary()));
            self.finals().waiting.remove(id);
            if let Some(summary) = summary {
                self.final_backup_lost(&summary, BackupError::GivenUp);
            }
            match kept {
                Ok(kept) => self.forget_final(&kept),
                Err(error) => {
                    tracing::warn!(snapshot = %id, %error, "could not read the record of a final backup that was given up");
                }
            }
            self.forget_accepted(*id);
        }
        let mut given_up = chosen.len() as u32;
        if which == GiveUp::All {
            // Also what nobody can read any more.
            given_up += vmm.final_disks(true).map_err(|_| BackupError::Capture)?;
            if let Some(dir) = self.finals_dir() {
                for name in records(&dir).map_err(|_| BackupError::Capture)? {
                    fs::remove_file(dir.join(name)).map_err(|_| BackupError::Capture)?;
                }
            }
        }
        Ok(given_up)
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
        let _files = self.final_files();
        if !self.keeps_final(old) {
            return Err(io::ErrorKind::NotFound.into());
        }
        kept.manifest.id = new;
        // A crash in between leaves two records of one disk. The one that is stored first
        // takes the disk with it, and then `try_final` forgets the other.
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

    /// `waits`: it can be given up, and there is another try.
    fn upload_final(
        &self,
        kept: Kept,
        file: Option<&mut File>,
        waits: bool,
    ) -> Result<(), BackupError> {
        let _one_at_a_time = self
            .final_upload
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut manifest = kept.manifest;
        let (id, deadline) = (manifest.id, Instant::now() + MAX_TRANSFER);
        let may_go_on = || loop {
            if self.stopping.load(Ordering::Acquire)
                || Instant::now() >= deadline
                || waits && !self.keeps_final(id)
            {
                return Err(BackupError::Busy);
            }
            if self.transfer.available_permits() != 0 {
                return Ok(());
            }
            thread::sleep(WAIT);
        };
        may_go_on()?;
        let base = self.bases().take(manifest.source.id);
        let placement = kept.placement.as_ref();
        let reuse = kept.reuse_unchanged;
        let manifest = &mut manifest;
        match (file, &kept.away) {
            (Some(file), _) => {
                let (disk, base) = (Disk::File(file), base.as_ref());
                self.complete_capture_while(&may_go_on, disk, manifest, base, placement, reuse)
            }
            (None, Some(away)) => self.back_up_copy(&may_go_on, away, manifest, placement, reuse),
            (None, None) => Err(BackupError::Capture),
        }
        .map(drop)
    }

    /// `over`: there is no next try.
    fn final_backup_ended(&self, id: Uuid, ended: Result<(), BackupError>, over: bool) {
        let unfinished = self.unfinished_cleanups();
        match ended {
            Ok(()) => {
                // It was given up just before.
                if self.finals().lost.remove(&id).is_some()
                    && let Some(dir) = self.lost_dir()
                {
                    let _ = fs::remove_file(dir.join(id.to_string()));
                }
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
                waiting.refused_for = (error == BackupError::UnfinishedCleanup)
                    .then(|| unfinished.unwrap_or_default());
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
