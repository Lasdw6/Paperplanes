//! The last backup of a sandbox that is being deleted.
//!
//! The delete removes the sandbox's disk, so the copy that was made for this backup is the
//! last one. It stays in a file until the backup is stored, also over a restart. Nothing
//! else waits for it: neither the delete nor the backups and restores of other sandboxes.

use super::{checks::write_record, *};
use pp_api::SandboxState;
use pp_vmm::{FINAL_DISK_PREFIX, SleepAway};
use std::{collections::HashSet, fs};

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

#[cfg(test)]
pub(super) type BeforeLoss = Box<dyn Fn(Uuid) + Send>;

/// Saved before the delete can go on.
#[derive(Deserialize, Serialize)]
struct Kept {
    /// Without disk blocks.
    manifest: Manifest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    placement: Option<CapturePlacement>,
    /// Missing if the sandbox slept in the storage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    disk: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    away: Option<SleepAway>,
}

impl Kept {
    fn owner(&self) -> Owner {
        owner(&self.manifest, self.placement.as_ref())
    }

    fn summary(&self) -> StateSnapshot {
        self.manifest.summary(generation(self.placement.as_ref()))
    }
}

fn owner(manifest: &Manifest, placement: Option<&CapturePlacement>) -> Owner {
    Owner {
        account: manifest.account_id.clone(),
        host: placement.map(|placement| placement.host_id.clone()),
    }
}

/// Saved before the disk of a backup is given up. After a restart this counts, and not the
/// kept disk that may still be there.
#[derive(Clone, Deserialize, Serialize)]
struct Lost {
    at_ms: u64,
    backup: StateSnapshot,
    owner: Owner,
}

impl Lost {
    fn new(backup: &StateSnapshot, owner: &Owner, error: BackupError) -> Self {
        let at_ms = pp_vmm::unix_millis().unwrap_or(backup.captured_at_ms);
        let mut backup = StateSnapshot {
            status: BackupStatus::Failed,
            error: Some(error),
            uploaded_bytes: None,
            restore_bytes: None,
            ..backup.clone()
        };
        if backup.captured_at_ms == 0 {
            backup.captured_at_ms = at_ms;
        }
        Self {
            at_ms,
            backup,
            owner: owner.clone(),
        }
    }

    /// An interrupted `rename_final` leaves two records of one disk, with different IDs.
    fn is_about(&self, kept: &Kept) -> bool {
        let (lost, kept) = (&self.backup, &kept.manifest);
        lost.id == kept.id
            || lost.source.id == kept.source.id && lost.captured_at_ms == kept.captured_at_ms
    }
}

/// The kept disks, and when to try them next.
#[derive(Default)]
pub(super) struct Finals {
    waiting: HashMap<Uuid, Waiting>,
    lost: HashMap<Uuid, Shown>,
    /// Nobody needs these files any more, but they could not be removed yet.
    leftovers: HashSet<Uuid>,
}

/// A lost backup, as the lists show it.
struct Shown {
    at_ms: u64,
    /// Unknown if the record of the kept disk is damaged.
    sandbox: Option<Uuid>,
    owner: Owner,
    /// It was given up, but an upload of it may have reached the storage before.
    may_be_stored: bool,
}

/// The cleanups that did not finish: how many, and when their last deletes are settled.
type Unfinished = (u32, Option<u64>);

