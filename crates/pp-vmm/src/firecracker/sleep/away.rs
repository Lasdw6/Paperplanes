//! A sleep that left this server for the backup storage, and its way back.
//!
//! From the entry in the journal on, the files here do not count, whether they are still
//! there or not. The sandbox starts again only after this server claimed the copy, and only
//! from files that were checked piece by piece.

use super::{
    image::{current_sleep, lifecycle, note_claim},
    *,
};
use crate::firecracker::{MEMORY, VM_STATE};
use crate::{ArrivingFiles, AwayStage, DiskLayout, SleepAway, SleepReturn};

const ARRIVING_DISK: &str = "arriving-disk";
const ARRIVING_MEMORY: &str = "arriving-memory";
const ARRIVING_STATE: &str = "arriving-state";
/// The files are on the disk already. Only a delete or a backup holds the lock longer.
const LONGEST_LOCK: Duration = Duration::from_secs(30);

struct Return {
    id: Uuid,
    vm: Arc<Machine>,
    boot_id: Uuid,
    away: SleepAway,
    parked_at_ms: u64,
    layout: DiskLayout,
    /// Missing if this server could not use the memory anyway.
    memory: Option<Saved>,
    _space: Option<SnapshotSpace>,
}

#[derive(Clone, Copy)]
struct Saved {
    bytes: u64,
    sparse: bool,
}

/// Room that the sandbox takes here: for its disk, and for its saved memory.
pub(super) fn reserved_mib(record: &MachineRecord, journal: &Journal) -> (u64, u64) {
    let disk = if journal.files_removed() {
        0
    } else {
        let original = journal.original_disk_mib;
        original.unwrap_or(record.reserved_disk_mib)
    };
    (disk, journal.storage_mib())
}

/// Whether the folder has lost its disk to the storage. An unreadable journal says no, so
/// that its room stays reserved.
pub(in crate::firecracker) fn disk_removed(directory: &Path) -> bool {
    read_journal(directory)
        .ok()
        .flatten()
        .is_some_and(|journal| journal.files_removed())
}

/// Nothing here may be needed any more.
fn remove_files(vm: &Machine) -> io::Result<()> {
    let drive =
        crate::firecracker::rootfs::writable_drive(vm.record.config.image.rootfs_sha256.is_some());
    // Only its first start read the last two. They would keep the memory of an old template
    // on the disk.
    for name in [drive, SLEEP_MEMORY, SLEEP_VMSTATE, MEMORY, VM_STATE] {
        unlink(&vm.root().join(name))?;
    }
    File::open(vm.root())?.sync_all()
}

/// Removes what an earlier try left behind.
pub(in crate::firecracker) fn remove_arriving(directory: &Path) -> io::Result<()> {
    for name in [ARRIVING_DISK, ARRIVING_MEMORY, ARRIVING_STATE] {
        unlink(&directory.join(name))?;
    }
    Ok(())
}

impl Firecracker {
    /// Writes to the journal that the files here are about to stop counting.
    pub(in crate::firecracker) fn leave(
        &self,
        id: Uuid,
        parked_at_ms: u64,
        away: &SleepAway,
    ) -> Result<(), VmmError> {
        // An upgrade must find every sleeper as it left it.
        self.check_sleep_upgrade(id)?;
        let vm = self.machine(id)?;
        let _lifecycle = lifecycle(&vm)?;
        let _updates = vm.sleep_lease_updates.lock().map_err(lock_error)?;
        let mut journal = current_sleep(&vm, id, parked_at_ms)?.ok_or(VmmError::SleepBusy)?;
        // The lease could have been renewed since the sandbox fell asleep.
        journal.refresh_lease(&vm.directory).map_err(driver_error)?;
        let leased = journal
            .lease
            .is_some_and(|lease| !lease.due(self.boot_id, journal.compatibility.boot_id));
        if !leased || journal.away.is_some() || vm.alive().map_err(driver_error)? {
            return Err(VmmError::SleepBusy);
        }
        // The note outlives the journal entry, so that the copy can be marked as used.
        note_claim(&vm, away.copy, parked_at_ms, away.claim)?;
        journal.away = Some(away.clone());
        journal.save(&vm.directory).map_err(driver_error)?;
        vm.follow(&journal)
    }

