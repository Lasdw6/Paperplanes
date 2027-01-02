//! Reads a sleep that is still on this server, so that it can be copied elsewhere.

use super::*;
use crate::{
    SleepCopyNote, SleepImage, SleepMemory, SleepNeeds, SleepReader, SleepSource,
    firecracker::backup::{capture_writable_disk, open_writable_disk},
};
use sha2::{Digest, Sha256};
use std::os::unix::fs::FileExt;

/// Apart from the journal, which an older runtime must be able to read.
const NOTES: &str = "sleep-copies.json";

#[derive(Default, Deserialize, Serialize)]
struct Notes {
    /// Copies are in order of this time, and cleanup removes all but the last. A server
    /// that lost the journal takes it from a clock that could have gone back.
    last_parked_at_ms: u64,
    copies: Vec<SleepCopyNote>,
}

struct Source {
    /// Of the sandbox. A VM from the warm pool keeps an ID of its own.
    id: Uuid,
    vm: Arc<Machine>,
    parked_at_ms: u64,
    memory: Option<Memory>,
}

struct Memory {
    memory: File,
    state: File,
    kernel: File,
    /// As in the journal, of the memory and of the state.
    digests: [String; 2],
    checkpoint_format: u32,
}

struct OpenSleep {
    boot: u64,
    memory: Option<SleepMemory>,
    source: Source,
}

impl Firecracker {
    pub(in crate::firecracker) fn open_sleep_image(
        &self,
        id: Uuid,
        parked_at_ms: u64,
    ) -> Result<SleepImage, VmmError> {
        let sleep = self.open_sleep(id, parked_at_ms)?;
        let vm = &sleep.source.vm;
        let config = &vm.record.config;
        let layout = DiskLayout {
            bytes: u64::from(config.resources.disk_mb.get()) * MIB,
            base_sha256: config.image.rootfs_sha256.clone(),
        };
        let disk = self.backup_disk(layout.bytes)?;
        let captured_at_ms = {
            // Under the lock the sandbox cannot start to write.
            let _lifecycle = lifecycle(vm)?;
            if !sleep.source.goes_on() {
                return Err(VmmError::SleepBusy);
            }
            capture_writable_disk(&open_writable_disk(vm.root(), &layout)?, &disk)?
        };
        Ok(SleepImage {
            boot: sleep.boot,
            disk,
            layout,
            captured_at_ms,
            memory: sleep.memory,
            sleep: Box::new(sleep.source),
        })
    }

    fn open_sleep(&self, id: Uuid, parked_at_ms: u64) -> Result<OpenSleep, VmmError> {
        let vm = self.machine(id)?;
        let (journal, files) = {
            let _lifecycle = lifecycle(&vm)?;
            let Some(journal) = current_sleep(&vm, id, parked_at_ms)? else {
                let journal = read_journal(&vm.directory).map_err(driver_error)?;
                let failed = journal.is_some_and(|journal| journal.phase == Phase::Failed);
                let reason = if failed {
                    "its last sleep or wake failed"
                } else {
                    "the sandbox is not in this sleep any more"
                };
                return Err(VmmError::Driver(reason.into()));
            };
            if vm.alive().map_err(driver_error)? {
                return Err(VmmError::Driver(
                    "the VM of the sleeping sandbox still runs".into(),
                ));
            }
            if parked_at_ms < read_notes(&vm)?.last_parked_at_ms {
                return Err(VmmError::Driver(
                    "a later sleep of this sandbox was copied before".into(),
                ));
            }
            let files = (journal.memory_bytes != 0)
                .then(|| self.open_memory(&vm, &journal))
                .transpose()?;
            (journal, files)
        };
        let memory = files
            .as_ref()
            .map(|files| self.describe_memory(&vm, &journal, files))
            .transpose()?;
        Ok(OpenSleep {
            boot: journal.boot,
            memory,
            source: Source {
                id,
                vm,
                parked_at_ms,
                memory: files,
            },
        })
    }

    fn open_memory(&self, vm: &Machine, journal: &Journal) -> Result<Memory, VmmError> {
        let format = journal.compatibility.checkpoint_format;
        // A wake on this server would not use this memory either.
        if self.sleep_compatibility(vm, format).map_err(driver_error)? != journal.compatibility
            || crate::unix_millis()? >= journal.asleep_until_ms
        {
            return Err(VmmError::SleepCheckpointIncompatible);
        }
        let (Some(checkpoint_format), Some(digests)) = (format, journal.digests.clone()) else {
            return Err(VmmError::SleepCheckpointIncompatible);
        };
        let open = |name| {
            OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(vm.root().join(name))
                .map_err(driver_error)
        };
        let files = Memory {
            memory: open(SLEEP_MEMORY)?,
            state: open(SLEEP_VMSTATE)?,
            kernel: open(KERNEL)?,
            digests,
            checkpoint_format,
        };
        for (file, bytes) in [
            (&files.memory, journal.memory_bytes),
            (&files.state, journal.state_bytes),
        ] {
            let stat = file.metadata().map_err(driver_error)?;
            if !stat.is_file() || stat.len() != bytes {
                return Err(VmmError::Driver("saved memory has the wrong size".into()));
            }
        }
        Ok(files)
    }

