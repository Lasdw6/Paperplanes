//! Lets S3 hold the only copy of a sleep that counts, and brings it back for a wake.
//!
//! The server writes down what it is about to do before it asks S3, and S3 lets only one
//! server claim a copy. So at every moment at most one place can start the sandbox. Every
//! piece is checked before it is written, and nothing starts before all of them are here.

use super::{
    sleep_copy::{Claim, CopyFile, CopyFolder, PIECE, SavedMemory, SleepRecord, VERSION},
    *,
};
use pp_vmm::{ArrivingFiles, AwayStage, ReturnFailure, SleepAway, SleepCopyNote, SleepReturn};

/// Downloads at the same time. Wakes from the local disk have their own places.
pub(super) const AT_ONCE: usize = 2;
/// Wakes with somebody waiting get three quarters of the disk together. A restore gets one.
const RATE: u64 = 3;
/// How long a download waits for a storage that does not answer.
const PATIENCE: Duration = Duration::from_secs(if cfg!(test) { 5 } else { 60 });
const PAUSES: [Duration; 2] = [Duration::from_millis(250), Duration::from_secs(5)];
/// Failures that nobody asked about, for example of deleted sandboxes.
const MAX_KEPT: usize = 1024;
/// Shorter runs of zeros are stored.
const ZEROS: usize = 64 * 1024;

pub(super) enum Progress {
    Running,
    /// Told to the next one who asks, who then may try again.
    Failed(Failure),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Failure {
    Storage(ReturnFailure),
    /// The sandbox was deleted or expired, or this server could not store the files.
    Local,
}

impl From<ReturnFailure> for Failure {
    fn from(failure: ReturnFailure) -> Self {
        Self::Storage(failure)
    }
}

impl From<VmmError> for Failure {
    fn from(error: VmmError) -> Self {
        tracing::warn!(%error, "could not store a sandbox that comes back");
        Self::Local
    }
}

impl From<BackupError> for Failure {
    fn from(error: BackupError) -> Self {
        Self::Storage(match error {
            BackupError::Missing
            | BackupError::Corrupt
            | BackupError::Incompatible
            | BackupError::Limit => ReturnFailure::Damaged,
            _ => ReturnFailure::StorageUnavailable,
        })
    }
}

fn folder_of(sandbox: Uuid, away: &SleepAway) -> CopyFolder {
    CopyFolder {
        sandbox,
        generation: away.generation,
        copy: away.copy,
    }
}

fn is_running(returns: &HashMap<Uuid, Progress>, sandbox: Uuid) -> bool {
    matches!(returns.get(&sandbox), Some(Progress::Running))
}

fn confirm_left(vmm: &dyn Vmm, sandbox: Uuid, copy: Uuid) {
    if let Err(error) = vmm.confirm_sleep_left(sandbox, copy) {
        // A wake came first.
        tracing::debug!(%sandbox, %error, "the sandbox did not leave");
    }
}

impl BackupService {
    /// Gives up the files of a sleep that has a complete copy. This can take long, because
    /// S3 first proves that it has every byte. A wake finds the files as usual until then.
    /// After that, and until S3 confirmed the release, it has to claim the copy first.
    pub(super) fn leave(
        &self,
        vmm: &dyn Vmm,
        sandbox: Uuid,
        note: &SleepCopyNote,
    ) -> Result<(), BackupError> {
        let mut away = SleepAway {
            copy: note.copy,
            host_id: note.host_id.clone(),
            generation: note.generation,
            record_sha256: String::new(),
            claim: Uuid::new_v4(),
            stage: AwayStage::Leaving,
        };
        let folder = folder_of(sandbox, &away);
        let proven = |record: &str| {
            away.record_sha256 = record.to_owned();
            let left = vmm.leave_sleep(sandbox, note.parked_at_ms, &away);
            if let Err(error) = &left {
                tracing::debug!(%sandbox, %error, "sleeping sandbox stays on this server");
            }
            left.is_ok()
        };
        let store = self.store()?;
        Handle::current().block_on(store.release_sleep_copy(&folder, &note.host_id, proven))?;
        confirm_left(vmm, sandbox, note.copy);
        self.remove_left(vmm, sandbox, &away)
    }

