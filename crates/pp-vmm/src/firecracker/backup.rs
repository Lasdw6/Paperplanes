use super::*;

pub(super) const STAGING_PREFIX: &str = ".state-backup-";
const CAPTURE_RPC_TIMEOUT: Duration = Duration::from_secs(3);

impl Firecracker {
    pub fn backup_bytes_per_second(&self) -> u64 {
        let budget = &self.limits.disk_budget;
        let bandwidth = [
            Some(budget.bandwidth_mib_per_sec),
            budget.read_mib_per_sec,
            budget.write_mib_per_sec,
            budget.peak_mib_per_sec,
        ]
        .into_iter()
        .flatten()
        .map(|value| u64::from(value.get()) * MIB)
        .min()
        .unwrap_or(MIB);
        let ops = [
            budget.read_iops,
            budget.write_iops,
            budget.ops_per_sec.map(|v| v.get()),
        ]
        .into_iter()
        .flatten()
        .min()
        .map_or(u64::MAX, |value| u64::from(value) * 256 * 1024);
        bandwidth.min(ops) / 16
    }

    pub(super) fn backup_disk(&self, bytes: u64) -> Result<BackupDisk, VmmError> {
        let mib = bytes.div_ceil(MIB);
        let machines = self.machines()?;
        self.check_disk(&machines, mib)?;
        self.snapshot_disk_mib.fetch_add(mib, Ordering::AcqRel);
        drop(machines);
        let reservation = SnapshotSpace {
            reserved: Arc::clone(&self.snapshot_disk_mib),
            mib,
        };
        let file = tempfile::Builder::new()
            .prefix(STAGING_PREFIX)
            .tempfile_in(&self.snapshots)
            .map_err(driver_error)?;
        Ok(BackupDisk {
            file,
            reservation: Some(reservation),
        })
    }

    pub(super) fn capture_backup_disk(
        &self,
        id: Uuid,
    ) -> Result<(BackupDisk, DiskLayout, u64), VmmError> {
        let machine = self.machine(id)?;
        let _lifecycle = machine
            .lifecycle
            .try_lock()
            .map_err(|_| VmmError::InvalidState {
                id,
                operation: "capture disk during a lifecycle transition",
            })?;
        let config = &machine.record.config;
        let layout = DiskLayout {
            bytes: u64::from(config.resources.disk_mb.get()) * MIB,
            base_sha256: config.image.rootfs_sha256.clone(),
        };
        let disk = self.backup_disk(layout.bytes)?;
        let source = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(
                machine
                    .root()
                    .join(rootfs::writable_drive(layout.base_sha256.is_some())),
            )
            .map_err(driver_error)?;
        let metadata = source.metadata().map_err(driver_error)?;
        if !metadata.is_file() || metadata.len() != layout.bytes {
            return Err(VmmError::Driver("invalid writable backup disk".into()));
        }
        let state = machine
            .state(CreateCheck::default(), CAPTURE_RPC_TIMEOUT)
            .map_err(driver_error)?;
        if state != "Running" && state != "Paused" {
            return Err(VmmError::InvalidState {
                id,
                operation: "capture disk",
            });
        }
        let running = state == "Running";
        let capture = (|| {
            if running {
                set_state(&machine, "Paused")?;
            }
            if !host::reflink(&source, disk.file.as_file()).map_err(driver_error)? {
                return Err(VmmError::Driver(
                    "portable disk capture requires a reflink-enabled sandbox filesystem".into(),
                ));
            }
            crate::unix_millis()
        })();
        // A timed out pause might have taken effect. Always attempt to resume a
        // VM that was running before capture while still holding its lifecycle.
        if running {
            set_state(&machine, "Resumed")?;
        }
        Ok((disk, layout, capture?))
    }

    pub(super) fn allocate_backup_disk(
        &self,
        id: Uuid,
        config: &MachineConfig,
        mut disk: BackupDisk,
        layout: &DiskLayout,
        check: CreateCheck<'_>,
    ) -> Result<(), VmmError> {
        let config = if layout.base_sha256.is_some() {
            self.configure_warm_root(config.clone())?
        } else {
            config.clone()
        };
        if layout.bytes != u64::from(config.resources.disk_mb.get()) * MIB
            || layout.base_sha256 != config.image.rootfs_sha256
        {
            return Err(VmmError::IncompatibleSnapshot(id));
        }
        // The verified staging file's allocated bytes now count against free
        // space. The normal admission path reserves the restored writable disk.
        drop(disk.reservation.take());
        self.allocate(
            id,
            &config,
            Some(SnapshotFiles::PortableDisk(disk.file.path())),
            false,
            None,
            check,
        )?;
        self.start_checked(id, check)
    }
}

fn set_state(machine: &Machine, state: &str) -> Result<(), VmmError> {
    api(
        &machine.root().join("api.sock"),
        machine.uid(),
        "PATCH",
        "/vm",
        json!({ "state": state }),
        CreateCheck::default(),
        CAPTURE_RPC_TIMEOUT,
    )
    .map(drop)
    .map_err(driver_error)
}