    /// The storage confirmed that it has the only copy.
    pub(in crate::firecracker) fn confirm_left(
        &self,
        id: Uuid,
        copy: Uuid,
    ) -> Result<(), VmmError> {
        let vm = self.machine(id)?;
        let _lifecycle = lifecycle(&vm)?;
        let _updates = vm.sleep_lease_updates.lock().map_err(lock_error)?;
        let mut journal = read_journal(&vm.directory)
            .map_err(driver_error)?
            .ok_or(VmmError::SleepBusy)?;
        let Some(away) = journal
            .away
            .as_mut()
            .filter(|away| away.copy == copy && away.stage == AwayStage::Leaving)
        else {
            return Err(VmmError::SleepBusy);
        };
        away.stage = AwayStage::Away;
        journal.save(&vm.directory).map_err(driver_error)?;
        vm.follow(&journal)
    }

    /// The room counts as free only once the journal says that the files are gone.
    pub(in crate::firecracker) fn remove_left(&self, id: Uuid, copy: Uuid) -> Result<(), VmmError> {
        // An upgrade must find every sleeper as it left it.
        self.check_sleep_upgrade(id)?;
        let vm = self.machine(id)?;
        let _lifecycle = lifecycle(&vm)?;
        let _updates = vm.sleep_lease_updates.lock().map_err(lock_error)?;
        let mut journal = read_journal(&vm.directory)
            .map_err(driver_error)?
            .ok_or(VmmError::SleepBusy)?;
        let Some(away) = journal
            .away
            .as_mut()
            .filter(|away| away.copy == copy && away.stage != AwayStage::Leaving)
        else {
            return Err(VmmError::SleepBusy);
        };
        if away.stage == AwayStage::Removed {
            return Ok(());
        }
        if journal.phase != Phase::Asleep || vm.alive().map_err(driver_error)? {
            return Err(VmmError::SleepBusy);
        }
        away.stage = AwayStage::Removed;
        remove_files(&vm).map_err(driver_error)?;
        #[cfg(test)]
        checkpoint_test_fault("left_files_removed");
        journal.save(&vm.directory).map_err(driver_error)?;
        *vm.verified_sleep_image.lock().map_err(lock_error)? = None;
        vm.follow(&journal)?;
        self.warm.capacity_released();
        Ok(())
    }

    pub(in crate::firecracker) fn away(&self, id: Uuid) -> Result<Option<SleepAway>, VmmError> {
        let directory = match self.machine(id) {
            Ok(vm) => vm.directory.clone(),
            // Its lifetime ended. A last backup can still be due.
            Err(VmmError::NotFound(_)) => {
                let directory = self.retained_dir.join(id.to_string());
                if !directory.try_exists().map_err(driver_error)? {
                    return Err(VmmError::NotFound(id));
                }
                directory
            }
            Err(error) => return Err(error),
        };
        let journal = read_journal(&directory).map_err(driver_error)?;
        Ok(journal
            .filter(|journal| journal.id == id)
            .and_then(|journal| journal.away))
    }