    /// An earlier try got no answer, or the server stopped.
    pub(super) fn finish_leaving(
        &self,
        vmm: &dyn Vmm,
        sandbox: Uuid,
        away: &SleepAway,
    ) -> Result<(), BackupError> {
        if away.stage == AwayStage::Away {
            return self.remove_left(vmm, sandbox, away);
        }
        let folder = folder_of(sandbox, away);
        let store = self.store()?;
        let handle = Handle::current();
        if !handle.block_on(store.is_released(&folder, &away.record_sha256))? {
            let proven = |record: &str| record == away.record_sha256;
            handle.block_on(store.release_sleep_copy(&folder, &away.host_id, proven))?;
        }
        confirm_left(vmm, sandbox, away.copy);
        self.remove_left(vmm, sandbox, away)
    }

    /// Only now do the files here go. S3 said that it has the only copy, so no cleanup
    /// touches it. Still, every part of it is looked up once more.
    fn remove_left(
        &self,
        vmm: &dyn Vmm,
        sandbox: Uuid,
        away: &SleepAway,
    ) -> Result<(), BackupError> {
        let record = self.record_of_copy(sandbox, away)?;
        let folder = folder_of(sandbox, away);
        let store = self.store()?;
        if !Handle::current().block_on(store.sleep_copy_complete(&folder, &record))? {
            tracing::error!(%sandbox, copy = %away.copy,
                "a part of the only copy of a sleeping sandbox is gone; the files on this server stay");
            return Err(BackupError::Missing);
        }
        // A wake that is downloading now would have to begin again.
        let returns = self.sleep_returns();
        if is_running(&returns, sandbox) {
            return Ok(());
        }
        if let Err(error) = vmm.remove_left_files(sandbox, away.copy) {
            // A wake or a delete came first.
            tracing::debug!(%sandbox, %error, "the files of a sandbox that left stay for now");
            return Ok(());
        }
        // A disk that is kept to compare the next backup with would hold the same blocks.
        drop(self.bases().take(sandbox));
        Ok(())
    }

    /// A sandbox that is coming back has taken its room here again, so it does not count as
    /// away. No way back begins or ends while this looks.
    pub(crate) fn power_inventory(
        &self,
        vmm: &dyn Vmm,
    ) -> Result<pp_vmm::PowerInventory, VmmError> {
        let returns = self.sleep_returns();
        let mut inventory = vmm.power_inventory()?;
        inventory.away.retain(|id, _| !is_running(&returns, *id));
        Ok(inventory)
    }

    /// Ends once the sandbox can wake from files on this server. Until then it reports
    /// `SleepBusy`, and the download goes on without the caller.
    pub(crate) fn bring_back(self: &Arc<Self>, vmm: &dyn Vmm, id: Uuid) -> Result<(), VmmError> {
        if vmm.sleep_away(id)?.is_none() {
            return Ok(());
        }
        let mut returns = self.sleep_returns();
        match returns.get(&id) {
            Some(Progress::Running) => return Err(VmmError::SleepBusy),
            Some(Progress::Failed(failure)) => {
                let failure = *failure;
                returns.remove(&id);
                return Err(match failure {
                    Failure::Storage(failure) => VmmError::SleepReturn(failure),
                    Failure::Local => VmmError::SleepBusy,
                });
            }
            None => {}
        }
        let Ok(slot) = Arc::clone(&self.sleep_return_slots).try_acquire_owned() else {
            return Err(VmmError::SleepBusy);
        };
        if returns.len() >= MAX_KEPT {
            returns.retain(|_, progress| matches!(progress, Progress::Running));
        }
        returns.insert(id, Progress::Running);
        drop(returns);
        let mut running = Running {
            service: Arc::clone(self),
            id,
            ended: Ok(()),
        };
        // First the room, then the claim. Others need not wait while spares make room.
        let Some(opened) = vmm.open_sleep_return(id)? else {
            return Ok(());
        };
        running.ended = Err(Failure::Local);
        tokio::task::spawn_blocking(move || {
            let _slot = slot;
            let started = Instant::now();
            let ended = running.service.bring_back_files(id, &*opened);
            // Removes unfinished files before anybody can begin again.
            drop(opened);
            match ended {
                Ok(_) => running.service.record_sleep_storage(id, Ok(())),
                Err(Failure::Storage(_)) => {
                    running
                        .service
                        .record_sleep_storage(id, Err(BackupError::Unavailable));
                }
                Err(Failure::Local) => {}
            }
            match ended {
                Ok(memory) => tracing::info!(
                    sandbox = %id,
                    memory,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "sandbox came back from the backup storage"
                ),
                Err(failure) => {
                    tracing::warn!(sandbox = %id, ?failure, "sandbox did not come back from the backup storage");
                }
            }
            running.end(ended.map(drop));
        });
        Err(VmmError::SleepBusy)
    }