struct Waiting {
    sandbox: Uuid,
    owner: Owner,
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
            owner: kept.owner(),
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

/// Saves a record, and the folders on the way to it.
fn save(dir: &Path, id: Uuid, record: &impl Serialize) -> io::Result<()> {
    write_record(dir, &id.to_string(), record)?;
    for folder in dir.ancestors().skip(1).take(2) {
        File::open(folder)?.sync_all()?;
    }
    Ok(())
}

/// A file is gone for good only once its folder is saved.
fn remove(path: &Path) -> io::Result<()> {
    let gone = |result: io::Result<()>| match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    };
    gone(fs::remove_file(path))?;
    let folder = path.parent().ok_or(io::ErrorKind::NotFound)?;
    gone(File::open(folder).and_then(|folder| folder.sync_all()))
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
        finals.lost.retain(|_, lost| recent(lost.at_ms));
        (finals.waiting.len() as u32, finals.lost.len() as u32)
    }

    /// Only what is recorded on disk. Damaged records of kept disks are shown as lost too,
    /// but nobody knows yet how those backups ended.
    pub(super) fn lost_final(&self, id: Uuid) -> bool {
        self.lost_dir()
            .is_some_and(|dir| dir.join(id.to_string()).exists())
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
        let owner = owner(&manifest, placement.as_ref());
        let generation = generation(placement.as_ref());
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
                self.final_backup_lost(&manifest.summary(generation), &owner, BackupError::Capture);
                return Err(BackupError::Capture);
            }
        };
        if layout.bytes > MAX_DISK_BYTES {
            self.final_backup_lost(&manifest.summary(generation), &owner, BackupError::Limit);
            return Err(BackupError::Limit);
        }
        (manifest.disk, manifest.captured_at_ms) = (layout, captured_at_ms);
        let mut summary = manifest.summary(generation);
        summary.status = BackupStatus::Pending;
        summary.uploaded_bytes = None;
        summary.restore_bytes = None;
        let room = match &disk {
            Captured::File(_) => vmm.has_free_disk(DEFAULT_SANDBOX_MIB),
            Captured::Away(_) => Ok(true),
        };
        match room {
            Ok(true) => {}
            Ok(false) => {
                tracing::error!(%sandbox, "no room to keep the disk for the final backup");
                self.final_backup_lost(&summary, &owner, BackupError::Capture);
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
                let ended = service.upload_final(&kept, disk.file(), false);
                service.final_backup_ended(&kept, ended);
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
        let saved = save(&dir, kept.manifest.id, kept).and_then(|()| {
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

    /// The disk goes first, because its record says where it is. What cannot be removed now
    /// is tried again.
    fn forget_final(&self, kept: &Kept) {
        let Some(dir) = self.finals_dir() else {
            return;
        };
        let id = kept.manifest.id;
        let disk = kept.disk.as_deref().map_or(Ok(()), remove);
        let removed = disk.and_then(|()| remove(&dir.join(id.to_string())));
        let mut finals = self.finals();
        if let Err(error) = removed {
            tracing::warn!(snapshot = %id, %error, "could not remove what a final backup left");
            finals.leftovers.insert(id);
        } else {
            finals.leftovers.remove(&id);
        }
    }

    fn remove_leftovers(&self) {
        let leftovers: Vec<_> = self.finals().leftovers.iter().copied().collect();
        for id in leftovers {
            let _files = self.change_final_files();
            match self.load_final(&id.to_string()) {
                Ok(kept) => self.forget_final(&kept),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    self.finals().leftovers.remove(&id);
                }
                Err(_) => {}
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
        let mut lost = Vec::new();
        for name in records(&lost_dir)? {
            let record: Option<Lost> =
                serde_json::from_reader(File::open(lost_dir.join(&name))?).ok();
            lost.push((name, record));
        }
        for name in records(&dir)? {
            let kept = match self.load_final(&name) {
                Ok(kept) => kept,
                Err(error) => {
                    tracing::error!(name, %error, "could not read the record of a final backup; its disk stays");
                    let shown = Shown {
                        at_ms: pp_vmm::unix_millis().unwrap_or(u64::MAX),
                        sandbox: None,
                        owner: Owner::default(),
                        may_be_stored: false,
                    };
                    let id = name.parse().unwrap_or_else(|_| Uuid::new_v4());
                    self.finals().lost.insert(id, shown);
                    continue;
                }
            };
            let given_up = lost.iter().any(|(id, record)| {
                *id == name || record.as_ref().is_some_and(|lost| lost.is_about(&kept))
            });
            let gone = match &kept.disk {
                Some(disk) => !disk.try_exists()?,
                None => false,
            };
            if given_up || gone {
                self.forget_final(&kept);
                continue;
            }
            let mut summary = kept.summary();
            summary.status = BackupStatus::Pending;
            summary.uploaded_bytes = None;
            summary.restore_bytes = None;
            self.jobs().push_back(summary);
            let waiting = Waiting::new(&kept, true);
            self.finals().waiting.insert(kept.manifest.id, waiting);
        }
        for (name, record) in lost {
            // The process stopped before it could do this.
            if let Ok(id) = name.parse() {
                self.forget_accepted(id);
            }
            if let Some(record) = record.filter(|lost| recent(lost.at_ms)) {
                self.show_loss(record);
            } else if self.finals().leftovers.is_empty() {
                // Until then it says that the files must not be uploaded.
                remove(&lost_dir.join(name))?;
            }
        }
        Ok(())
    }

    /// One after the other. Returns when nothing is due.
    pub(super) fn upload_finals(&self) {
        // Another thread is at it.
        let Ok(_worker) = self.final_worker.try_lock() else {
            return;
        };
        self.remove_leftovers();
        self.look_for_given_up();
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

    /// A backup that was given up can be stored all the same, if its upload was at the end.
    fn look_for_given_up(&self) {
        let unsure: Vec<_> = {
            let finals = self.finals();
            let unsure = finals.lost.iter().filter(|(_, lost)| lost.may_be_stored);
            unsure
                .filter_map(|(id, lost)| Some((*id, lost.owner.account.clone(), lost.sandbox?)))
                .collect()
        };
        for (id, account, sandbox) in unsure {
            if self.check_account(account.as_deref()).is_err() {
                continue;
            }
            match self.final_backup_stored(id, account.map(|_| sandbox)) {
                Ok(true) => {
                    let _files = self.change_final_files();
                    self.final_backup_found(id);
                }
                Ok(false) => {
                    if let Some(lost) = self.finals().lost.get_mut(&id) {
                        lost.may_be_stored = false;
                    }
                }
                // The next look asks again.
                Err(_) => return,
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
                self.try_later(id, BackupError::Capture, None);
                return;
            }
        };
        if let Err(error) = self.check_account(kept.manifest.account_id.as_deref()) {
            tracing::error!(snapshot = %id, sandbox = %kept.manifest.source.id, ?error,
                "the backup storage is not that of this final backup; its disk stays here");
            self.record(
                Err(BackupError::Incompatible),
                RecoveryErrorClass::Configuration,
            );
            self.try_later(id, BackupError::Incompatible, None);
            return;
        }
        if sent {
            let manifest = &kept.manifest;
            let source = manifest.account_id.as_ref().map(|_| manifest.source.id);
            match self.final_backup_stored(id, source) {
                Ok(true) => {
                    self.final_backup_ended(&kept, Ok(()));
                    return;
                }
                // The old ID can be fenced, or its upload can still arrive.
                Ok(false) => match self.rename_final(&mut kept) {
                    Ok(renamed) => id = renamed,
                    Err(error) => {
                        tracing::warn!(snapshot = %id, %error, "could not record the next try of a final backup");
                        self.try_later(id, BackupError::Capture, None);
                        return;
                    }
                },
                Err(error) => {
                    self.try_later(id, error, None);
                    return;
                }
            }
        }
        // A cleanup that ends during the upload must not be missed.
        let unfinished = self.unfinished_cleanups();
        match self.upload_final(&kept, file.as_mut(), true) {
            Err(error) if error != BackupError::Limit => self.try_later(id, error, unfinished),
            ended => self.final_backup_ended(&kept, ended),
        }
    }

    fn drop_final(&self, id: Uuid) {
        let _files = self.change_final_files();
        if self.finals().waiting.remove(&id).is_none() {
            return;
        }
        tracing::info!(snapshot = %id, "the disk of this final backup is gone");
        if let Some(dir) = self.finals_dir()
            && let Err(error) = remove(&dir.join(id.to_string()))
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

    /// Whoever holds this decides alone how a final backup ended.
    fn change_final_files(&self) -> std::sync::RwLockWriteGuard<'_, ()> {
        self.final_files
            .write()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// What is waiting or lost, after the last backups in `give_up` were recorded as lost.
    /// The list has only what belongs to `asked`, if that is given.
    pub(super) fn list_final_backups(
        &self,
        vmm: &dyn Vmm,
        asked: Option<&Owner>,
        give_up: Option<&GiveUp>,
    ) -> Result<FinalBackups, BackupError> {
        let given_up = match give_up {
            Some(which) => self.give_up_finals(vmm, which)?,
            None => 0,
        };
        let visible = |owner: &Owner| asked.is_none_or(|asked| asked == owner);
        let mut sandbox_ids: Vec<_> = {
            let finals = self.finals();
            finals
                .waiting
                .values()
                .filter(|final_| visible(&final_.owner))
                .map(|final_| final_.sandbox)
                .collect()
        };
        sandbox_ids.sort_unstable();
        let mut lost_sandbox_ids: Vec<_> = {
            let finals = self.finals();
            let lost = finals.lost.values();
            lost.filter(|lost| recent(lost.at_ms) && visible(&lost.owner))
                .filter_map(|lost| lost.sandbox)
                .collect()
        };
        lost_sandbox_ids.sort_unstable();
        lost_sandbox_ids.dedup();
        Ok(FinalBackups {
            waiting: sandbox_ids.len() as u32,
            given_up,
            sandbox_ids,
            lost_sandbox_ids,
        })
    }

    fn give_up_finals(&self, vmm: &dyn Vmm, which: &GiveUp) -> Result<u32, BackupError> {
        let _files = self.change_final_files();
        let chosen: Vec<_> = {
            let finals = self.finals();
            let chosen = finals.waiting.iter().filter(|(_, waiting)| match which {
                GiveUp::All => true,
                GiveUp::Sandboxes(ids) => ids.contains(&waiting.sandbox),
            });
            let chosen = chosen.map(|(id, waiting)| (*id, waiting.owner.clone()));
            chosen.collect()
        };
        for (id, owner) in &chosen {
            let kept = self.load_final(&id.to_string());
            let job = self.jobs().iter().find(|job| job.id == *id).cloned();
            let summary = job.or_else(|| Some(kept.as_ref().ok()?.summary()));
            #[cfg(test)]
            if let Some(before_loss) = &*self.before_loss.lock().unwrap() {
                before_loss(*id);
            }
            if let Some(summary) = summary {
                // First of all, so that no restart uploads it. An upload that is running
                // ends at its next block.
                let lost = Lost::new(&summary, owner, BackupError::GivenUp);
                self.save_loss(&lost).map_err(|error| {
                    tracing::error!(snapshot = %id, %error, "could not record that a final backup was given up; it stays");
                    BackupError::Capture
                })?;
                self.finals().waiting.remove(id);
                self.show_loss(lost);
                self.record_missed_final_capture();
            } else {
                self.finals().waiting.remove(id);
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
        if *which == GiveUp::All {
            // Also what nobody can read any more.
            given_up += vmm.final_disks(true).map_err(|_| BackupError::Capture)?;
            if let Some(dir) = self.finals_dir() {
                for name in records(&dir).map_err(|_| BackupError::Capture)? {
                    remove(&dir.join(name)).map_err(|_| BackupError::Capture)?;
                }
            }
        }
        Ok(given_up)
    }

    fn final_backup_stored(&self, id: Uuid, source: Option<Uuid>) -> Result<bool, BackupError> {
        match Handle::current().block_on(self.store()?.manifest(id, source)) {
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
        remove(&dir.join(old.to_string()))?;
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
        kept: &Kept,
        file: Option<&mut File>,
        waits: bool,
    ) -> Result<(), BackupError> {
        let _one_at_a_time = self
            .final_upload
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut manifest = kept.manifest.clone();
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
        // An unchanged disk gets its own backup too. An older one can be deleted before
        // this disk is, or soon after.
        let reuse = false;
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

    /// Stored, or lost because there is no next try. The storage has the last word: what it
    /// has is stored, also if somebody gave it up during the upload.
    fn final_backup_ended(&self, kept: &Kept, ended: Result<(), BackupError>) {
        let _files = self.change_final_files();
        let id = kept.manifest.id;
        self.finals().waiting.remove(&id);
        match ended {
            Ok(()) => self.final_backup_found(id),
            Err(error) => {
                if !self.finals().lost.contains_key(&id) {
                    self.final_backup_lost(&kept.summary(), &kept.owner(), error);
                }
            }
        }
        self.forget_final(kept);
        self.forget_accepted(id);
    }

    /// The caller holds `change_final_files`.
    fn final_backup_found(&self, id: Uuid) {
        // It was given up just before.
        if self.finals().lost.remove(&id).is_some()
            && let Some(dir) = self.lost_dir()
            && let Err(error) = remove(&dir.join(id.to_string()))
        {
            tracing::warn!(snapshot = %id, %error, "could not remove the record of a lost final backup");
        }
        self.jobs().retain(|job| job.id != id);
        tracing::info!(snapshot = %id, "final backup stored");
    }

    /// `unfinished`: the cleanups that did not finish, as known before the upload.
    fn try_later(&self, id: Uuid, error: BackupError, unfinished: Option<Unfinished>) {
        // It can have ended already, also between two looks at the storage.
        let nothing_open = self
            .unfinished_cleanups()
            .is_some_and(|(open, _)| open == 0);
        let mut finals = self.finals();
        let Some(waiting) = finals.waiting.get_mut(&id) else {
            return;
        };
        let pause = match error {
            BackupError::UnfinishedCleanup if !nothing_open => WAIT_FOR_CLEANUP,
            BackupError::Incompatible => LAST_RETRY,
            _ => (FIRST_RETRY * (1 << waiting.tries.min(4))).min(LAST_RETRY),
        };
        // If nobody has looked at the storage yet, the first look is a change.
        waiting.refused_for = (error == BackupError::UnfinishedCleanup)
            .then(|| unfinished.unwrap_or((u32::MAX, None)));
        waiting.next = Instant::now() + pause;
        waiting.tries += 1;
        // These come before the backup is published.
        waiting.sent |= !matches!(
            error,
            BackupError::UnfinishedCleanup | BackupError::Busy | BackupError::Incompatible
        );
        tracing::warn!(snapshot = %id, ?error, retry_seconds = pause.as_secs(),
            "final backup not stored yet; its disk is kept");
    }

    /// The customer sees this in the list of backups and in backup health.
    fn final_backup_lost(&self, backup: &StateSnapshot, owner: &Owner, error: BackupError) {
        let lost = Lost::new(backup, owner, error);
        if let Err(error) = self.save_loss(&lost) {
            tracing::error!(%error, "could not record a lost final backup; a restart hides it");
        }
        self.show_loss(lost);
        self.record_missed_final_capture();
    }

    fn save_loss(&self, lost: &Lost) -> io::Result<()> {
        self.lost_dir()
            .map_or(Ok(()), |dir| save(&dir, lost.backup.id, lost))
    }

    fn show_loss(&self, lost: Lost) {
        let Lost {
            at_ms,
            backup,
            owner,
        } = lost;
        tracing::error!(sandbox = %backup.source.id, snapshot = %backup.id, error = ?backup.error, "final backup lost");
        let shown = Shown {
            at_ms,
            sandbox: Some(backup.source.id),
            owner,
            may_be_stored: backup.error == Some(BackupError::GivenUp),
        };
        self.finals().lost.insert(backup.id, shown);
        let mut jobs = self.jobs();
        jobs.retain(|job| job.id != backup.id);
        jobs.push_front(backup);
    }
}

#[cfg(test)]
mod tests;
