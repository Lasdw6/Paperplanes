//! Copies a sleeping sandbox to S3 and proves that the copy is complete. The server keeps
//! its own files, and a wake never waits for the copy.

use super::{
    sleep_copy::{
        CopyFile, CopyFolder, Encoding, Needs, PACK_LIMIT, PIECE, Piece, SavedMemory, SleepRecord,
        Used, VERSION,
    },
    *,
};
use pp_vmm::{AwayStage, SleepCopyNote, SleepImage, SleepMemory, SleepReader, SleepSource};

/// Tries of one sleep that the server remembers. Cleanup finds what older ones left
/// behind once the sandbox sleeps again or is deleted.
const MAX_NOTES: usize = 8;
/// An unfinished copy is cleaned up after a day. A slow one is given up long before.
pub(super) const LONGEST_COPY: Duration = Duration::from_secs(6 * 60 * 60);
const MAX_FAILED_MARKS: usize = 3;
const WAIT: Duration = Duration::from_millis(200);
/// How long a copy waits for a running cleanup before it gives up.
const LONGEST_CLEANUP: Duration = Duration::from_secs(10 * 60);

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct CopySleep {
    pub sandbox: Sandbox,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_type: Option<SnapshotType>,
    pub guest: Guest,
    pub account: String,
    pub placement: CapturePlacement,
    pub parked_at_ms: u64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SleepCopied {
    /// S3 has a complete copy of this sleep.
    Done,
    /// The copy is being made or checked. Ask again later.
    Started,
    /// S3 has a complete copy, and the sandbox is about to leave this server. Ask again
    /// later.
    Leaving,
    /// The sandbox does not sleep this sleep now, or this server could not wake it. Says
    /// why, for the log.
    NotNow(String),
}

impl SleepCopied {
    pub(crate) fn not_now(error: &VmmError) -> Self {
        Self::NotNow(match error {
            // Its own text is about sandboxes that run.
            VmmError::SleepBusy => "another operation on the sandbox is running".into(),
            error => error.to_string(),
        })
    }
}

impl BackupService {
    pub(super) fn copy_sleep(
        self: &Arc<Self>,
        vmm: &Arc<dyn Vmm>,
        request: CopySleep,
    ) -> Result<SleepCopied, BackupError> {
        self.check_account(Some(&request.account))?;
        let Ok(permit) = Arc::clone(&self.sleep_copy).try_acquire_owned() else {
            return Err(BackupError::Busy);
        };
        let id = request.sandbox.id;
        match vmm.sleep_away(id) {
            Ok(None) => {}
            Ok(Some(away)) if away.stage == AwayStage::Removed => return Ok(SleepCopied::Done),
            // Whatever the switches say now, what began is finished. Otherwise the sandbox
            // has its room here and a copy that no cleanup removes for as long as it sleeps.
            Ok(Some(away)) => {
                let copy = away.copy;
                let release =
                    move |service: &Self, vmm: &dyn Vmm| service.finish_leaving(vmm, id, &away);
                return Ok(self.release_in_background(vmm, id, copy, permit, release));
            }
            Err(error) => return Ok(SleepCopied::not_now(&error)),
        }
        if !self.policy.sleep_copies {
            return Err(BackupError::Disabled);
        }
        if let Err(error) = vmm.check_placement_capture(id, request.placement.generation.get()) {
            return Ok(SleepCopied::not_now(&error));
        }
        let opened = vmm
            .sleep_image(id, request.parked_at_ms)
            .and_then(|image| Ok((image.sleep.notes()?, image)));
        let (notes, image) = match opened {
            Ok(opened) => opened,
            Err(error) => {
                tracing::debug!(sandbox = %id, %error, "sleeping sandbox cannot be copied now");
                return Ok(SleepCopied::not_now(&error));
            }
        };
        let copied = notes
            .iter()
            .find(|note| note.recorded && note.parked_at_ms == request.parked_at_ms);
        if let Some(note) = copied {
            // A copy is released only once. A sandbox that came back from it stays here
            // until it sleeps again.
            if !self.policy.sleep_release || note.claim.is_some() {
                return Ok(SleepCopied::Done);
            }
            let (copy, note) = (note.copy, note.clone());
            let release = move |service: &Self, vmm: &dyn Vmm| service.leave(vmm, id, &note);
            return Ok(self.release_in_background(vmm, id, copy, permit, release));
        }
        if image.layout.bytes > MAX_DISK_BYTES {
            return Err(BackupError::Limit);
        }
        let service = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let started = Instant::now();
            let copied = service.upload_sleep(image, request, notes);
            service.record_sleep_storage(id, copied.as_ref().map(|_| ()).map_err(|error| *error));
            match copied {
                Ok(record) => tracing::info!(
                    sandbox = %id,
                    copy = %record.copy,
                    memory_bytes = record
                        .memory
                        .map_or(0, |memory| memory.packs.iter().map(|pack| pack.bytes).sum()),
                    disk_bytes = record.disk.uploaded_bytes,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "sleeping sandbox copied"
                ),
                // A wake came first, or a cleanup is running.
                Err(BackupError::Busy) => {
                    tracing::debug!(sandbox = %id, "copy of a sleeping sandbox stopped");
                }
                Err(error) => {
                    tracing::warn!(sandbox = %id, ?error, "could not copy a sleeping sandbox");
                }
            }
        });
        Ok(SleepCopied::Started)
    }

    fn release_in_background(
        self: &Arc<Self>,
        vmm: &Arc<dyn Vmm>,
        id: Uuid,
        copy: Uuid,
        permit: tokio::sync::OwnedSemaphorePermit,
        release: impl FnOnce(&Self, &dyn Vmm) -> Result<(), BackupError> + Send + 'static,
    ) -> SleepCopied {
        // What the last try found. This one says so next time.
        let broken = self.broken_copies().get(&id) == Some(&copy);
        let (service, vmm) = (Arc::clone(self), Arc::clone(vmm));
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let started = Instant::now();
            let released = release(&service, &*vmm);
            match released {
                Ok(()) => {
                    service.broken_copies().remove(&id);
                }
                Err(BackupError::Missing | BackupError::Corrupt) => {
                    service.broken_copies().insert(id, copy);
                }
                // It says nothing about the copy.
                Err(_) => {}
            }
            service.record_sleep_storage(id, released);
            match released {
                Ok(()) => tracing::info!(
                    sandbox = %id,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "the backup storage has the only copy of a sleeping sandbox that counts"
                ),
                // A wake came first, or a cleanup is running.
                Err(BackupError::Busy) => {
                    tracing::debug!(sandbox = %id, "sleeping sandbox did not leave this server");
                }
                Err(error) => {
                    tracing::warn!(sandbox = %id, ?error, "sleeping sandbox did not leave this server");
                }
            }
        });
        if broken {
            return SleepCopied::NotNow("a part of its copy is missing or damaged".into());
        }
        SleepCopied::Leaving
    }

    fn broken_copies(&self) -> std::sync::MutexGuard<'_, HashMap<Uuid, Uuid>> {
        self.broken_copies
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    fn upload_sleep(
        &self,
        mut image: SleepImage,
        request: CopySleep,
        mut notes: Vec<SleepCopyNote>,
    ) -> Result<SleepRecord, BackupError> {
        let store = self.store()?;
        let handle = Handle::current();
        handle.block_on(store.announce_sleep_copies())?;
        let started = handle.block_on(store.storage_now())?;
        let CapturePlacement {
            generation,
            host_id,
        } = request.placement;
        let sleep = &*image.sleep;
        let attempt = Attempt {
            service: self,
            store,
            sleep,
            host_id: &host_id,
            deadline: Instant::now() + LONGEST_COPY,
        };
        let folder = |copy| CopyFolder {
            sandbox: request.sandbox.id,
            generation,
            copy,
        };
        // The server may have stopped after the record was written and before it took
        // note of that.
        for index in 0..notes.len() {
            let note = &notes[index];
            if note.parked_at_ms != request.parked_at_ms || note.generation != generation {
                continue;
            }
            let folder = folder(note.copy);
            let Some(record) = handle.block_on(store.sleep_record(&folder))? else {
                continue;
            };
            let complete = attempt
                .registered(|guard| handle.block_on(guard.sleep_copy_complete(&folder, &record)))?;
            if complete && record.parked_at_ms == request.parked_at_ms {
                notes[index].recorded = true;
                sleep.save_notes(&notes).map_err(|_| BackupError::Busy)?;
                return Ok(record);
            }
        }

        // Saved first, so that no copy is ever unknown to the server that made it. A new
        // try never goes on with the files of an old one, which cleanup may be removing.
        let copy = Uuid::new_v4();
        notes.push(SleepCopyNote {
            copy,
            host_id: host_id.clone(),
            generation,
            parked_at_ms: request.parked_at_ms,
            recorded: false,
            claim: None,
        });
        notes.drain(..notes.len().saturating_sub(MAX_NOTES));
        sleep.save_notes(&notes).map_err(|_| BackupError::Busy)?;
        let folder = folder(copy);

        // No cleanup runs while an upload is registered, and the memory can take long.
        // Cleanup leaves a young unfinished copy alone without that.
        let memory = image
            .memory
            .map(|memory| attempt.upload_memory(&folder, memory))
            .transpose()?;
        let mut disk = Manifest {
            version: 1,
            id: Uuid::new_v4(),
            account_id: Some(request.account),
            source: request.sandbox,
            sandbox_type: request.sandbox_type,
            guest: request.guest,
            captured_at_ms: image.captured_at_ms,
            disk: image.layout,
            chunks: Vec::new(),
            uploaded_bytes: 0,
        };
        let record = attempt.registered(|guard| {
            self.upload_chunks(
                guard,
                image.disk.file.as_file_mut(),
                &mut disk,
                None,
                self.restore_rate,
                &|| attempt.may_go_on(),
            )?;
            let record = SleepRecord {
                version: VERSION,
                copy,
                generation,
                host_id: host_id.clone(),
                boot: image.boot,
                parked_at_ms: request.parked_at_ms,
                disk,
                memory,
            };
            attempt.may_go_on()?;
            handle.block_on(guard.commit_sleep(&folder, &record, started))?;
            Ok(record)
        })?;
        notes.last_mut().expect("noted copy").recorded = true;
        // If this fails, the next try finds the record.
        sleep.save_notes(&notes).map_err(|_| BackupError::Busy)?;
        Ok(record)
    }

    pub(super) fn settle_sleep_copies(self: &Arc<Self>, vmm: &dyn Vmm) -> Result<(), BackupError> {
        // An upload changes the same notes.
        let Ok(_permit) = self.sleep_copy.try_acquire() else {
            return Err(BackupError::Busy);
        };
        let store = self.store()?;
        let ended = vmm
            .ended_sleep_copies()
            .map_err(|_| BackupError::Unavailable)?;
        self.forget_sleep_failures(vmm, &ended);
        let mut failed = Vec::new();
        for (sandbox, notes) in ended {
            // One bad mark must not hold up the others, but a storage that is away does.
            if failed.len() == MAX_FAILED_MARKS {
                break;
            }
            let marked = notes.iter().try_for_each(|note| {
                let folder = CopyFolder {
                    sandbox,
                    generation: note.generation,
                    copy: note.copy,
                };
                let used = Used {
                    version: VERSION,
                    copy: note.copy,
                    host_id: note.host_id.clone(),
                    claim: note.claim,
                };
                // Also for a copy that was not finished: its record may still arrive.
                Handle::current().block_on(store.mark_sleep_used(&folder, &used))
            });
            self.record_sleep_storage(sandbox, marked);
            if let Err(error) = marked {
                failed.push(error);
                continue;
            }
            if let Err(error) = vmm.forget_sleep_copies(sandbox, &notes) {
                tracing::debug!(%sandbox, %error, "will mark the copies again");
            }
        }
        failed.into_iter().next().map_or(Ok(()), Err)
    }
}