    fn sleep_returns(&self) -> std::sync::MutexGuard<'_, HashMap<Uuid, Progress>> {
        self.sleep_returns
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// What each of the downloads that run now may use.
    fn return_rate(&self) -> u64 {
        let running = AT_ONCE - self.sleep_return_slots.available_permits();
        self.restore_rate.saturating_mul(RATE) / running.max(1) as u64
    }

    /// Returns whether the sandbox still has its memory.
    fn bring_back_files(&self, id: Uuid, back: &dyn SleepReturn) -> Result<bool, Failure> {
        let store = self.store()?;
        let handle = Handle::current();
        let away = back.away();
        let folder = folder_of(id, away);
        let claim = Claim {
            version: VERSION,
            copy: away.copy,
            host_id: away.host_id.clone(),
            claim: away.claim,
        };
        if !back.goes_on() {
            return Err(Failure::Local);
        }
        if !handle.block_on(store.claim_sleep_copy(&folder, &claim))? {
            return Err(ReturnFailure::Claimed.into());
        }
        if away.stage == AwayStage::Leaving {
            back.keep_local()?;
            return Ok(back.memory_bytes().is_some());
        }
        let record = handle.block_on(store.released_record(&folder, &away.record_sha256))?;
        if record.disk.disk != *back.layout() {
            return Err(ReturnFailure::Damaged.into());
        }
        let memory = record
            .memory
            .as_ref()
            .filter(|memory| back.memory_bytes() == Some(memory.bytes));
        let mut download = Download {
            service: self,
            store,
            back,
            files: back.files()?,
            memory,
            state: None,
        };
        download.run(&folder, &record)?;
        let state = download.memory.and(download.state.take());
        if let Some(wanted) = back.memory_bytes()
            && state.is_none()
        {
            tracing::error!(sandbox = %id, copy = %away.copy, bytes = wanted,
                "the saved memory is missing or damaged in the backup storage; the sandbox starts from its disk");
        }
        download
            .files
            .disk
            .sync_all()
            .map_err(|error| VmmError::Driver(error.to_string()))?;
        back.finish(state.as_deref())?;
        Ok(state.is_some())
    }
}

/// Makes sure that the next wake can try again, whatever happened to this one.
struct Running {
    service: Arc<BackupService>,
    id: Uuid,
    ended: Result<(), Failure>,
}

impl Running {
    fn end(mut self, ended: Result<(), Failure>) {
        self.ended = ended;
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let mut returns = self.service.sleep_returns();
        match self.ended {
            Ok(()) => returns.remove(&self.id),
            Err(failure) => returns.insert(self.id, Progress::Failed(failure)),
        };
    }
}

#[derive(Clone)]
struct Part {
    key: String,
    bytes: usize,
    sha256: String,
    place: Place,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Place {
    Disk(u64),
    Pack(u32),
    State,
}

struct Download<'a> {
    service: &'a BackupService,
    store: &'a S3,
    back: &'a dyn SleepReturn,
    files: ArrivingFiles,
    /// Given up once a part of it is missing or damaged.
    memory: Option<&'a SavedMemory>,
    state: Option<Vec<u8>>,
}

impl Download<'_> {
    fn run(&mut self, folder: &CopyFolder, record: &SleepRecord) -> Result<(), Failure> {
        let handle = Handle::current();
        let check = CreateCheck::new(
            &self.service.stopping,
            pp_vmm::create_clock_us() + MAX_TRANSFER.as_micros() as u64,
        );
        let mut io = Pacer::new(self.service.return_rate(), check);
        let mut network = Pacer::new(self.service.return_rate(), check);
        let mut parts = self.parts(folder, record).into_iter();
        let mut reads = JoinSet::new();
        let mut answered = Instant::now();
        let read = |part: Part, pause: Duration, again: bool| {
            let read = self.store.read_sleep_file(&part.key, part.bytes);
            async move {
                tokio::time::sleep(pause).await;
                (read.await, part, pause, again)
            }
        };
        let result = loop {
            if !self.back.goes_on() {
                break Err(Failure::Local);
            }
            io.check()?;
            io.rate = self.service.return_rate();
            network.rate = io.rate;
            while reads.len() < RESTORE_DOWNLOADS {
                let Some(part) = parts.next() else { break };
                if matches!(part.place, Place::Disk(_)) || self.memory.is_some() {
                    network.charge(part.bytes)?;
                    reads.spawn_on(read(part, Duration::ZERO, false), &handle);
                }
            }
            if reads.is_empty() {
                break Ok(());
            }
            let wait = Duration::from_millis(100);
            let Ok(Some(done)) =
                handle.block_on(async { tokio::time::timeout(wait, reads.join_next()).await })
            else {
                continue;
            };
            let (data, part, pause, again) = done.map_err(|_| BackupError::Unavailable)?;
            if !matches!(part.place, Place::Disk(_)) && self.memory.is_none() {
                continue;
            }
            let damaged = match data {
                Ok(data) if data.len() == part.bytes && checksum(&data) == part.sha256 => {
                    answered = Instant::now();
                    match self.store_part(&part, data, &mut io) {
                        Ok(()) => false,
                        Err(Failure::Storage(ReturnFailure::Damaged)) => true,
                        Err(error) => break Err(error),
                    }
                }
                Ok(_)
                | Err(s3::ReadFailure::Final(BackupError::Missing | BackupError::Corrupt)) => true,
                Err(s3::ReadFailure::Final(error)) => break Err(error.into()),
                Err(s3::ReadFailure::Interrupted) => {
                    if answered.elapsed() >= PATIENCE {
                        break Err(ReturnFailure::StorageUnavailable.into());
                    }
                    let pause = (pause * 2).clamp(PAUSES[0], PAUSES[1]);
                    reads.spawn_on(read(part, pause, again), &handle);
                    continue;
                }
            };
            if !damaged {
                continue;
            }
            if !again {
                reads.spawn_on(read(part, PAUSES[0], true), &handle);
            } else if matches!(part.place, Place::Disk(_)) {
                tracing::error!(
                    key = part.key,
                    "a disk block of a sleeping sandbox is missing or damaged"
                );
                break Err(ReturnFailure::Damaged.into());
            } else {
                tracing::error!(key = part.key, "saved memory is missing or damaged");
                self.memory = None;
            }
        };
        handle.block_on(reads.shutdown());
        result
    }

