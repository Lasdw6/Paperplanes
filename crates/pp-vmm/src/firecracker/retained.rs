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
    #[serde(default)]
    expiry_observed: bool,
    #[serde(default)]
    boot_deadline: Option<BootDeadline>,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
struct BootDeadline {
    boot_id: Uuid,
    expires_at_ms: u64,
}

pub(super) fn placement_source_charge(path: &Path, id: Uuid) -> io::Result<u64> {
    let record: RetainedDisk = read_json(&path.join(MARKER))?;
    if record.sandbox_id != id {
        return Err(io::Error::other("invalid retained placement source"));
    }
    Ok(record.disk_mib)
}

pub(super) fn jail_retention_owner(jail: &Path) -> io::Result<Option<Uuid>> {
    match record_recovery::read_record::<RetainedDisk>(&jail.join(MARKER)) {
        Ok(record) if !record.sandbox_id.is_nil() => Ok(Some(record.sandbox_id)),
        Ok(_) => Err(io::Error::other(
            "retained disk record does not identify a sandbox",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub(super) fn hosted_lease_sandbox(jail: &Path) -> io::Result<Option<Uuid>> {
    let path = jail.join(MARKER);
    match fs::symlink_metadata(&path) {
        Ok(metadata)
            if metadata.is_file() && metadata.uid() == 0 && metadata.mode() & 0o022 == 0 => {}
        Ok(_) => return Err(io::Error::other("invalid hosted lease marker")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    }
    let record = read_json::<RetainedDisk>(&path)?;
    if record.sandbox_id.is_nil() || record.lease.is_none() {
        return Err(io::Error::other(
            "hosted lease marker does not identify a lease",
        ));
    }
    Ok(Some(record.sandbox_id))
}

pub(super) fn saved_lease(directory: &Path, boot_id: Uuid) -> io::Result<Option<(VmLease, u64)>> {
    let record: RetainedDisk = read_json(&directory.join(MARKER))?;
    Ok(record
        .lease
        .zip(
            record
                .boot_deadline
                .filter(|deadline| deadline.boot_id == boot_id),
        )
        .map(|(lease, deadline)| (lease, deadline.expires_at_ms)))
}

/// A hosted sandbox whose VM ran in an earlier boot of this machine, and whose
/// lease goes on: its ID, that boot, the lease, and when its record was written.
pub(super) fn lease_from_earlier_boot(
    directory: &Path,
    boot_id: Uuid,
) -> io::Result<Option<(Uuid, Uuid, VmLease, u64)>> {
    if hosted_lease_sandbox(directory)?.is_none() {
        return Ok(None);
    }
    let path = directory.join(MARKER);
    let record: RetainedDisk = read_json(&path)?;
    let now = unix_millis().map_err(io::Error::other)?;
    let written = fs::metadata(&path)?.modified()?;
    let written = written
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64);
    Ok(record
        .lease
        .zip(record.boot_deadline)
        .filter(|(lease, deadline)| {
            deadline.boot_id != boot_id
                && lease.expires_at_ms > now
                && !record.expired
                && !record.expiry_observed
        })
        .map(|(lease, deadline)| (record.sandbox_id, deadline.boot_id, lease, written.min(now))))
}

pub(super) fn held_sleep_lease(
    dir: &Path,
    boot: Uuid,
) -> io::Result<Option<(Uuid, VmLease, u64, u64)>> {
    if hosted_lease_sandbox(dir)?.is_none() {
        return Ok(None);
    }
    let record: RetainedDisk = read_json(&dir.join(MARKER))?;
    Ok(record
        .lease
        .zip(record.boot_deadline)
        .filter(|(_, deadline)| {
            deadline.boot_id == boot && !record.expired && !record.expiry_observed
        })
        .map(|(lease, deadline)| {
            (
                record.sandbox_id,
                lease,
                deadline.expires_at_ms,
                record.disk_mib,
            )
        }))
}

pub(super) fn update_waking_lease(
    directory: &Path,
    boot_id: Uuid,
    lease: VmLease,
    expires_at_ms: u64,
) -> io::Result<()> {
    let path = directory.join(MARKER);
    let mut record: RetainedDisk = read_json(&path)?;
    record.lease = Some(lease);
    record.boot_deadline = Some(BootDeadline {
        boot_id,
        expires_at_ms,
    });
    write_json(&path, &record)
}

pub(super) fn expire_sleeping_lease(
    directory: &Path,
    boot_id: Uuid,
    lease: VmLease,
    expires_at_ms: u64,
) -> io::Result<()> {
    let path = directory.join(MARKER);
    let mut record: RetainedDisk = read_json(&path)?;
    record.lease = Some(lease);
    record.boot_deadline = Some(BootDeadline {
        boot_id,
        expires_at_ms,
    });
    record.expired = true;
    record.expiry_observed = true;
    write_json(&path, &record)
}

#[derive(Deserialize)]
struct HeldRecovery {
    sandbox_id: Uuid,
    lease: VmLease,
}

pub(super) fn held_recovery_lease(instances: &Path, sandbox: Uuid) -> io::Result<Option<VmLease>> {
    let directory = instances.join(format!("{sandbox}.held-recovery"));
    match fs::symlink_metadata(&directory) {
        Ok(metadata)
            if metadata.is_dir() && metadata.uid() == 0 && metadata.mode() & 0o022 == 0 => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
        Ok(_) => return Err(io::Error::other("invalid held sleeper quarantine")),
    }
    let marker = directory.join("held-recovery.json");
    let metadata = fs::symlink_metadata(&marker)?;
    if !metadata.is_file() || metadata.uid() != 0 || metadata.mode() & 0o077 != 0 {
        return Err(io::Error::other("invalid held sleeper recovery record"));
    }
    let record: HeldRecovery = read_json(&marker)?;
    if record.sandbox_id != sandbox || record.lease.revision == 0 || record.lease.expires_at_ms == 0
    {
        return Err(io::Error::other(
            "invalid held sleeper recovery owner or lease",
        ));
    }
    Ok(Some(record.lease))
}

impl Firecracker {
    pub(super) fn mark_placement_lease(
        &self,
        id: Uuid,
        machine: &Arc<Machine>,
        order: crate::PlacementLease,
    ) -> Result<(), VmmError> {
        if order.boot_id != self.boot_id || unix_millis()? >= order.lease.expires_at_ms {
            return Err(VmmError::BootConfirmationRequired);
        }
        let record = RetainedDisk {
            sandbox_id: id,
            disk_mib: disk_mib(&machine.record.config.resources),
            lease: Some(order.lease),
            expired: false,
            expiry_observed: false,
            boot_deadline: None,
        };
        // Startup must recognize and fence this jail even if the node dies
        // between starting Firecracker and attaching the watchdog.
        write_json(&machine.directory.join(MARKER), &record).map_err(driver_error)?;
        machine.hosted.store(true, Ordering::Release);
        machine.retain_disk.store(true, Ordering::Release);
        Ok(())
    }

    pub(super) fn arm_placement_lease(
        &self,
        id: Uuid,
        machine: &Arc<Machine>,
        order: crate::PlacementLease,
    ) -> Result<(), VmmError> {
        let remaining = order.maximum_expires_at_ms.saturating_sub(unix_millis()?);
        let maximum = u32::try_from(remaining.div_ceil(1000))
            .map_err(|error| driver_error(io::Error::other(error)))?;
        let window = leases::LeaseWindow::new(maximum).map_err(driver_error)?;
        let Some(cutoff) = window.deadline(order.lease) else {
            return Err(VmmError::InvalidState {
                id,
                operation: "install placement lease",
            });
        };
        if !self
            .leases
            .install(id, machine, window, order.lease)
            .map_err(driver_error)?
        {
            return Err(VmmError::InvalidState {
                id,
                operation: "install placement lease",
            });
        }
        let path = machine.directory.join(MARKER);
        let mut record: RetainedDisk = read_json(&path).map_err(driver_error)?;
        record.boot_deadline = Some(BootDeadline {
            boot_id: self.boot_id,
            expires_at_ms: cutoff,
        });
        write_json(&path, &record).map_err(driver_error)
    }

    pub(super) fn persist_initial_lease(
        &self,
        id: Uuid,
        seconds: u32,
        maximum_seconds: u32,
    ) -> Result<u64, VmmError> {
        let rejected = VmmError::InvalidState {
            id,
            operation: "install initial lease",
        };
        if seconds == 0 || seconds > maximum_seconds {
            return Err(rejected);
        }
        let machine = self.machine(id)?;
        let _lifecycle = machine.lifecycle.lock().map_err(lock_error)?;
        machine.require_unparked().map_err(driver_error)?;
        if machine.internal.load(Ordering::Acquire)
            || machine.removing.load(Ordering::Acquire)
            || !machine.alive().map_err(driver_error)?
            || machine.retain_disk.load(Ordering::Acquire)
        {
            return Err(rejected);
        }
        machine.hosted.store(true, Ordering::Release);
        let window = leases::LeaseWindow::new(maximum_seconds).map_err(driver_error)?;
        let lease = VmLease {
            revision: 1,
            expires_at_ms: window.wall_ms + u64::from(seconds) * 1000,
        };
        if !self
            .leases
            .install(id, &machine, window, lease)
            .map_err(driver_error)?
        {
            return Err(rejected);
        }
        let record = RetainedDisk {
            sandbox_id: id,
            disk_mib: disk_mib(&machine.record.config.resources),
            lease: Some(lease),
            expired: false,
            expiry_observed: false,
            boot_deadline: window.deadline(lease).map(|expires_at_ms| BootDeadline {
                boot_id: self.boot_id,
                expires_at_ms,
            }),
        };
        write_json(&machine.directory.join(MARKER), &record).map_err(driver_error)?;
        machine.retain_disk.store(true, Ordering::Release);
        if !machine.alive().map_err(driver_error)? || machine.lease_expired.load(Ordering::Acquire)
        {
            return Err(rejected);
        }
        Ok(window.wall_ms)
    }

    pub(super) fn persist_lease(&self, id: Uuid, lease: VmLease) -> Result<bool, VmmError> {
        let machine = match self.machine(id) {
            Ok(machine) => machine,
            Err(VmmError::NotFound(_)) => return self.acknowledge_expired_lease(id, lease),
            Err(error) => return Err(error),
        };
        loop {
            match machine.lifecycle.try_lock() {
                Ok(_lifecycle) => return self.persist_lease_locked(id, &machine, lease),
                Err(std::sync::TryLockError::Poisoned(error)) => return Err(lock_error(error)),
                Err(std::sync::TryLockError::WouldBlock) => {}
            }
            machine.signal_sleep_demand();
            {
                let _updates = machine.sleep_lease_updates.lock().map_err(lock_error)?;
                if machine.sleep_capture_cancelled() {
                    return self.persist_lease_locked(id, &machine, lease);
                }
                if machine.sleep_verifying()
                    || machine.sleep_capture_committed().map_err(driver_error)?
                {
                    return self.renew_sleeping_lease(&machine, lease);
                }
            }
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn persist_lease_locked(
        &self,
        id: Uuid,
        machine: &Machine,
        lease: VmLease,
    ) -> Result<bool, VmmError> {
        if machine.releases_compute() && !machine.removing.load(Ordering::Acquire) {
            return self.renew_sleeping_lease(machine, lease);
        }
        let Some((current, _)) = self.leases.current(id).map_err(driver_error)? else {
            return self.acknowledge_expired_lease(id, lease);
        };
        if current == lease {
            return Ok(machine.lease_expired.load(Ordering::Acquire)
                || (!machine.removing.load(Ordering::Acquire)
                    && machine.alive().map_err(driver_error)?));
        }
        if machine.removing.load(Ordering::Acquire)
            || !machine.alive().map_err(driver_error)?
            || current.revision >= lease.revision
        {
            return Ok(false);
        }
        let Some(expires_at_ms) = self
            .leases
            .proposed_deadline(id, lease)
            .map_err(driver_error)?
        else {
            return Ok(false);
        };
        let path = machine.directory.join(MARKER);
        let previous: RetainedDisk = read_json(&path).map_err(driver_error)?;
        let record = RetainedDisk {
            lease: Some(lease),
            boot_deadline: Some(BootDeadline {
                boot_id: self.boot_id,
                expires_at_ms,
            }),
            ..previous
        };
        // Keep enforcing the old cutoff during disk I/O. A competing expiry
        // wins unless the durable write completes and the VM is still live.
        let commit = write_json(&path, &record).and_then(|()| self.leases.update(id, lease));
        match commit {
            Ok(true) => Ok(true),
            Ok(false) => {
                write_json(&path, &previous).map_err(driver_error)?;
                Ok(false)
            }
            Err(error) => {
                self.leases
                    .stop_after_write_error(id)
                    .map_err(driver_error)?;
                Err(driver_error(error))
            }
        }
    }

    fn acknowledge_expired_lease(&self, id: Uuid, lease: VmLease) -> Result<bool, VmmError> {
        Ok(self
            .archived_disk(id)?
            .is_some_and(|record| record.expiry_observed && record.lease == Some(lease)))
    }

    pub(super) fn retained_status(&self, id: Uuid) -> Result<LeaseStatus, VmmError> {
        self.retained_status_with_untracked_jails(id, false)
    }

    pub(super) fn retained_status_with_untracked_jails(
        &self,
        id: Uuid,
        check_untracked: bool,
    ) -> Result<LeaseStatus, VmmError> {
        let _disks = self.retained.lock().map_err(lock_error)?;
        let tracked = {
            let machines = self.machines()?;
            // The exit reaper must finish disk and network retirement first.
            if machines.contains_key(&id) {
                return Ok(LeaseStatus::Live);
            }
            check_untracked.then(|| machines.values().map(|machine| machine.record.id).collect())
        };
        if let Some(record) = self.archived_disk_locked(id)? {
            return Ok(LeaseStatus::Retired {
                lease: record.lease,
                expired: record.expired,
            });
        }
        if let Some(lease) = held_recovery_lease(&self.instances(), id).map_err(driver_error)? {
            return Ok(LeaseStatus::Quarantined {
                expired: unix_millis()? >= lease.expires_at_ms,
            });
        }
        verify_disk_missing(id, &self.retained_dir, &self.instances(), tracked.as_ref())
            .map_err(driver_error)?;
        Ok(LeaseStatus::Missing)
    }

    pub(super) fn verify_no_placement_jail(&self, id: Uuid) -> Result<(), VmmError> {
        let _disks = self.retained.lock().map_err(lock_error)?;
        let tracked = {
            let machines = self.machines()?;
            if machines.contains_key(&id) {
                return Err(VmmError::InvalidState {
                    id,
                    operation: "verify placement retirement",
                });
            }
            machines.values().map(|machine| machine.record.id).collect()
        };
        let instances = self.instances();
        verify_quarantined_disk_missing(id, &instances, true).map_err(driver_error)?;
        verify_no_untracked_jail(id, &instances, &tracked).map_err(driver_error)
    }

    fn archived_disk(&self, id: Uuid) -> Result<Option<RetainedDisk>, VmmError> {
        let _disks = self.retained.lock().map_err(lock_error)?;
        self.archived_disk_locked(id)
    }

    fn archived_disk_locked(&self, id: Uuid) -> Result<Option<RetainedDisk>, VmmError> {
        let path = self.retained_dir.join(id.to_string()).join(MARKER);
        match read_json::<RetainedDisk>(&path) {
            Ok(record) if record.sandbox_id == id => Ok(Some(record)),
            Ok(_) => Err(VmmError::Driver("invalid retained sandbox ID".into())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(driver_error(error)),
        }
    }

    pub(super) fn retire_retained(&self, id: Uuid) -> Result<(), VmmError> {
        let machine = match self.machine(id) {
            Ok(machine) => machine,
            Err(VmmError::NotFound(_)) => return Ok(()),
            Err(error) => return Err(error),
        };
        machine.signal_sleep_demand();
        let _lifecycle = machine.lifecycle.lock().map_err(lock_error)?;
        self.retire_locked(id, &machine)
    }

    pub(super) fn retire_locked(&self, id: Uuid, machine: &Arc<Machine>) -> Result<(), VmmError> {
        if machine.sleep_state().is_some() && crate::retained_cutover_held() {
            return Err(VmmError::SleepBusy);
        }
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
        let mut record =
            marker(&machine.directory, &self.retained_dir, id).map_err(driver_error)?;
        if let Some((lease, expires_at_ms)) = self.leases.current(id).map_err(driver_error)?
            && machine.directory.exists()
        {
            record.lease = Some(lease);
            record.boot_deadline = Some(BootDeadline {
                boot_id: self.boot_id,
                expires_at_ms,
            });
            record.expiry_observed = machine.lease_expired.load(Ordering::Acquire);
            record.expired = record.expiry_observed;
            write_json(&machine.directory.join(MARKER), &record).map_err(driver_error)?;
        }
        if super::sleep::away::disk_removed(&machine.directory) {
            record.disk_mib = 0;
            write_json(&machine.directory.join(MARKER), &record).map_err(driver_error)?;
        }
        if machine.network_started.load(Ordering::Relaxed) {
            machine
                .record
                .network
                .remove(&self.host_network)
                .map_err(driver_error)?;
        }
        // A download that is still open could not find them any more.
        super::sleep::away::remove_arriving(&machine.directory).map_err(driver_error)?;
        archive(&machine.directory, &self.retained_dir, &record).map_err(driver_error)?;
        let mut machines = self.machines()?;
        self.retained_disk_mib
            .fetch_add(record.disk_mib, Ordering::AcqRel);
        machines.remove(&id);
        self.network_pool.release(machine.record.slot);
        drop(machines);
        drop(_disks);
        self.leases.remove(id);
        Ok(())
    }

    pub(super) fn release_retained_hosted_disk(&self, id: Uuid) -> Result<bool, VmmError> {
        if crate::retained_cutover_held()
            || held_recovery_lease(&self.instances(), id)
                .map_err(driver_error)?
                .is_some()
        {
            return Ok(false);
        }
        let _disks = self.retained.lock().map_err(lock_error)?;
        if self.machines()?.contains_key(&id) {
            return Ok(false);
        }
        let dir = self.retained_dir.join(id.to_string());
        if dir.try_exists().map_err(driver_error)?
            && self
                .archived_disk_locked(id)?
                .is_none_or(|record| record.lease.is_none())
        {
            return Ok(false);
        }
        self.delete_retained_locked(id)?;
        Ok(true)
    }

    pub(super) fn check_retained_delete_during_cutover(
        &self,
        id: Uuid,
        jail: &Path,
    ) -> Result<(), VmmError> {
        let _disks = self.retained.lock().map_err(lock_error)?;
        let parent = fs::symlink_metadata(&self.retained_dir).map_err(driver_error)?;
        if !parent.is_dir() {
            return Err(VmmError::Driver("invalid retained disk directory".into()));
        }
        let dir = self.retained_dir.join(id.to_string());
        for path in [
            &dir,
            &dir.with_extension("deleting"),
            &dir.with_extension("delete.json"),
            &jail.join(MARKER),
        ] {
            match fs::symlink_metadata(path) {
                Ok(_) => {
                    return Err(VmmError::Driver(
                        "retained disk cutover hold is active".into(),
                    ));
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(driver_error(error)),
            }
        }
        Ok(())
    }

    pub(super) fn delete_retained(&self, id: Uuid) -> Result<(), VmmError> {
        let _disks = self.retained.lock().map_err(lock_error)?;
        self.delete_retained_locked(id)
    }

    fn delete_retained_locked(&self, id: Uuid) -> Result<(), VmmError> {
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
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    // Retry the final barrier without charging the same deletion again.
                    return File::open(&self.retained_dir)
                        .and_then(|dir| dir.sync_all())
                        .map_err(driver_error);
                }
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
        finish_delete(
            &tombstone,
            &receipt,
            &self.retained_dir,
            || {
                self.retained_disk_mib
                    .fetch_sub(record.disk_mib, Ordering::AcqRel);
            },
            || File::open(&self.retained_dir)?.sync_all(),
        )
        .map_err(driver_error)
    }
}

fn verify_disk_missing(
    id: Uuid,
    retained: &Path,
    instances: &Path,
    tracked: Option<&HashSet<Uuid>>,
) -> io::Result<()> {
    if held_recovery_lease(instances, id)?.is_some() {
        return Err(io::Error::other(
            "quarantined sleeper needs operator recovery",
        ));
    }
    let name = id.to_string();
    let dir = retained.join(&name);
    for path in [
        &dir,
        &dir.with_extension("deleting"),
        &dir.with_extension("delete.json"),
        &dir.with_extension("placement-source"),
        &instances.join(name),
    ] {
        match fs::symlink_metadata(path) {
            Ok(_) => return Err(io::Error::other("retained hosted disk needs recovery")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    verify_quarantined_disk_missing(id, instances, tracked.is_some())?;
    let Some(tracked) = tracked else {
        return Ok(());
    };
    verify_no_untracked_jail(id, instances, tracked)
}

fn verify_no_untracked_jail(id: Uuid, instances: &Path, tracked: &HashSet<Uuid>) -> io::Result<()> {
    // A recovered jail can have a different physical UUID from the sandbox.
    // An untracked jail with a missing owner cannot establish absent storage.
    for (physical, jail) in vm_entries(instances)? {
        if tracked.contains(&physical) {
            continue;
        }
        let owner = match hosted_lease_sandbox(&jail) {
            Ok(Some(sandbox)) => Some(sandbox),
            // One damaged lease record must not stop restores of other sandboxes.
            _ => record_recovery::owner(&jail, physical),
        };
        if physical == id || owner.is_none_or(|sandbox| sandbox == id) {
            return Err(io::Error::other(format!(
                "untracked jail may contain hosted disk: {}",
                jail.display()
            )));
        }
    }
    Ok(())
}

// A quarantine is deliberately outside the live VM inventory. Absence from
// that inventory is not proof that a hosted disk has been removed. The strict
// check also refuses a set-aside disk whose sandbox cannot be identified.
fn verify_quarantined_disk_missing(id: Uuid, instances: &Path, strict: bool) -> io::Result<()> {
    for entry in fs::read_dir(instances)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some((physical, suffix)) = name
            .to_str()
            .and_then(|name| name.split_once(".quarantined-"))
        else {
            continue;
        };
        let Ok(physical) = Uuid::parse_str(physical) else {
            continue;
        };
        if Uuid::parse_str(suffix).is_err() || !entry.file_type()?.is_dir() {
            continue;
        }
        let path = entry.path();
        let marker = hosted_lease_sandbox(&path);
        let owner = read_json::<MachineRecord>(&path.join("vm.json"));
        let logical = match (marker, owner) {
            (Ok(Some(sandbox)), _) => Some(sandbox),
            (_, Ok(record)) if record.id == physical => match record.owner {
                Some(MachineOwner::Internal) => continue,
                Some(MachineOwner::Sandbox(sandbox)) => Some(sandbox),
                None => super::sleep::journal_sandbox(&path),
            },
            _ => super::sleep::journal_sandbox(&path),
        };
        if logical == Some(id) || logical.is_none() && (strict || physical == id) {
            let root = path.join("root");
            if root.join(rootfs::UPPER).try_exists()?
                || root.join(rootfs::LEGACY_ROOT).try_exists()?
            {
                return Err(io::Error::other(format!(
                    "quarantined sandbox disk needs recovery: {}",
                    path.display()
                )));
            }
        }
    }
    Ok(())
}

pub(super) fn recover_retained(
    instances: &Path,
    retained: &Path,
    boot_id: Uuid,
    departed: &[Uuid],
    issues: &mut Vec<pp_api::SandboxRecordIssue>,
) -> io::Result<u64> {
    let now = unix_millis().map_err(io::Error::other)?;
    let boot_ms = leases::boot_millis()?;
    for id in departed {
        let path = instances.join(id.to_string());
        match read_json::<RetainedDisk>(&path.join(MARKER)) {
            Ok(mut record) => {
                if !record.expired
                    && (record.lease.is_some_and(|lease| lease.expires_at_ms <= now)
                        || record.boot_deadline.is_some_and(|deadline| {
                            deadline.boot_id == boot_id && deadline.expires_at_ms <= boot_ms
                        }))
                {
                    record.expired = true;
                    write_json(&path.join(MARKER), &record)?;
                }
                archive(&path, retained, &record)?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    if crate::retained_cutover_held() {
        tracing::warn!("retained disk cutover hold is active; skipping deletion receipt replay");
        return disk_usage(retained, issues);
    }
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
            finish_delete(
                &dir.with_extension("deleting"),
                &path,
                retained,
                || {},
                || File::open(retained)?.sync_all(),
            )?;
        }
    }
    super::placement::recover_sources(retained)?;
    disk_usage(retained, issues)
}

fn disk_usage(retained: &Path, issues: &mut Vec<pp_api::SandboxRecordIssue>) -> io::Result<u64> {
    let mut total = 0_u64;
    for (id, path) in vm_entries(retained)? {
        let record =
            record_recovery::read_record::<RetainedDisk>(&path.join(MARKER)).and_then(|record| {
                if record.sandbox_id != id {
                    return Err(io::Error::other(
                        "retained disk record identifies another sandbox",
                    ));
                }
                Ok(record)
            });
        match record {
            Ok(record) => total = total.saturating_add(record.disk_mib),
            Err(error) => issues.push(record_recovery::report(
                id,
                None,
                record_recovery::disk_charge(&path),
                &error,
            )),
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
    // The caller removes what is left of the source, so an unknown answer must
    // not count as an archived disk.
    if source.try_exists()? {
        fs::rename(source, destination)?;
    }
    File::open(retained)?.sync_all()?;
    File::open(source.parent().expect("jail has a parent"))?.sync_all()
}

fn finish_delete(
    tombstone: &Path,
    receipt: &Path,
    retained: &Path,
    unlinked: impl FnOnce(),
    sync_receipt_removal: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    match fs::remove_dir_all(tombstone) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    File::open(retained)?.sync_all()?;
    unlink(receipt)?;
    unlinked();
    sync_receipt_removal()
}

#[cfg(test)]
pub(in crate::firecracker) mod hold_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_disk_that_cannot_be_checked_does_not_count_as_archived() {
        let dir = tempfile::tempdir().unwrap();
        let retained = dir.path().join("retained");
        fs::create_dir(&retained).unwrap();
        let source = dir.path().join("jail");
        std::os::unix::fs::symlink("jail", &source).unwrap();
        let record = RetainedDisk {
            sandbox_id: Uuid::new_v4(),
            disk_mib: 1,
            lease: None,
            expired: false,
            expiry_observed: false,
            boot_deadline: None,
        };
        assert!(archive(&source, &retained, &record).is_err());
    }

    #[test]
    fn an_unrelated_jail_only_prevents_strict_missing_status() {
        let dir = tempfile::tempdir().unwrap();
        let retained = dir.path().join("retained");
        let instances = dir.path().join("instances");
        fs::create_dir(&retained).unwrap();
        fs::create_dir(&instances).unwrap();
        let id = Uuid::new_v4();
        let tracked = HashSet::new();
        assert!(verify_disk_missing(id, &retained, &instances, Some(&tracked)).is_ok());
        let jail = instances.join(Uuid::new_v4().to_string());
        fs::create_dir(&jail).unwrap();
        assert!(verify_disk_missing(id, &retained, &instances, None).is_ok());
        assert!(verify_disk_missing(id, &retained, &instances, Some(&tracked)).is_err());
        fs::remove_dir(jail).unwrap();
        let archive = retained.join(id.to_string());
        for path in [
            &archive,
            &archive.with_extension("deleting"),
            &instances.join(id.to_string()),
        ] {
            fs::create_dir(path).unwrap();
            assert!(verify_disk_missing(id, &retained, &instances, None).is_err());
            assert!(verify_disk_missing(id, &retained, &instances, Some(&tracked)).is_err());
            fs::remove_dir(path).unwrap();
        }
        let receipt = archive.with_extension("delete.json");
        fs::write(&receipt, b"receipt").unwrap();
        assert!(verify_disk_missing(id, &retained, &instances, None).is_err());
        fs::remove_file(receipt).unwrap();
        assert!(verify_disk_missing(id, &retained, &instances, Some(&tracked)).is_ok());
    }

    #[test]
    fn quarantined_disk_cannot_be_confirmed_missing() {
        let dir = tempfile::tempdir().unwrap();
        let retained = dir.path().join("retained");
        let instances = dir.path().join("instances");
        fs::create_dir(&retained).unwrap();
        fs::create_dir(&instances).unwrap();
        let id = Uuid::new_v4();
        let other = Uuid::new_v4();
        let tracked = HashSet::new();
        let quarantine = instances.join(format!("{id}.quarantined-{}", Uuid::new_v4()));
        let root = quarantine.join("root");
        fs::create_dir_all(&root).unwrap();
        let disk = root.join(rootfs::UPPER);
        fs::write(&disk, b"retained disk").unwrap();
        assert!(verify_disk_missing(id, &retained, &instances, None).is_err());
        assert!(verify_disk_missing(other, &retained, &instances, None).is_ok());
        // With no owner recorded, the disk could belong to any sandbox.
        assert!(verify_disk_missing(other, &retained, &instances, Some(&tracked)).is_err());
        let profile = pp_profile::built_in_profiles().unwrap().remove(0);
        let record = MachineRecord {
            swap_mib: 0,
            numa_node: None,
            id,
            slot: 0,
            uid: UID_BASE,
            root: root.clone(),
            network: Network::new(id, 0),
            config: MachineConfig {
                placement: None,
                image: crate::FakeVmm::default()
                    .prepare_image(&profile.guest)
                    .unwrap(),
                resources: profile.resources.clone(),
                max_per_node: None,
                egress: profile.egress.clone(),
                readiness: profile.readiness.clone(),
            },
            disk_rate_limit: None,
            reserved_disk_mib: 0,
            owner: Some(MachineOwner::Sandbox(id)),
            clone_initialized: None,
            warm_profile: None,
        };
        write_json(&quarantine.join("vm.json"), &record).unwrap();
        assert!(verify_disk_missing(other, &retained, &instances, Some(&tracked)).is_ok());
        assert!(verify_disk_missing(id, &retained, &instances, Some(&tracked)).is_err());
        fs::remove_file(disk).unwrap();
        assert!(verify_disk_missing(id, &retained, &instances, Some(&tracked)).is_ok());
    }

    #[test]
    fn failed_final_sync_keeps_already_removed_disk_unaccounted() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let tombstone = root.join("disk.deleting");
        let receipt = root.join("disk.delete.json");
        fs::create_dir(&tombstone).unwrap();
        fs::write(&receipt, b"receipt").unwrap();
        let charge = AtomicU64::new(4100);
        let error = finish_delete(
            &tombstone,
            &receipt,
            root,
            || {
                charge.fetch_sub(4100, Ordering::AcqRel);
            },
            || Err(io::Error::other("failed final fsync")),
        );
        assert!(error.is_err());
        assert_eq!(charge.load(Ordering::Acquire), 0);
        assert!(!receipt.exists());
        File::open(root).unwrap().sync_all().unwrap();
        assert_eq!(charge.load(Ordering::Acquire), 0);
    }

    #[test]
    fn node_restart_leaves_delete_receipts_untouched_while_cutover_is_held() {
        let hold = "PP_ADDITIONAL_RETAINED_CUTOVER_HOLD";
        let root = tempfile::tempdir().unwrap();
        if std::env::var_os(hold).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "firecracker::retained::tests::node_restart_leaves_delete_receipts_untouched_while_cutover_is_held"])
                .env(hold, root.path().join("cutover"))
                .status().unwrap();
            assert!(status.success());
            return;
        }
        let marker = PathBuf::from(std::env::var_os(hold).unwrap());
        fs::write(&marker, b"operation").unwrap();
        let retained = root.path().join("retained");
        fs::create_dir(&retained).unwrap();
        let id = Uuid::new_v4();
        let archive = retained.join(id.to_string());
        let receipt = archive.with_extension("delete.json");
        fs::create_dir(&archive).unwrap();
        let record = RetainedDisk {
            sandbox_id: id,
            disk_mib: 32,
            lease: None,
            expired: true,
            expiry_observed: true,
            boot_deadline: None,
        };
        write_json(&archive.join(MARKER), &record).unwrap();
        write_json(&receipt, &record).unwrap();
        fs::write(archive.join("disk"), b"retained customer data").unwrap();
        for _ in 0..2 {
            assert_eq!(
                recover_retained(root.path(), &retained, Uuid::nil(), &[], &mut Vec::new())
                    .unwrap(),
                32
            );
            assert!(receipt.exists());
            assert_eq!(
                fs::read(archive.join("disk")).unwrap(),
                b"retained customer data"
            );
        }
        fs::remove_file(marker).unwrap();
        assert_eq!(
            recover_retained(root.path(), &retained, Uuid::nil(), &[], &mut Vec::new()).unwrap(),
            0
        );
        assert!(!receipt.exists());
        assert!(!archive.exists());
    }

    #[test]
    fn node_restart_preserves_marked_disks_and_completes_recorded_deletes() {
        let root = tempfile::tempdir().unwrap();
        let instances = root.path().join("instances");
        let retained = root.path().join("retained");
        fs::create_dir(&instances).unwrap();
        fs::create_dir(&retained).unwrap();
        let physical_id = Uuid::new_v4();
        let physical = instances.join(physical_id.to_string());
        fs::create_dir(&physical).unwrap();
        fs::write(physical.join("disk"), b"customer data").unwrap();
        let sandbox_id = Uuid::new_v4();
        let record = RetainedDisk {
            sandbox_id,
            disk_mib: 32,
            lease: Some(VmLease {
                revision: 2,
                expires_at_ms: u64::MAX,
            }),
            expired: false,
            expiry_observed: false,
            boot_deadline: Some(BootDeadline {
                boot_id: Uuid::nil(),
                expires_at_ms: 0,
            }),
        };
        write_json(&physical.join(MARKER), &record).unwrap();
        assert_eq!(
            recover_retained(
                &instances,
                &retained,
                Uuid::nil(),
                &[physical_id],
                &mut Vec::new()
            )
            .unwrap(),
            32
        );
        let destination = retained.join(sandbox_id.to_string());
        assert_eq!(
            fs::read(destination.join("disk")).unwrap(),
            b"customer data"
        );
        assert_eq!(
            recover_retained(
                &instances,
                &retained,
                Uuid::nil(),
                &[physical_id],
                &mut Vec::new()
            )
            .unwrap(),
            32
        );
        let archived: RetainedDisk = read_json(&destination.join(MARKER)).unwrap();
        assert!(archived.expired);
        assert!(!archived.expiry_observed);
        assert_eq!(archived.lease, record.lease);
        write_json(&destination.with_extension("delete.json"), &record).unwrap();
        assert_eq!(
            recover_retained(
                &instances,
                &retained,
                Uuid::nil(),
                &[physical_id],
                &mut Vec::new()
            )
            .unwrap(),
            0
        );
        assert_eq!(fs::read_dir(&retained).unwrap().count(), 0);
    }
}
