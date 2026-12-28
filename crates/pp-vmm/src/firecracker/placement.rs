use super::*;
use crate::{PlacementLease, PlacementPreparation};

const SOURCE_SUFFIX: &str = "placement-source";

#[derive(Deserialize, Serialize)]
struct Launch {
    generation: u64,
    boot_id: Uuid,
    ready_at_ms: Option<u64>,
    #[serde(default)]
    fenced: bool,
}

#[cfg(test)]
pub(super) fn pause_placement_test(id: Uuid, step: &str) {
    if std::env::var("PP_TEST_PLACEMENT_PAUSE").as_deref() == Ok(step) {
        let directory =
            std::env::var_os("PP_WARM_POOL_TEST_DIR").expect("isolated placement fixture");
        fs::write(PathBuf::from(directory).join(format!("{id}.{step}")), b"").unwrap();
        loop {
            std::thread::park();
        }
    }
}

impl Firecracker {
    fn placement_path(&self, id: Uuid) -> PathBuf {
        self.upgrade_state.join(format!("placement-{id}.json"))
    }

    pub(super) fn placement_guest_allowed(
        &self,
        id: Uuid,
        generation: u64,
    ) -> Result<(), VmmError> {
        match read_json::<Launch>(&self.placement_path(id)) {
            Ok(saved)
                if saved.fenced
                    || saved.generation != generation
                    || saved.ready_at_ms.is_none() =>
            {
                Err(VmmError::NotFound(id))
            }
            Ok(saved) if saved.boot_id != self.boot_id => Err(VmmError::BootConfirmationRequired),
            Ok(_) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound && generation == 1 => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Err(VmmError::NotFound(id)),
            Err(error) => Err(driver_error(error)),
        }
    }

    pub(super) fn fence_placement_launch(&self, id: Uuid, generation: u64) -> Result<(), VmmError> {
        if crate::retained_cutover_held() {
            return Err(VmmError::SleepBusy);
        }
        let path = self.placement_path(id);
        match read_json::<Launch>(&path) {
            Ok(saved) if saved.generation > generation => return Err(VmmError::NotFound(id)),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(driver_error(error)),
        }
        write_json(
            &path,
            &Launch {
                generation,
                boot_id: self.boot_id,
                ready_at_ms: None,
                fenced: true,
            },
        )
        .map_err(driver_error)
    }

    pub(super) fn claim_placement(
        &self,
        id: Uuid,
        order: PlacementLease,
        retained: bool,
    ) -> Result<PlacementPreparation, VmmError> {
        if order.boot_id != self.boot_id {
            return Err(VmmError::BootConfirmationRequired);
        }
        if crate::retained_cutover_held() {
            return Err(VmmError::SleepBusy);
        }
        let path = self.placement_path(id);
        match read_json::<Launch>(&path) {
            Ok(saved) if saved.generation > order.generation => {
                return Err(VmmError::InvalidState {
                    id,
                    operation: "launch a stale placement",
                });
            }
            Ok(saved) if saved.generation == order.generation => {
                if saved.fenced {
                    return Err(VmmError::NotFound(id));
                }
                if saved.boot_id == order.boot_id
                    && let Some(ready) = saved.ready_at_ms
                    && let Ok(machine) = self.machine(id)
                    && machine.alive().map_err(driver_error)?
                    && self.leases.current(id).map_err(driver_error)?.is_some()
                {
                    let _disks = self.retained.lock().map_err(lock_error)?;
                    self.reconcile_placement_source(id, true)?;
                    return Ok(PlacementPreparation::Ready(ready));
                }
                // An interrupted launch never starts twice. Fence any remaining
                // compute and keep a recoverable disk before returning the result.
                self.complete_placement(id, false)?;
                return Ok(PlacementPreparation::Stopped);
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(driver_error(error)),
        }
        let safe = if retained {
            matches!(self.retained_status(id)?, crate::LeaseStatus::Retired {
                lease: Some(previous), expired: false,
            } if order.lease.revision > previous.revision
                && order.lease.expires_at_ms <= previous.expires_at_ms)
        } else {
            self.confirm_hosted_disk_missing(id)?
        };
        if !safe
            || self
                .retained_dir
                .join(id.to_string())
                .with_extension(SOURCE_SUFFIX)
                .try_exists()
                .map_err(driver_error)?
        {
            return Err(VmmError::InvalidState {
                id,
                operation: "place over existing or uncertain storage",
            });
        }
        if retained {
            self.verify_no_placement_jail(id)?;
        }
        write_json(
            &path,
            &Launch {
                generation: order.generation,
                boot_id: order.boot_id,
                ready_at_ms: None,
                fenced: false,
            },
        )
        .map_err(driver_error)?;
        #[cfg(test)]
        pause_placement_test(id, "intent");
        if crate::unix_millis()? >= order.lease.expires_at_ms {
            return Ok(PlacementPreparation::Stopped);
        }
        Ok(PlacementPreparation::New)
    }

    pub(super) fn stage_placement_source(
        &self,
        id: Uuid,
    ) -> Result<(BackupDisk, DiskLayout), VmmError> {
        let (disk, layout, _) = self.capture_retained_backup(id)?;
        #[cfg(test)]
        pause_placement_test(id, "copy");
        let _disks = self.retained.lock().map_err(lock_error)?;
        let archive = self.retained_dir.join(id.to_string());
        let source = archive.with_extension(SOURCE_SUFFIX);
        if source.try_exists().map_err(driver_error)? {
            return Err(VmmError::InvalidState {
                id,
                operation: "stage another retained source",
            });
        }
        fs::rename(&archive, &source).map_err(driver_error)?;
        File::open(&self.retained_dir)
            .and_then(|dir| dir.sync_all())
            .map_err(driver_error)?;
        #[cfg(test)]
        pause_placement_test(id, "source_renamed");
        Ok((disk, layout))
    }

    pub(super) fn complete_placement(&self, id: Uuid, ready: bool) -> Result<u64, VmmError> {
        if !ready {
            match self.machine(id) {
                Ok(vm) => {
                    if retained::hosted_lease_sandbox(&vm.directory)
                        .map_err(driver_error)?
                        .is_some()
                    {
                        self.retire_retained(id)?;
                    } else {
                        self.remove_vm(id, true, false)?;
                    }
                }
                Err(VmmError::NotFound(_)) => {}
                Err(error) => return Err(error),
            }
            let _disks = self.retained.lock().map_err(lock_error)?;
            self.reconcile_placement_source(id, false)?;
            return Ok(0);
        }
        let machine = self.machine(id)?;
        let _lifecycle = machine.lifecycle.lock().map_err(lock_error)?;
        if !machine.alive().map_err(driver_error)?
            || self.leases.current(id).map_err(driver_error)?.is_none()
        {
            return Err(VmmError::InvalidState {
                id,
                operation: "publish placement readiness",
            });
        }
        #[cfg(test)]
        pause_placement_test(id, "guest_ready");
        let path = self.placement_path(id);
        let mut launch: Launch = read_json(&path).map_err(driver_error)?;
        let ready = crate::unix_millis()?;
        launch.ready_at_ms = Some(ready);
        write_json(&path, &launch).map_err(driver_error)?;
        #[cfg(test)]
        pause_placement_test(id, "ready_saved");
        let _disks = self.retained.lock().map_err(lock_error)?;
        self.reconcile_placement_source(id, true)?;
        Ok(ready)
    }

    fn reconcile_placement_source(&self, id: Uuid, discard: bool) -> Result<(), VmmError> {
        if let Some(released) =
            recover_source(&self.retained_dir, id, discard).map_err(driver_error)?
        {
            self.retained_disk_mib.fetch_sub(released, Ordering::AcqRel);
        }
        Ok(())
    }

    pub(super) fn delete_placement_source(&self, id: Uuid) -> Result<(), VmmError> {
        let _disks = self.retained.lock().map_err(lock_error)?;
        self.reconcile_placement_source(id, true)
    }

    pub(super) fn discard_retired_memory(&self, id: Uuid) -> Result<(), VmmError> {
        let _disks = self.retained.lock().map_err(lock_error)?;
        let directory = self.retained_dir.join(id.to_string());
        match fs::symlink_metadata(&directory) {
            Ok(metadata) if metadata.is_dir() => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(driver_error(error)),
            Ok(_) => {
                return Err(VmmError::InvalidState {
                    id,
                    operation: "discard retained memory",
                });
            }
        }
        let root = directory.join("root");
        for file in [
            root.join("sleep-memory"),
            root.join("sleep-vmstate"),
            directory.join("sleep.json"),
        ] {
            match fs::remove_file(file) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(driver_error(error)),
            }
        }
        File::open(root)
            .and_then(|dir| dir.sync_all())
            .map_err(driver_error)?;
        File::open(directory)
            .and_then(|dir| dir.sync_all())
            .map_err(driver_error)
    }
}

