use super::*;
use crate::unix_millis;

const MARKER: &str = "retain.json";

#[derive(Deserialize, Serialize)]
struct RetainedDisk {
    sandbox_id: Uuid,
    disk_mib: u64,
    #[serde(default)]
    lease: Option<VmLease>,
    #[serde(default)]
    expired: bool,
}

impl Firecracker {
    pub(super) fn persist_lease(&self, id: Uuid, lease: VmLease) -> Result<bool, VmmError> {
        let machine = match self.machine(id) {
            Ok(machine) => machine,
            Err(VmmError::NotFound(_)) => {
                return Ok(matches!(self.retained_status(id)?,
                LeaseStatus::Retired { lease: Some(current), .. } if current == lease));
            }
            Err(error) => return Err(error),
        };
        let _lifecycle = machine.lifecycle.lock().map_err(lock_error)?;
        let path = machine.directory.join(MARKER);
        let previous = match read_json::<RetainedDisk>(&path) {
            Ok(record) => record.lease,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let archived = self.archived_status(id)?;
                if let LeaseStatus::Retired { lease: current, .. } = archived {
                    return Ok(current == Some(lease));
                }
                None
            }
            Err(error) => return Err(driver_error(error)),
        };
        if previous == Some(lease) {
            return Ok(true);
        }
        if previous.map_or(lease.revision != 1, |old| lease.revision <= old.revision)
            || machine.removing.load(Ordering::Acquire)
            || !machine.alive().map_err(driver_error)?
            || !self
                .leases
                .set(id, &machine, previous, lease)
                .map_err(driver_error)?
        {
            return Ok(false);
        }
        let record = RetainedDisk {
            sandbox_id: id,
            disk_mib: disk_mib(
                &machine.record.config.resources,
                Path::new(&machine.record.config.image.kernel_ref),
            ),
            lease: Some(lease),
            expired: false,
        };
        // The API has journaled the lease change before dispatch. Arm the new
        // cutoff while the previous lease is live. If persistence fails, stop
        // compute and leave the API to reconcile the durable outcome.
        if let Err(error) = write_json(&path, &record) {
            self.leases
                .stop_after_write_error(id)
                .map_err(driver_error)?;
            return Err(driver_error(error));
        }
        machine.retain_disk.store(true, Ordering::Release);
        Ok(true)
    }

    pub(super) fn retained_status(&self, id: Uuid) -> Result<LeaseStatus, VmmError> {
        match self.machine(id) {
            // Keep the reservation charged until the exit reaper has verified
            // process exit and completed disk and network retirement.
            Ok(_) => Ok(LeaseStatus::Live),
            Err(VmmError::NotFound(_)) => self.archived_status(id),
            Err(error) => Err(error),
        }
    }

    fn archived_status(&self, id: Uuid) -> Result<LeaseStatus, VmmError> {
        let _disks = self.retained.lock().map_err(lock_error)?;
        let path = self.retained_dir.join(id.to_string()).join(MARKER);
        match read_json::<RetainedDisk>(&path) {
            Ok(record) => Ok(LeaseStatus::Retired {
                lease: record.lease,
                expired: record.expired,
            }),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(LeaseStatus::Missing),
            Err(error) => Err(driver_error(error)),
        }
    }

    pub(super) fn retire_retained(&self, id: Uuid) -> Result<(), VmmError> {
        let machine = match self.machine(id) {
            Ok(machine) => machine,
            Err(VmmError::NotFound(_)) => return Ok(()),
            Err(error) => return Err(error),
        };
        let _lifecycle = machine.lifecycle.lock().map_err(lock_error)?;
        self.retire_locked(id, &machine)
    }

    pub(super) fn retire_locked(&self, id: Uuid, machine: &Arc<Machine>) -> Result<(), VmmError> {
        let _disks = self.retained.lock().map_err(lock_error)?;
        if !self
            .machines()?
            .get(&id)
            .is_some_and(|entry| Arc::ptr_eq(entry, machine))
        {
            return Ok(());
        }
        machine.removing.store(true, Ordering::Release);
        machine.terminate().map_err(driver_error)?;
        let record = marker(&machine.directory, &self.retained_dir, id).map_err(driver_error)?;
        record
            .mark_expired(
                &machine.directory,
                machine.lease_expired.load(Ordering::Acquire),
            )
            .map_err(driver_error)?;
        if machine.network_started.load(Ordering::Relaxed) {
            machine
                .record
                .network
                .remove(&self.host_network)
                .map_err(driver_error)?;
        }
        archive(&machine.directory, &self.retained_dir, &record).map_err(driver_error)?;
        let mut machines = self.machines()?;
        self.retained_disk_mib
            .fetch_add(record.disk_mib, Ordering::AcqRel);
        machines.remove(&id);
        self.network_pool.release(machine.record.slot);
        self.leases.remove(id);
        Ok(())
    }

    pub(super) fn delete_retained(&self, id: Uuid) -> Result<(), VmmError> {
        let _disks = self.retained.lock().map_err(lock_error)?;
        let dir = self.retained_dir.join(id.to_string());
        let tombstone = dir.with_extension("deleting");
        // Rename first so startup can finish a delete interrupted by a crash.
        // Free the disk reservation only after the directory is actually removed.
        let record: RetainedDisk =
            match read_json::<RetainedDisk>(&dir.join(MARKER)).or_else(|error| {
                if error.kind() != io::ErrorKind::NotFound {
                    return Err(error);
                }
                read_json(&tombstone.with_extension("delete.json"))
            }) {
                Ok(record) if record.sandbox_id == id => record,
                Ok(_) => {
                    return Err(driver_error(io::Error::other(
                        "invalid retained sandbox ID",
                    )));
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(error) => return Err(driver_error(error)),
            };
        let receipt = tombstone.with_extension("delete.json");
        if dir.exists() {
            write_json(&receipt, &record).map_err(driver_error)?;
            fs::rename(&dir, &tombstone).map_err(driver_error)?;
            File::open(&self.retained_dir)
                .and_then(|dir| dir.sync_all())
                .map_err(driver_error)?;
        }
        finish_delete(&tombstone, &receipt, &self.retained_dir).map_err(driver_error)?;
        self.retained_disk_mib
            .fetch_sub(record.disk_mib, Ordering::AcqRel);
        Ok(())
    }
}