    fn describe_memory(
        &self,
        vm: &Machine,
        journal: &Journal,
        files: &Memory,
    ) -> Result<SleepMemory, VmmError> {
        let firecracker = File::open(&self.binary).map_err(driver_error)?;
        Ok(SleepMemory {
            bytes: journal.memory_bytes,
            needs: SleepNeeds {
                firecracker_version: self.metadata.vmm_version.clone(),
                firecracker_sha256: file_digest(firecracker)?,
                snapshot_format: self.metadata.format_version.clone(),
                checkpoint_format: files.checkpoint_format,
                guest_kernel_sha256: file_digest(&files.kernel)?,
                guest_protocol: vm.record.config.image.agent_protocol,
                cpu_model: self.metadata.cpu_model.clone(),
                cpu_signature: cpu_signature().map_err(driver_error)?,
                host_kernel: journal.compatibility.host_kernel.clone(),
            },
        })
    }

    pub(in crate::firecracker) fn notes_of_ended_sleeps(
        &self,
    ) -> Result<Vec<(Uuid, Vec<SleepCopyNote>)>, VmmError> {
        let machines: Vec<_> = {
            let machines = self.machines()?;
            machines
                .iter()
                .map(|(id, vm)| (*id, Arc::clone(vm)))
                .collect()
        };
        let mut ended = Vec::new();
        for (id, vm) in machines {
            // A sandbox that goes away at this moment is none of our business.
            let Ok(Notes { copies: notes, .. }) = read_notes(&vm) else {
                continue;
            };
            if notes.is_empty() {
                continue;
            }
            let Ok(Some(journal)) = read_journal(&vm.directory) else {
                continue;
            };
            // A damaged journal is replaced after a reboot, and the new one does not know that
            // only the storage has the disk. Then its time of sleep proves nothing.
            let drive = rootfs::writable_drive(vm.record.config.image.rootfs_sha256.is_some());
            let known =
                journal.away.is_some() || matches!(vm.root().join(drive).try_exists(), Ok(true));
            // While a wake is under way, the sandbox can still fall back into this sleep.
            let over: Vec<_> = notes
                .into_iter()
                .filter(|note| {
                    journal.phase == Phase::Awake
                        || (known && journal.parked_at_ms != Some(note.parked_at_ms))
                })
                .collect();
            if !over.is_empty() {
                ended.push((id, over));
            }
        }
        Ok(ended)
    }

    pub(in crate::firecracker) fn forget_sleep_notes(
        &self,
        id: Uuid,
        forget: &[SleepCopyNote],
    ) -> Result<(), VmmError> {
        let vm = self.machine(id)?;
        let _lifecycle = lifecycle(&vm)?;
        let mut notes = read_notes(&vm)?;
        notes.copies.retain(|note| !forget.contains(note));
        write_notes(&vm, &notes)
    }
}

impl SleepSource for Source {
    fn goes_on(&self) -> bool {
        matches!(
            current_sleep(&self.vm, self.id, self.parked_at_ms),
            Ok(Some(_))
        )
    }

    fn read_memory(&self, piece: usize, reader: &mut dyn SleepReader) -> Result<(), VmmError> {
        let Some(files) = &self.memory else {
            return Ok(());
        };
        let len = files.memory.metadata().map_err(driver_error)?.len();
        let reader = std::cell::RefCell::new(reader);
        let mut pieces = Pieces {
            size: piece as u64,
            len,
            index: 0,
            data: vec![0; piece],
            send: |index, data: &[u8]| reader.borrow_mut().piece(index, data),
        };
        let mut before = |bytes| reader.borrow_mut().pace(bytes);
        let digest = if files.checkpoint_format == super::super::SLEEP_CHECKPOINT_FORMAT {
            let mut visit = |offset, data: &[u8]| pieces.add(offset, data);
            extents::digest_visiting(&files.memory, &mut before, &mut visit, &driver_error)?.0
        } else {
            let mut hash = Sha256::new();
            let mut buffer = vec![0; extents::BUFFER];
            let mut offset = 0;
            while offset < len {
                let size = (len - offset).min(buffer.len() as u64) as usize;
                before(size)?;
                files
                    .memory
                    .read_exact_at(&mut buffer[..size], offset)
                    .map_err(driver_error)?;
                hash.update(&buffer[..size]);
                pieces.add(offset, &buffer[..size])?;
                offset += size as u64;
            }
            format!("{:x}", hash.finalize())
        };
        pieces.finish()?;
        if digest != files.digests[0] {
            return Err(VmmError::Driver(
                "saved memory is not what was saved".into(),
            ));
        }
        Ok(())
    }

