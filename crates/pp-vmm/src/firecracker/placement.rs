use super::*;
use crate::{GivenUp, PlacementFailure, PlacementLease, PlacementPreparation, Release};

const SOURCE_SUFFIX: &str = "placement-source";

#[derive(Deserialize, Serialize)]
struct Launch {
    generation: u64,
    boot_id: Uuid,
    ready_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    failure: Option<PlacementFailure>,
    #[serde(default)]
    fenced: bool,
    #[serde(default)]
    retryable: bool,
    #[serde(default)]
    delete_after_us: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    released: Option<Release>,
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

impl Machine {
    /// Awake, waking up or falling asleep. Its memory or its next write would be lost.
    fn in_use(&self) -> Result<bool, VmmError> {
        use pp_api::power::SleepState::{Sleeping, Waking};
        Ok(matches!(self.sleep_state(), Some(Sleeping | Waking))
            || self.alive().map_err(driver_error)?)
    }
}

impl Firecracker {
    pub(super) fn placement_path(&self, id: Uuid) -> PathBuf {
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

    /// The owner confirmed that a sleeper from an earlier boot still belongs here.
    pub(super) fn move_placement_to_this_boot(
        &self,
        id: Uuid,
        generation: u64,
    ) -> Result<(), VmmError> {
        let path = self.placement_path(id);
        match read_json::<Launch>(&path) {
            Ok(saved) if saved.boot_id == self.boot_id => Ok(()),
            Ok(mut saved)
                if !saved.fenced
                    && saved.generation == generation
                    && saved.ready_at_ms.is_some() =>
            {
                saved.boot_id = self.boot_id;
                write_json(&path, &saved).map_err(driver_error)
            }
            Ok(_) => Err(VmmError::NotFound(id)),
            Err(error) if error.kind() == io::ErrorKind::NotFound && generation == 1 => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Err(VmmError::NotFound(id)),
            Err(error) => Err(driver_error(error)),
        }
    }

    /// The first `release` is kept. Only a repeat may name the same server again, and
    /// nothing else takes it back.
    pub(super) fn fence_placement_launch(
        &self,
        id: Uuid,
        generation: u64,
        release: Option<&Release>,
    ) -> Result<(), VmmError> {
        if crate::retained_cutover_held() {
            return Err(VmmError::SleepBusy);
        }
        let machine = self.machines()?.get(&id).cloned();
        if let Some(machine) = machine
            && self.leases.current(id).map_err(driver_error)?.is_none()
            && retained::hosted_lease_sandbox(&machine.directory).map_err(driver_error)? != Some(id)
        {
            return Err(VmmError::InvalidState {
                id,
                operation: "fence a VM without a hosted lease",
            });
        }
        let path = self.placement_path(id);
        let released = match read_json::<Launch>(&path) {
            Ok(saved) if saved.generation > generation => return Err(VmmError::NotFound(id)),
            Ok(saved) if saved.generation == generation => saved.released,
            Ok(_) => None,
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(driver_error(error)),
        };
        if let (Some(saved), Some(release)) = (&released, release)
            && saved.host_id != release.host_id
        {
            return Err(VmmError::InvalidState {
                id,
                operation: "release a placement to another server",
            });
        }
        write_json(
            &path,
            &Launch {
                generation,
                boot_id: self.boot_id,
                ready_at_ms: None,
                failure: None,
                fenced: true,
                retryable: false,
                delete_after_us: None,
                released: released.or(release.cloned()),
            },
        )
        .map_err(driver_error)
    }

    pub(super) fn check_placement_capture_source(
        &self,
        id: Uuid,
        generation: u64,
    ) -> Result<(), VmmError> {
        match read_json::<Launch>(&self.placement_path(id)) {
            // A fence without a release only stopped the copy, and its disk may hold changes
            // that no backup has. An older generation here means that the start of this one
            // never came, so the disk is still the last one.
            Ok(saved)
                if saved.generation > generation
                    || saved.generation == generation && saved.released.is_some() =>
            {
                Err(VmmError::NotFound(id))
            }
            Ok(_) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(driver_error(error)),
        }
    }

    pub(super) fn retire_placement_at_or_below(
        &self,
        id: Uuid,
        generation: u64,
        release: Option<&Release>,
    ) -> Result<bool, VmmError> {
        let fenced = match read_json::<Launch>(&self.placement_path(id)) {
            Ok(saved) if saved.generation > generation => {
                // Never overwrite a later intent or stop its VM. With no
                // local compute or ambiguous jail, the lower copy is stopped.
                self.verify_no_placement_jail(id)?;
                return Ok(false);
            }
            Ok(saved) => saved.fenced,
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => return Err(driver_error(error)),
        };
        match self.machine(id) {
            // Nobody can use a fenced copy. An interrupted retirement goes on.
            Ok(machine) if !fenced => {
                // Without the lock, so that a refusal never waits for a wake or a sleep.
                if machine.in_use()? {
                    return Err(VmmError::PlacementAwake);
                }
                machine.signal_sleep_demand();
                // Every wake holds this lock. One that comes first is seen here, and one
                // that comes later finds the fence and no machine.
                let _lifecycle = machine.lifecycle.lock().map_err(lock_error)?;
                if machine.in_use()? {
                    return Err(VmmError::PlacementAwake);
                }
                // It may have run since the server looked at its backups. One that
                // crashed just now has no sleep either, and is looked at again.
                if let Some(release) = release {
                    let parked = self.power(id)?.parked_at_ms;
                    if parked.is_none() || parked != release.parked_at_ms {
                        return Err(VmmError::SleepBusy);
                    }
                }
                self.fence_placement_launch(id, generation, release)?;
                #[cfg(test)]
                pause_placement_test(id, "release_fenced");
                self.retire_locked(id, &machine)?;
            }
            result if release.is_some_and(|release| release.running) => {
                match result {
                    Ok(_) | Err(VmmError::NotFound(_)) => {}
                    Err(error) => return Err(error),
                }
                // It stopped since the server looked. Nobody checked its disk.
                if fenced {
                    self.supersede_placement(id)?;
                }
                return Err(VmmError::SleepBusy);
            }
            Ok(_) => self.fence_placement_launch(id, generation, release)?,
            Err(VmmError::NotFound(_)) => {
                if !fenced && release.is_some_and(|release| release.parked_at_ms.is_some()) {
                    return Err(VmmError::SleepBusy);
                }
                // A disk that was set aside may hold the newest data. Without proof
                // that nothing is left here, nothing is given up.
                if !fenced {
                    self.confirm_placement_retired(id)?;
                }
                self.fence_placement_launch(id, generation, release)?;
            }
            Err(error) => return Err(error),
        }
        self.supersede_placement(id)?;
        Ok(true)
    }

    pub(super) fn placement_fenced_at(
        &self,
        id: Uuid,
        generation: u64,
    ) -> Result<Option<GivenUp>, VmmError> {
        match read_json::<Launch>(&self.placement_path(id)) {
            Ok(saved) if saved.generation > generation => Ok(Some(GivenUp::default())),
            Ok(saved) if saved.generation == generation && saved.fenced => Ok(Some(GivenUp {
                released: saved.released,
            })),
            Ok(_) => Ok(None),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(driver_error(error)),
        }
    }

    /// No VM of this sandbox is left here, and its disk is archived or was never here.
    pub(super) fn confirm_placement_retired(&self, id: Uuid) -> Result<(), VmmError> {
        self.verify_no_placement_jail(id)?;
        match self.retained_status_with_untracked_jails(id, true)? {
            LeaseStatus::Retired { .. } | LeaseStatus::Missing => Ok(()),
            _ => Err(VmmError::InvalidState {
                id,
                operation: "verify placement retirement",
            }),
        }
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
            Ok(saved) if saved.generation == order.generation && saved.fenced => {
                return Err(VmmError::NotFound(id));
            }
            Ok(saved) if saved.generation == order.generation && !saved.retryable => {
                if let Some(ready) = self.placement_running(id, &saved)? {
                    return Ok(PlacementPreparation::Ready(ready));
                }
                // An interrupted launch never starts twice. Fence any remaining
                // compute and keep a recoverable disk before returning the result.
                self.complete_placement(id, false)?;
                return Ok(saved
                    .failure
                    .map_or(PlacementPreparation::Stopped, PlacementPreparation::Failed));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(driver_error(error)),
        }
        // A fresh or retryable order that already expired has no launch to
        // recover. Earlier branches preserve fences and settle spent launches.
        if crate::unix_millis()? >= order.lease.expires_at_ms {
            return Ok(PlacementPreparation::Stopped);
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
        // An expired order cannot begin a launch. A durable intent would
        // make another request look like an interrupted launch.
        if crate::unix_millis()? >= order.lease.expires_at_ms {
            return Ok(PlacementPreparation::Stopped);
        }
        write_json(
            &path,
            &Launch {
                generation: order.generation,
                boot_id: order.boot_id,
                ready_at_ms: None,
                failure: None,
                fenced: false,
                retryable: false,
                delete_after_us: None,
                released: None,
            },
        )
        .map_err(driver_error)?;
        #[cfg(test)]
        pause_placement_test(id, "intent");
        Ok(PlacementPreparation::New)
    }

    pub(super) fn record_placement_failure(
        &self,
        id: Uuid,
        generation: u64,
        failure: PlacementFailure,
    ) -> Result<(), VmmError> {
        let path = self.placement_path(id);
        let mut launch: Launch = read_json(&path).map_err(driver_error)?;
        if launch.generation != generation
            || launch.fenced
            || launch.retryable
            || launch.ready_at_ms.is_some()
            || launch.failure.is_some()
        {
            return Err(VmmError::InvalidState {
                id,
                operation: "record a placement failure",
            });
        }
        // A retry must know the outcome even if the reply or disk settlement
        // is interrupted. Replay still has to finish settlement before replying.
        launch.failure = Some(failure);
        write_json(&path, &launch).map_err(driver_error)
    }

    /// The node calls this while it holds the locks of the sandbox, so no start runs.
    pub(super) fn settle_launch(
        &self,
        id: Uuid,
        generation: u64,
    ) -> Result<PlacementPreparation, VmmError> {
        if crate::retained_cutover_held() {
            return Err(VmmError::SleepBusy);
        }
        let path = self.placement_path(id);
        let spent = match read_json::<Launch>(&path) {
            Ok(saved)
                if saved.generation > generation
                    || saved.generation == generation && saved.fenced =>
            {
                return Err(VmmError::InvalidState {
                    id,
                    operation: "settle a placement that another one follows",
                });
            }
            Ok(saved) if saved.generation == generation && !saved.retryable => Some(saved),
            Ok(_) => None,
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(driver_error(error)),
        };
        // Only its answer got lost.
        if let Some(saved) = &spent
            && let Some(ready) = self.placement_running(id, saved)?
        {
            return Ok(PlacementPreparation::Ready(ready));
        }
        let failure = spent.as_ref().and_then(|saved| saved.failure);
        if spent.is_none() {
            // An order that is still on its way must not start it.
            write_json(
                &path,
                &Launch {
                    generation,
                    boot_id: self.boot_id,
                    ready_at_ms: None,
                    failure: None,
                    fenced: false,
                    retryable: false,
                    delete_after_us: None,
                    released: None,
                },
            )
            .map_err(driver_error)?;
        }
        self.complete_placement(id, false)?;
        Ok(failure.map_or(PlacementPreparation::Stopped, PlacementPreparation::Failed))
    }

    /// When the launch became ready, if its sandbox still runs.
    fn placement_running(&self, id: Uuid, saved: &Launch) -> Result<Option<u64>, VmmError> {
        let Some(ready) = saved.ready_at_ms.filter(|_| saved.boot_id == self.boot_id) else {
            return Ok(None);
        };
        let Ok(machine) = self.machine(id) else {
            return Ok(None);
        };
        if !machine.alive().map_err(driver_error)?
            || self.leases.current(id).map_err(driver_error)?.is_none()
        {
            return Ok(None);
        }
        let _disks = self.retained.lock().map_err(lock_error)?;
        self.reconcile_placement_source(id, true)?;
        Ok(Some(ready))
    }

    // The node uses this only for an explicit pre-launch refusal while its
    // create claim is still held. An interrupted or unknown launch stays spent.
    pub(super) fn mark_placement_retryable(
        &self,
        id: Uuid,
        generation: u64,
    ) -> Result<(), VmmError> {
        let path = self.placement_path(id);
        let mut saved: Launch = read_json(&path).map_err(driver_error)?;
        if saved.generation != generation
            || saved.fenced
            || saved.ready_at_ms.is_some()
            || saved.failure.is_some()
            || self.machines()?.contains_key(&id)
        {
            return Err(VmmError::InvalidState {
                id,
                operation: "retry placement already dispatched",
            });
        }
        self.complete_placement(id, false)?;
        saved.retryable = true;
        write_json(&path, &saved).map_err(driver_error)
    }

    pub(super) fn schedule_placement_cleanup(
        &self,
        id: Uuid,
        generation: Option<u64>,
        after_us: u64,
    ) -> Result<bool, VmmError> {
        let path = self.placement_path(id);
        let mut saved: Launch = match read_json(&path) {
            Ok(saved) => saved,
            Err(error) if error.kind() == io::ErrorKind::NotFound && generation.is_none() => {
                return Ok(false);
            }
            Err(error) => return Err(driver_error(error)),
        };
        if generation.is_some_and(|generation| saved.generation != generation || !saved.fenced) {
            return Err(VmmError::InvalidState {
                id,
                operation: "forget a live placement",
            });
        }
        saved.boot_id = self.boot_id;
        saved.fenced = true;
        saved.retryable = false;
        saved.delete_after_us = Some(after_us);
        write_json(&path, &saved).map_err(driver_error)?;
        Ok(true)
    }

    pub(super) fn retained_placement_credit(&self, id: Uuid) -> Result<u64, VmmError> {
        let _disks = self.retained.lock().map_err(lock_error)?;
        let path = self
            .retained_dir
            .join(id.to_string())
            .with_extension(SOURCE_SUFFIX);
        retained::placement_source_charge(&path, id).map_err(driver_error)
    }

    pub(super) fn stage_placement_source(
        &self,
        id: Uuid,
    ) -> Result<(BackupDisk, DiskLayout), VmmError> {
        let (disk, layout, _) = self.capture_archived_disk(id, false)?;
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
        if launch.fenced || launch.failure.is_some() {
            return Err(VmmError::InvalidState {
                id,
                operation: "publish placement readiness",
            });
        }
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

fn placement_journals(
    state: &Path,
) -> io::Result<impl Iterator<Item = io::Result<(Uuid, PathBuf)>>> {
    Ok(fs::read_dir(state)?.filter_map(|entry| {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => return Some(Err(error)),
        };
        let name = entry.file_name();
        let id = name
            .to_str()?
            .strip_prefix("placement-")?
            .strip_suffix(".json")?
            .parse::<Uuid>()
            .ok()?;
        (name == format!("placement-{id}.json").as_str()).then(|| Ok((id, entry.path())))
    }))
}

/// Whether the last launch of this sandbox finished and still counts. A sandbox
/// that was never placed by an order has no journal.
pub(super) fn launch_stands(state: &Path, id: Uuid) -> io::Result<bool> {
    match read_json::<Launch>(&state.join(format!("placement-{id}.json"))) {
        Ok(saved) => Ok(!saved.fenced && saved.ready_at_ms.is_some()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error),
    }
}

pub(super) fn prune_deleted_journals(state: &Path, boot: Uuid) -> io::Result<()> {
    for entry in placement_journals(state)? {
        let (id, path) = entry?;
        if let Err(error) = prune_deleted_journal(&path, boot) {
            tracing::warn!(sandbox=%id, %error, "could not prune placement journal");
        }
    }
    Ok(())
}

pub(super) fn pending_prunes(state: &Path) -> io::Result<Vec<(Uuid, u64)>> {
    let mut pending = Vec::new();
    for entry in placement_journals(state)? {
        let (id, path) = entry?;
        match read_json::<Launch>(&path) {
            Ok(saved) if saved.fenced => {
                pending.extend(saved.delete_after_us.map(|after| (id, after)));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => tracing::warn!(sandbox=%id, %error, "could not read placement journal"),
        }
    }
    Ok(pending)
}

pub(super) fn prune_deleted_journal(path: &Path, boot: Uuid) -> io::Result<()> {
    let saved: Launch = match read_json(path) {
        Ok(saved) => saved,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if saved.fenced
        && saved
            .delete_after_us
            .is_some_and(|after| saved.boot_id != boot || crate::create_clock_us() >= after)
    {
        fs::remove_file(path)?;
        File::open(path.parent().expect("placement state directory"))?.sync_all()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use pp_api::placement::{DiskGap, LastDisk};

    #[test]
    fn a_fenced_placement_is_settled_when_its_failure_cannot_be_recorded() {
        let directory = tempfile::tempdir().unwrap();
        let node = retained::hold_tests::fixture_driver(directory.path());
        let id = Uuid::new_v4();
        let generation = 2;
        let archive = node.retained_dir.join(id.to_string());
        let staged = archive.with_extension(SOURCE_SUFFIX);
        retained::hold_tests::seed_archive(&staged, id);
        node.fence_placement(id, generation).unwrap();

        node.fail_placement(id, generation, PlacementFailure::DeadlineExceeded)
            .unwrap();

        assert!(!staged.exists());
        assert!(matches!(
            node.retained_status(id).unwrap(),
            crate::LeaseStatus::Retired { .. }
        ));
    }

    fn to(host: &str, disk: LastDisk) -> Release {
        Release {
            host_id: host.into(),
            disk,
            parked_at_ms: None,
            running: false,
        }
    }

    #[test]
    fn a_release_without_proof_of_the_disk_writes_no_fence() {
        let directory = tempfile::tempdir().unwrap();
        let node = retained::hold_tests::fixture_driver(directory.path());
        fs::create_dir_all(node.instances()).unwrap();
        fs::create_dir_all(&node.retained_dir).unwrap();
        let id = Uuid::new_v4();
        // Startup set this sleeper aside, because its records could not be read.
        let quarantine = node
            .instances()
            .join(format!("{id}.quarantined-{}", Uuid::new_v4()));
        fs::create_dir_all(quarantine.join("root")).unwrap();
        let disk = quarantine.join("root").join(rootfs::UPPER);
        fs::write(&disk, b"newest data").unwrap();
        let other = to("other", LastDisk::Saved(None));
        for _ in 0..2 {
            assert!(node.retire_placement_through(id, 1, Some(&other)).is_err());
            assert!(node.placement_given_up(id, 1).unwrap().is_none());
        }
        assert_eq!(fs::read(&disk).unwrap(), b"newest data");
        // Once the disk was recovered elsewhere, the same release goes through.
        fs::remove_dir_all(&quarantine).unwrap();
        // But not if the server still thinks that it sleeps.
        let asleep = Release {
            parked_at_ms: Some(1),
            ..other.clone()
        };
        assert!(matches!(
            node.retire_placement_through(id, 1, Some(&asleep)),
            Err(VmmError::SleepBusy)
        ));
        assert!(node.placement_given_up(id, 1).unwrap().is_none());
        // And not if the server saw it running, because then nobody checked the disk.
        let running = Release {
            running: true,
            ..other.clone()
        };
        let refused = || {
            matches!(
                node.retire_placement_through(id, 1, Some(&running)),
                Err(VmmError::SleepBusy)
            )
        };
        assert!(refused());
        assert!(node.placement_given_up(id, 1).unwrap().is_none());
        // Also if it was only stopped before.
        node.retire_placement_through(id, 1, None).unwrap();
        assert!(refused());
        let released = || node.placement_given_up(id, 1).unwrap().unwrap().released;
        assert_eq!(released(), None);
        assert!(node.retire_placement_through(id, 1, Some(&other)).unwrap());
        assert_eq!(released(), Some(other));
    }

    #[test]
    fn a_fence_keeps_the_server_that_a_release_named() {
        let directory = tempfile::tempdir().unwrap();
        let node = retained::hold_tests::fixture_driver(directory.path());
        fs::create_dir_all(node.instances()).unwrap();
        fs::create_dir_all(&node.retained_dir).unwrap();
        let id = Uuid::new_v4();
        let released = || node.placement_given_up(id, 2).unwrap().unwrap().released;
        assert!(node.placement_given_up(id, 2).unwrap().is_none());
        // Stopped after a reboot, and released only then. Its disk can be backed up until
        // then, also for a later copy whose start never came here.
        let may_read = |generation| node.check_placement_capture(id, generation).is_ok();
        node.retire_placement_through(id, 2, None).unwrap();
        assert_eq!(released(), None);
        assert!(!may_read(1) && may_read(2) && may_read(3));
        let first = to("first", LastDisk::Missing(DiskGap::Crashed));
        // A repeat cannot say later that the disk was saved.
        let repeat = to("first", LastDisk::Saved(None));
        for release in [Some(&first), Some(&repeat), None] {
            node.retire_placement_through(id, 2, release).unwrap();
            assert_eq!(released().as_ref(), Some(&first));
            assert!(!may_read(1) && !may_read(2));
        }
        let second = to("second", LastDisk::Saved(None));
        assert!(node.retire_placement_through(id, 2, Some(&second)).is_err());
        node.fence_placement(id, 2).unwrap();
        assert_eq!(released(), Some(first));
    }

    #[test]
    fn terminal_placement_failures_survive_node_restart() {
        const STATE_DIR: &str = "PP_TEST_PLACEMENT_FAILURE_STATE_DIR";
        let lease = PlacementLease {
            generation: 2,
            boot_id: Uuid::nil(),
            lease: crate::VmLease {
                revision: 1,
                expires_at_ms: u64::MAX,
            },
            maximum_expires_at_ms: u64::MAX,
        };
        let attempts = [
            (
                Uuid::from_u128(1),
                PlacementFailure::NewerSnapshot(Uuid::from_u128(3)),
            ),
            (
                Uuid::from_u128(2),
                PlacementFailure::UnreadableSnapshot(Uuid::from_u128(4)),
            ),
        ];
        if let Some(directory) = std::env::var_os(STATE_DIR) {
            let node = retained::hold_tests::fixture_driver(Path::new(&directory));
            fs::create_dir_all(node.instances()).unwrap();
            for (id, _) in attempts {
                assert!(matches!(
                    node.prepare_placement(id, lease, false).unwrap(),
                    PlacementPreparation::New
                ));
            }
            // Exit after settlement for the first refusal and before settlement for the second.
            let [(first, first_failure), (second, second_failure)] = attempts;
            node.fail_placement(first, lease.generation, first_failure)
                .unwrap();
            node.record_placement_failure(second, lease.generation, second_failure)
                .unwrap();
            return;
        }

        let directory = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "firecracker::placement::tests::terminal_placement_failures_survive_node_restart",
            ])
            .env(STATE_DIR, directory.path())
            .status()
            .unwrap();
        assert!(status.success());

        let node = retained::hold_tests::fixture_driver(directory.path());
        for (id, failure) in attempts {
            let replay = node.prepare_placement(id, lease, false).unwrap();
            assert!(
                matches!(replay, PlacementPreparation::Failed(saved) if saved == failure),
                "placement {id} lost its failure reason {failure:?}"
            );
            assert!(node.confirm_hosted_disk_missing(id).unwrap());
        }
    }

    #[test]
    fn only_fenced_and_settled_deletes_outside_the_registration_window_are_pruned() {
        let dir = tempfile::tempdir().unwrap();
        let id = Uuid::new_v4();
        let boot = Uuid::new_v4();
        let path = dir.path().join(format!("placement-{id}.json"));
        let mut launch = Launch {
            generation: 2,
            boot_id: boot,
            ready_at_ms: None,
            failure: None,
            fenced: true,
            retryable: false,
            delete_after_us: None,
            released: None,
        };
        write_json(&path, &launch).unwrap();
        prune_deleted_journals(dir.path(), boot).unwrap();
        assert!(path.exists());
        launch.delete_after_us = Some(u64::MAX);
        write_json(&path, &launch).unwrap();
        prune_deleted_journals(dir.path(), boot).unwrap();
        assert!(path.exists());
        assert_eq!(pending_prunes(dir.path()).unwrap(), [(id, u64::MAX)]);
        prune_deleted_journals(dir.path(), Uuid::new_v4()).unwrap();
        assert!(!path.exists());
        assert!(pending_prunes(dir.path()).unwrap().is_empty());
    }
}
