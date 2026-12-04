use super::*;

const MARKER: &str = "retain.json";

#[derive(Deserialize, Serialize)]
struct RetainedDisk {
    sandbox_id: Uuid,
    disk_mib: u64,
}

impl Firecracker {
    pub(super) fn mark_retained(&self, id: Uuid) -> Result<(), VmmError> {
        let machine = self.machine(id)?;
        let _lifecycle = machine.lifecycle.lock().map_err(lock_error)?;
        if machine.removing.load(Ordering::Acquire) || !machine.alive().map_err(driver_error)? {
            return Err(VmmError::NotFound(id));
        }
        let record = RetainedDisk {
            sandbox_id: id,
            disk_mib: disk_mib(
                &machine.record.config.resources,
                Path::new(&machine.record.config.image.kernel_ref),
            ),
        };
        write_json(&machine.directory.join(MARKER), &record).map_err(driver_error)?;
        machine.retain_disk.store(true, Ordering::Release);
        Ok(())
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
        let record = marker(&machine.directory, &self.retained_dir, id).map_err(driver_error)?;
        machine.terminate().map_err(driver_error)?;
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

pub(super) fn recover_retained(instances: &Path, retained: &Path) -> io::Result<u64> {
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
            Ok(record) => archive(&path, retained, &record)?,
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
        };
        write_json(&physical.join(MARKER), &record).unwrap();
        assert_eq!(recover_retained(&instances, &retained).unwrap(), 32);
        let destination = retained.join(sandbox_id.to_string());
        assert_eq!(
            fs::read(destination.join("disk")).unwrap(),
            b"customer data"
        );
        assert_eq!(recover_retained(&instances, &retained).unwrap(), 32);
        write_json(&destination.with_extension("delete.json"), &record).unwrap();
        assert_eq!(recover_retained(&instances, &retained).unwrap(), 0);
        assert_eq!(fs::read_dir(&retained).unwrap().count(), 0);
    }
}