/// One try to copy one sleep.
struct Attempt<'a> {
    service: &'a BackupService,
    store: &'a S3,
    sleep: &'a dyn SleepSource,
    host_id: &'a str,
    deadline: Instant,
}

impl Attempt<'_> {
    /// Waits for backups and restores, which are more urgent. Stops once the sandbox
    /// does not sleep any more.
    fn may_go_on(&self) -> Result<(), BackupError> {
        loop {
            if self.service.stopping.load(Ordering::Acquire)
                || !self.sleep.goes_on()
                || Instant::now() >= self.deadline
            {
                return Err(BackupError::Busy);
            }
            if self.service.transfer.available_permits() != 0 {
                return Ok(());
            }
            thread::sleep(WAIT);
        }
    }

    /// Keeps cleanup away while `work` runs.
    fn registered<T>(
        &self,
        work: impl FnOnce(&mut s3::Guard<'_>) -> Result<T, BackupError>,
    ) -> Result<T, BackupError> {
        let handle = Handle::current();
        let deadline = Instant::now() + LONGEST_CLEANUP;
        let mut guard = loop {
            self.may_go_on()?;
            match handle.block_on(self.store.transfer_as(Some(self.host_id))) {
                Err(BackupError::Busy) if Instant::now() < deadline => thread::sleep(WAIT * 5),
                registered => break registered?,
            }
        };
        let result = work(&mut guard);
        let released = handle.block_on(guard.release());
        result.and_then(|done| released.map(|()| done))
    }

    fn upload_memory(
        &self,
        folder: &CopyFolder,
        memory: SleepMemory,
    ) -> Result<SavedMemory, BackupError> {
        let _priority = DiskPriority::idle();
        let check = CreateCheck::new(
            &self.service.stopping,
            pp_vmm::create_clock_us() + LONGEST_COPY.as_micros() as u64,
        );
        let mut packs = Packs {
            attempt: self,
            folder,
            io: Pacer::new(self.service.restore_rate, check),
            network: Pacer::new(self.service.restore_rate, check),
            pack: Vec::new(),
            packs: Vec::new(),
            pieces: Vec::new(),
            failure: None,
        };
        let read = self.sleep.read_memory(PIECE as usize, &mut packs);
        if let Some(failure) = packs.failure {
            return Err(failure);
        }
        let unreadable = |error| {
            tracing::error!(sandbox = %folder.sandbox, %error, "could not read the saved memory");
            BackupError::Capture
        };
        read.map_err(unreadable)?;
        packs.send()?;
        let state = self.sleep.read_state().map_err(unreadable)?;
        let state = Handle::current().block_on(self.store.put_sleep_file(
            folder,
            CopyFile::State,
            state,
        ))?;
        let needs = memory.needs;
        Ok(SavedMemory {
            bytes: memory.bytes,
            encoding: Encoding::Zstd,
            packs: packs.packs,
            pieces: packs.pieces,
            state,
            needs: Needs {
                firecracker_version: needs.firecracker_version,
                firecracker_sha256: needs.firecracker_sha256,
                snapshot_format: needs.snapshot_format,
                checkpoint_format: needs.checkpoint_format,
                guest_kernel_sha256: needs.guest_kernel_sha256,
                guest_protocol: needs.guest_protocol,
                cpu_model: needs.cpu_model,
                cpu_signature: needs.cpu_signature,
                host_kernel: needs.host_kernel,
            },
        })
    }
}