impl RetainedDisk {
    fn mark_expired(&self, directory: &Path, expired: bool) -> io::Result<()> {
        if expired && !self.expired && directory.exists() {
            let record = Self {
                expired: true,
                ..*self
            };
            write_json(&directory.join(MARKER), &record)?;
        }
        Ok(())
    }
}

pub(super) fn recover_retained(instances: &Path, retained: &Path) -> io::Result<u64> {
    let now = unix_millis().map_err(io::Error::other)?;
    for entry in fs::read_dir(instances)? {
        let path = entry?.path();
        if path
            .file_name()
            .and_then(|id| id.to_str())
            .and_then(|id| Uuid::parse_str(id).ok())
            .is_none()
        {
            continue;
        }
        match read_json::<RetainedDisk>(&path.join(MARKER)) {
            Ok(record) => {
                record.mark_expired(
                    &path,
                    record.lease.is_some_and(|lease| lease.expires_at_ms <= now),
                )?;
                archive(&path, retained, &record)?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    let mut total = 0;
    for entry in fs::read_dir(retained)? {
        let path = entry?.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if let Some(id) = name
            .strip_suffix(".delete.json")
            .and_then(|id| Uuid::parse_str(id).ok())
        {
            let dir = retained.join(id.to_string());
            if dir.exists() {
                // The delete was recorded but the rename was interrupted.
                fs::rename(&dir, dir.with_extension("deleting"))?;
            }
            finish_delete(&dir.with_extension("deleting"), &path, retained)?;
        }
    }
    for entry in fs::read_dir(retained)? {
        let path = entry?.path();
        if path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| Uuid::parse_str(name).ok())
            .is_some()
        {
            let record: RetainedDisk = read_json(&path.join(MARKER))?;
            total += record.disk_mib;
        }
    }
    Ok(total)
}

fn marker(source: &Path, retained: &Path, id: Uuid) -> io::Result<RetainedDisk> {
    read_json(&source.join(MARKER)).or_else(|error| {
        if error.kind() != io::ErrorKind::NotFound {
            return Err(error);
        }
        read_json(&retained.join(id.to_string()).join(MARKER))
    })
}

fn archive(source: &Path, retained: &Path, record: &RetainedDisk) -> io::Result<()> {
    let destination = retained.join(record.sandbox_id.to_string());
    if source.exists() {
        fs::rename(source, destination)?;
    }
    File::open(retained)?.sync_all()?;
    File::open(source.parent().expect("jail has a parent"))?.sync_all()
}

fn finish_delete(tombstone: &Path, receipt: &Path, retained: &Path) -> io::Result<()> {
    match fs::remove_dir_all(tombstone) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    File::open(retained)?.sync_all()?;
    unlink(receipt)?;
    File::open(retained)?.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_restart_preserves_marked_disks_and_completes_recorded_deletes() {
        let root = tempfile::tempdir().unwrap();
        let instances = root.path().join("instances");
        let retained = root.path().join("retained");
        fs::create_dir(&instances).unwrap();
        fs::create_dir(&retained).unwrap();
        let physical = instances.join(Uuid::new_v4().to_string());
        fs::create_dir(&physical).unwrap();
        fs::write(physical.join("disk"), b"customer data").unwrap();
        let sandbox_id = Uuid::new_v4();
        let record = RetainedDisk {
            sandbox_id,
            disk_mib: 32,
            lease: Some(VmLease {
                revision: 2,
                expires_at_ms: 1,
            }),
            expired: false,
        };
        write_json(&physical.join(MARKER), &record).unwrap();
        assert_eq!(recover_retained(&instances, &retained).unwrap(), 32);
        let destination = retained.join(sandbox_id.to_string());
        assert_eq!(
            fs::read(destination.join("disk")).unwrap(),
            b"customer data"
        );
        assert_eq!(recover_retained(&instances, &retained).unwrap(), 32);
        let archived: RetainedDisk = read_json(&destination.join(MARKER)).unwrap();
        assert!(archived.expired);
        assert_eq!(archived.lease, record.lease);
        write_json(&destination.with_extension("delete.json"), &record).unwrap();
        assert_eq!(recover_retained(&instances, &retained).unwrap(), 0);
        assert_eq!(fs::read_dir(&retained).unwrap().count(), 0);
    }
}