const DISCARD_SUFFIX: &str = "placement-discard";
const DISCARD_RECEIPT: &str = "placement-discard.json";

fn recover_source(retained: &Path, id: Uuid, discard: bool) -> io::Result<Option<u64>> {
    let archive = retained.join(id.to_string());
    let source = archive.with_extension(SOURCE_SUFFIX);
    let receipt = archive.with_extension(DISCARD_RECEIPT);
    let deleting = archive.with_extension(DISCARD_SUFFIX);
    let charge: u64 = match read_json(&receipt) {
        Ok(charge) => charge,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if deleting.try_exists()? {
                return Err(io::Error::other("placement discard has no receipt"));
            }
            if !source.try_exists()? {
                return Ok(None);
            }
            if !discard && !archive.try_exists()? {
                fs::rename(&source, &archive)?;
                File::open(retained)?.sync_all()?;
                return Ok(None);
            }
            let charge = retained::placement_source_charge(&source, id)?;
            write_json(&receipt, &charge)?;
            #[cfg(test)]
            pause_placement_test(id, "discard_saved");
            charge
        }
        Err(error) => return Err(error),
    };
    // Never recursively remove the only visible source. The receipt remains
    // readable if a crash interrupts removal of the old lease marker.
    if source.try_exists()? {
        if deleting.try_exists()? {
            return Err(io::Error::other("ambiguous placement discard"));
        }
        fs::rename(&source, &deleting)?;
        File::open(retained)?.sync_all()?;
        #[cfg(test)]
        pause_placement_test(id, "discard_renamed");
    }
    match fs::remove_dir_all(&deleting) {
        Ok(()) => File::open(retained)?.sync_all()?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    fs::remove_file(&receipt)?;
    File::open(retained)?.sync_all()?;
    Ok(Some(charge))
}

/// Process only after startup has archived any departed candidate.
pub(super) fn recover_sources(retained: &Path) -> io::Result<()> {
    let mut ids = std::collections::BTreeSet::new();
    for entry in fs::read_dir(retained)? {
        let name = entry?.file_name();
        let Some(name) = name.to_str() else { continue };
        if let Some(id) = [SOURCE_SUFFIX, DISCARD_SUFFIX, DISCARD_RECEIPT]
            .into_iter()
            .find_map(|suffix| {
                name.strip_suffix(suffix)
                    .and_then(|prefix| prefix.strip_suffix('.'))
            })
            .and_then(|id| id.parse().ok())
        {
            ids.insert(id);
        }
    }
    for id in ids {
        recover_source(retained, id, false)?;
    }
    Ok(())
}