/// Compresses memory piece by piece and uploads it in packs.
struct Packs<'a> {
    attempt: &'a Attempt<'a>,
    folder: &'a CopyFolder,
    io: Pacer<'a>,
    network: Pacer<'a>,
    pack: Vec<u8>,
    packs: Vec<sleep_copy::StoredObject>,
    pieces: Vec<Piece>,
    failure: Option<BackupError>,
}

impl Packs<'_> {
    fn add(&mut self, index: u64, data: &[u8]) -> Result<(), BackupError> {
        self.attempt.may_go_on()?;
        let compressed = zstd::bulk::compress(data, zstd::DEFAULT_COMPRESSION_LEVEL)
            .map_err(|_| BackupError::Capture)?;
        if (self.pack.len() + compressed.len()) as u64 > PACK_LIMIT {
            self.send()?;
        }
        self.pieces.push(Piece {
            index,
            pack: self.packs.len() as u32,
            offset: self.pack.len() as u64,
            bytes: compressed.len() as u64,
            sha256: checksum(data),
        });
        self.pack.extend_from_slice(&compressed);
        Ok(())
    }

    fn send(&mut self) -> Result<(), BackupError> {
        if self.pack.is_empty() {
            return Ok(());
        }
        let pack = std::mem::take(&mut self.pack);
        self.network.charge(pack.len())?;
        let file = CopyFile::Pack(self.packs.len() as u32);
        let stored = Handle::current().block_on(self.attempt.store.put_sleep_file(
            self.folder,
            file,
            pack,
        ))?;
        self.packs.push(stored);
        Ok(())
    }

    fn keep(&mut self, result: Result<(), BackupError>) -> Result<(), VmmError> {
        result.map_err(|failure| {
            self.failure = Some(failure);
            VmmError::SleepBusy
        })
    }
}

impl SleepReader for Packs<'_> {
    fn pace(&mut self, bytes: usize) -> Result<(), VmmError> {
        let paced = self.io.charge(bytes);
        self.keep(paced)
    }

    fn piece(&mut self, index: u64, data: &[u8]) -> Result<(), VmmError> {
        let added = self.add(index, data);
        self.keep(added)
    }
}

#[cfg(test)]
pub(super) mod tests;