    /// The disk comes first: without it the memory is of no use.
    fn parts(&self, folder: &CopyFolder, record: &SleepRecord) -> Vec<Part> {
        let blocks = record.disk.chunks.iter().map(|chunk| Part {
            key: s3::chunk_name(&chunk.sha256),
            bytes: (record.disk.disk.bytes - chunk.index * CHUNK).min(CHUNK) as usize,
            sha256: chunk.sha256.clone(),
            place: Place::Disk(chunk.index * CHUNK),
        });
        let mut parts: Vec<_> = blocks.collect();
        if let Some(memory) = self.memory {
            let packs = (0..)
                .zip(&memory.packs)
                .map(|(index, pack)| (CopyFile::Pack(index), pack, Place::Pack(index)));
            let state = (CopyFile::State, &memory.state, Place::State);
            parts.extend(packs.chain([state]).map(|(file, stored, place)| Part {
                key: folder.key(file),
                bytes: stored.bytes as usize,
                sha256: stored.sha256.clone(),
                place,
            }));
        }
        parts
    }

    fn store_part(
        &mut self,
        part: &Part,
        data: Vec<u8>,
        io: &mut Pacer<'_>,
    ) -> Result<(), Failure> {
        match part.place {
            Place::Disk(offset) => write_data(&self.files.disk, offset, &data, io),
            Place::State => {
                self.state = Some(data);
                Ok(())
            }
            Place::Pack(pack) => {
                let (Some(memory), Some(file)) = (self.memory, &self.files.memory) else {
                    return Err(ReturnFailure::Damaged.into());
                };
                for piece in memory.pieces.iter().filter(|piece| piece.pack == pack) {
                    let start = piece.offset as usize;
                    let stored = data.get(start..start + piece.bytes as usize);
                    let offset = piece.index * PIECE;
                    let bytes = (memory.bytes - offset).min(PIECE) as usize;
                    let plain = stored
                        .and_then(|stored| zstd::bulk::decompress(stored, bytes).ok())
                        .filter(|plain| plain.len() == bytes && checksum(plain) == piece.sha256)
                        .ok_or(ReturnFailure::Damaged)?;
                    write_data(file, offset, &plain, io)?;
                }
                Ok(())
            }
        }
    }
}

/// The file is all zero before, so longer runs of zeros can stay holes.
fn write_data(
    mut file: &File,
    offset: u64,
    data: &[u8],
    io: &mut Pacer<'_>,
) -> Result<(), Failure> {
    for (index, block) in data.chunks(ZEROS).enumerate() {
        if block.iter().all(|&byte| byte == 0) {
            continue;
        }
        io.charge(block.len())?;
        file.seek(SeekFrom::Start(offset + (index * ZEROS) as u64))
            .and_then(|_| file.write_all(block))
            .map_err(|error| {
                tracing::warn!(%error, "could not store a sandbox that comes back");
                Failure::Local
            })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