    /// Reserves the room before anything is asked of the storage.
    pub(in crate::firecracker) fn open_return(
        &self,
        id: Uuid,
    ) -> Result<Option<Box<dyn SleepReturn>>, VmmError> {
        self.check_sleep_upgrade(id)?;
        let vm = self.machine(id)?;
        let _lifecycle = lifecycle(&vm)?;
        let Some(mut journal) = read_journal(&vm.directory).map_err(driver_error)? else {
            return Ok(None);
        };
        let Some(away) = journal.away.clone() else {
            return Ok(None);
        };
        if journal.id != id || journal.phase != Phase::Asleep {
            return Err(VmmError::SleepBusy);
        }
        journal.refresh_lease(&vm.directory).map_err(driver_error)?;
        if vm.lease_expired.load(Ordering::Acquire)
            || journal
                .lease
                .is_none_or(|lease| lease.due(self.boot_id, journal.compatibility.boot_id))
        {
            return Err(VmmError::NotFound(id));
        }
        // The owner first has to confirm that the sandbox still belongs here.
        if journal.compatibility.boot_id != self.boot_id {
            return Err(VmmError::BootConfirmationRequired);
        }
        let format = journal.compatibility.checkpoint_format;
        let usable = journal.memory_bytes != 0
            && crate::unix_millis()? < journal.asleep_until_ms
            && self
                .sleep_compatibility(&vm, format)
                .map_err(driver_error)?
                == journal.compatibility;
        let memory = usable.then_some(Saved {
            bytes: journal.memory_bytes,
            sparse: format == Some(crate::firecracker::SLEEP_CHECKPOINT_FORMAT),
        });
        let resources = &vm.record.config.resources;
        let layout = DiskLayout {
            bytes: u64::from(resources.disk_mb.get()) * MIB,
            base_sha256: vm.record.config.image.rootfs_sha256.clone(),
        };
        if away.stage == AwayStage::Removed {
            // A crash right before the end of an earlier try can have left some.
            remove_files(&vm).map_err(driver_error)?;
        }
        let space = if away.stage == AwayStage::Leaving {
            // The files here are still whole.
            None
        } else {
            let memory_mib = memory.map_or(0, |saved| saved.bytes.div_ceil(MIB) + STATE_BUDGET_MIB);
            Some(self.reserve_space(layout.bytes.div_ceil(MIB) + memory_mib)?)
        };
        Ok(Some(Box::new(Return {
            id,
            boot_id: self.boot_id,
            away,
            parked_at_ms: journal.parked_at_ms.ok_or(VmmError::SleepBusy)?,
            layout,
            memory,
            _space: space,
            vm: Arc::clone(&vm),
        })))
    }

    /// Idle spares go first, as for any other wake.
    fn reserve_space(&self, mib: u64) -> Result<SnapshotSpace, VmmError> {
        self.warm.prioritize(
            self,
            CreateCheck::default(),
            crate::firecracker::warm::CapacityRequest::Return { disk: mib },
            |_, _| {
                let machines = self.machines()?;
                self.check_disk(&machines, mib)?;
                self.snapshot_disk_mib.fetch_add(mib, Ordering::AcqRel);
                Ok(SnapshotSpace {
                    reserved: Arc::clone(&self.snapshot_disk_mib),
                    mib,
                })
            },
        )
    }
}

impl Machine {
    /// After every change of `away` in the journal.
    fn follow(&self, journal: &Journal) -> Result<(), VmmError> {
        let (disk, image) = reserved_mib(&self.record, journal);
        self.reserved_disk_mib.store(disk, Ordering::Release);
        self.sleep_image_mib.store(image, Ordering::Release);
        *self.away.lock().map_err(lock_error)? = journal.away.as_ref().map(|away| away.stage);
        Ok(())
    }
}

impl Return {
    fn current(&self) -> Result<Option<Journal>, VmmError> {
        if self.vm.lease_expired.load(Ordering::Acquire) {
            return Ok(None);
        }
        let Some(mut journal) = current_sleep(&self.vm, self.id, self.parked_at_ms)? else {
            return Ok(None);
        };
        // The download can take longer than the lease that the sandbox fell asleep with.
        journal
            .refresh_lease(&self.vm.directory)
            .map_err(driver_error)?;
        let leased = journal
            .lease
            .is_some_and(|lease| !lease.due(self.boot_id, journal.compatibility.boot_id));
        Ok((leased && journal.away.as_ref() == Some(&self.away)).then_some(journal))
    }

    fn create(&self, name: &str, bytes: u64) -> Result<File, VmmError> {
        let path = self.vm.directory.join(name);
        unlink(&path).map_err(driver_error)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .map_err(driver_error)?;
        let owner = self.vm.uid();
        // Only root can choose the group, and not every test runs as root.
        let group = (!cfg!(test) || unsafe { libc::geteuid() } == 0).then_some(owner);
        fchown(&file, Some(owner), group).map_err(driver_error)?;
        file.set_len(bytes).map_err(driver_error)?;
        Ok(file)
    }

    /// Runs `commit` on the journal while nothing else can touch the sandbox.
    fn commit(
        &self,
        commit: impl FnOnce(&mut Journal) -> Result<(), VmmError>,
    ) -> Result<(), VmmError> {
        let deadline = Instant::now() + LONGEST_LOCK;
        let _lifecycle = loop {
            match lifecycle(&self.vm) {
                Err(VmmError::SleepBusy)
                    if Instant::now() < deadline && !self.vm.removing.load(Ordering::Acquire) =>
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                locked => break locked?,
            }
        };
        let _updates = self.vm.sleep_lease_updates.lock().map_err(lock_error)?;
        let mut journal = self.current()?.ok_or(VmmError::SleepBusy)?;
        commit(&mut journal)?;
        #[cfg(test)]
        checkpoint_test_fault("arrived_files");
        journal.away = None;
        journal.save(&self.vm.directory).map_err(driver_error)?;
        #[cfg(test)]
        checkpoint_test_fault("arrived_saved");
        // Counted twice until the download gives back its room.
        self.vm.follow(&journal)
    }