    fn read_state(&self) -> Result<Vec<u8>, VmmError> {
        let Some(files) = &self.memory else {
            return Ok(Vec::new());
        };
        let len = files.state.metadata().map_err(driver_error)?.len();
        let mut data = vec![0; usize::try_from(len).map_err(|_| VmmError::SleepBusy)?];
        files
            .state
            .read_exact_at(&mut data, 0)
            .map_err(driver_error)?;
        if format!("{:x}", Sha256::digest(&data)) != files.digests[1] {
            return Err(VmmError::Driver(
                "saved VM state is not what was saved".into(),
            ));
        }
        Ok(data)
    }

    fn notes(&self) -> Result<Vec<SleepCopyNote>, VmmError> {
        read_notes(&self.vm).map(|notes| notes.copies)
    }

    fn save_notes(&self, notes: &[SleepCopyNote]) -> Result<(), VmmError> {
        let _lifecycle = lifecycle(&self.vm)?;
        let last = notes.iter().map(|note| note.parked_at_ms).max();
        let notes = Notes {
            last_parked_at_ms: read_notes(&self.vm)?
                .last_parked_at_ms
                .max(last.unwrap_or_default()),
            copies: notes.to_vec(),
        };
        write_notes(&self.vm, &notes)
    }
}

/// Collects data, which comes in order, into pieces of one size.
struct Pieces<F> {
    size: u64,
    len: u64,
    index: u64,
    data: Vec<u8>,
    send: F,
}

impl<F: FnMut(u64, &[u8]) -> Result<(), VmmError>> Pieces<F> {
    fn add(&mut self, mut offset: u64, mut data: &[u8]) -> Result<(), VmmError> {
        while !data.is_empty() {
            let index = offset / self.size;
            if index != self.index {
                self.finish()?;
                self.index = index;
            }
            let start = (offset % self.size) as usize;
            let (now, rest) = data.split_at(data.len().min(self.data.len() - start));
            self.data[start..start + now.len()].copy_from_slice(now);
            offset += now.len() as u64;
            data = rest;
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<(), VmmError> {
        let end = (self.len - self.index * self.size).min(self.size) as usize;
        if self.data[..end].iter().any(|&byte| byte != 0) {
            (self.send)(self.index, &self.data[..end])?;
            self.data.fill(0);
        }
        Ok(())
    }
}

/// The claim with which the sandbox may come back from this copy.
pub(super) fn note_claim(
    vm: &Machine,
    copy: Uuid,
    parked_at_ms: u64,
    claim: Uuid,
) -> Result<(), VmmError> {
    let mut notes = read_notes(vm)?;
    let note = notes
        .copies
        .iter_mut()
        .find(|note| note.copy == copy && note.parked_at_ms == parked_at_ms && note.recorded)
        .ok_or(VmmError::SleepBusy)?;
    note.claim = Some(claim);
    write_notes(vm, &notes)
}

pub(super) fn lifecycle(vm: &Machine) -> Result<MutexGuard<'_, ()>, VmmError> {
    let lifecycle = vm.lifecycle.try_lock().map_err(|error| match error {
        TryLockError::WouldBlock => VmmError::SleepBusy,
        TryLockError::Poisoned(error) => lock_error(error),
    })?;
    if vm.removing.load(Ordering::Acquire) {
        return Err(VmmError::SleepBusy);
    }
    Ok(lifecycle)
}

/// The journal, if the sandbox still sleeps since then. `id` is the one under which the
/// node knows it, never the one of its VM.
pub(super) fn current_sleep(
    vm: &Machine,
    id: Uuid,
    parked_at_ms: u64,
) -> Result<Option<Journal>, VmmError> {
    if vm.removing.load(Ordering::Acquire) || !vm.releases_compute() {
        return Ok(None);
    }
    let Some(journal) = read_journal(&vm.directory).map_err(driver_error)? else {
        return Ok(None);
    };
    if journal.id != id {
        return Err(VmmError::Driver(
            "the sleep journal belongs to another sandbox".into(),
        ));
    }
    let current = journal.phase == Phase::Asleep && journal.parked_at_ms == Some(parked_at_ms);
    Ok(current.then_some(journal))
}

fn read_notes(vm: &Machine) -> Result<Notes, VmmError> {
    match read_json(&vm.directory.join(NOTES)) {
        Ok(notes) => Ok(notes),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Notes::default()),
        Err(error) => Err(driver_error(error)),
    }
}

fn write_notes(vm: &Machine, notes: &Notes) -> Result<(), VmmError> {
    write_json(&vm.directory.join(NOTES), notes).map_err(driver_error)
}

pub(super) fn file_digest(mut file: impl Read) -> Result<String, VmmError> {
    let mut hash = Sha256::new();
    io::copy(&mut file, &mut hash).map_err(driver_error)?;
    Ok(format!("{:x}", hash.finalize()))
}

#[cfg(test)]
pub(super) mod tests;