    fn install(&self, name: &str, target: &str) -> Result<(), VmmError> {
        fs::rename(self.vm.directory.join(name), self.vm.root().join(target)).map_err(driver_error)
    }
}

impl SleepReturn for Return {
    fn away(&self) -> &SleepAway {
        &self.away
    }

    fn layout(&self) -> &DiskLayout {
        &self.layout
    }

    fn memory_bytes(&self) -> Option<u64> {
        self.memory.map(|saved| saved.bytes)
    }

    fn goes_on(&self) -> bool {
        matches!(self.current(), Ok(Some(_)))
    }

    fn files(&self) -> Result<ArrivingFiles, VmmError> {
        Ok(ArrivingFiles {
            disk: self.create(ARRIVING_DISK, self.layout.bytes)?,
            memory: self
                .memory
                .map(|saved| self.create(ARRIVING_MEMORY, saved.bytes))
                .transpose()?,
        })
    }

    fn keep_local(&self) -> Result<(), VmmError> {
        if self.away.stage != AwayStage::Leaving {
            return Err(VmmError::SleepBusy);
        }
        self.commit(|_| Ok(()))
    }

    fn finish(&self, state: Option<&[u8]>) -> Result<(), VmmError> {
        // Long reads come first, so that a delete never waits for them.
        let arrived = match (self.memory, state) {
            (Some(saved), Some(state)) => {
                let file = self.create(ARRIVING_STATE, state.len() as u64)?;
                std::os::unix::fs::FileExt::write_all_at(&file, state, 0).map_err(driver_error)?;
                let memory =
                    File::open(self.vm.directory.join(ARRIVING_MEMORY)).map_err(driver_error)?;
                let digest = if saved.sparse {
                    extents::digest(&memory, &|| Ok(()), &driver_error)?.0
                } else {
                    image::file_digest(&memory)?
                };
                let stored = memory.metadata().map_err(driver_error)?.blocks() * 512;
                Some((saved, stored, [digest, image::file_digest(state)?]))
            }
            _ => None,
        };
        let drive = crate::firecracker::rootfs::writable_drive(self.layout.base_sha256.is_some());
        self.commit(|journal| {
            // Until the journal is saved, the sandbox counts as away. A crash in between
            // downloads everything again with the same claim.
            self.install(ARRIVING_DISK, drive)?;
            if let Some((saved, stored, digests)) = arrived {
                self.install(ARRIVING_MEMORY, SLEEP_MEMORY)?;
                self.install(ARRIVING_STATE, SLEEP_VMSTATE)?;
                journal.stored_memory_bytes = saved.sparse.then_some(stored);
                journal.state_bytes = state.map_or(0, <[u8]>::len) as u64;
                // The next check then needs no third read of the memory.
                *self.vm.verified_sleep_image.lock().map_err(lock_error)? = Some(VerifiedImage {
                    stamps: ImageStamp::pair(self.vm.root()).map_err(driver_error)?,
                    digests: digests.clone(),
                    sparse: saved.sparse,
                    valid: true,
                });
                journal.digests = Some(digests);
            } else {
                // Here they still count as away. Later they could belong to a newer sleep.
                discard_files(self.vm.root(), RemoveCheckpoint::Authorized)
                    .map_err(driver_error)?;
                journal.forget_memory();
            }
            for directory in [self.vm.root(), &self.vm.directory] {
                File::open(directory)
                    .and_then(|directory| directory.sync_all())
                    .map_err(driver_error)?;
            }
            Ok(())
        })
    }
}

impl Drop for Return {
    fn drop(&mut self) {
        // The room is given back after this.
        if let Err(error) = remove_arriving(&self.vm.directory)
            && error.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(sandbox = %self.id, %error, "could not remove an unfinished download");
        }
    }
}

#[cfg(test)]
mod tests;
