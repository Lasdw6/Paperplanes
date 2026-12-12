use super::*;

pub(super) const STAGING_PREFIX: &str = ".state-backup-";
const CAPTURE_RPC_TIMEOUT: Duration = Duration::from_secs(3);
const RESUME_ATTEMPTS: usize = 3;
const RESUME_RETRY_DELAY: Duration = Duration::from_millis(50);

impl Firecracker {
    pub fn backup_bytes_per_second(&self) -> u64 {
        self.transfer_bytes_per_second() / 16
    }

    pub fn restore_bytes_per_second(&self) -> u64 {
        self.transfer_bytes_per_second() / 4
    }

    fn transfer_bytes_per_second(&self) -> u64 {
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
        bandwidth.min(ops)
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
        let machine = match self.machine(id) {
            Ok(machine) => machine,
            Err(VmmError::NotFound(_)) => return self.capture_retained_backup(id),
            Err(error) => return Err(error),
        };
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
        let source = open_writable_disk(machine.root(), &layout)?;
        let state = machine
            .state(CreateCheck::default(), CAPTURE_RPC_TIMEOUT)
            .map_err(driver_error)?;
        if state != "Running" && state != "Paused" {
            return Err(VmmError::InvalidState {
                id,
                operation: "capture disk",
            });
        }
        let resume = || {
            resume_after_capture(
                id,
                &machine.backup_resume_failed,
                || set_state(&machine, "Resumed"),
                || machine.state(CreateCheck::default(), CAPTURE_RPC_TIMEOUT),
            )
        };
        let capture = || capture_writable_disk(&source, &disk);
        let captured_at_ms =
            if state == "Paused" && !machine.backup_resume_failed.load(Ordering::Acquire) {
                capture()?
            } else {
                // A later capture can recover a VM already paused by a failed
                // capture. Keep deliberate pauses on the separate path above.
                if state == "Paused" {
                    resume()?;
                }
                capture_with_resume(|| set_state(&machine, "Paused"), capture, resume)?
            };
        Ok((disk, layout, captured_at_ms))
    }

    fn capture_retained_backup(&self, id: Uuid) -> Result<(BackupDisk, DiskLayout, u64), VmmError> {
        let _retained = self.retained.lock().map_err(lock_error)?;
        let directory = self.retained_dir.join(id.to_string());
        let record = read_json::<MachineRecord>(&directory.join("vm.json")).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                VmmError::NotFound(id)
            } else {
                driver_error(error)
            }
        })?;
        let layout = DiskLayout {
            bytes: u64::from(record.config.resources.disk_mb.get()) * MIB,
            base_sha256: record.config.image.rootfs_sha256,
        };
        let disk = self.backup_disk(layout.bytes)?;
        let source = open_writable_disk(&directory.join("root"), &layout)?;
        let captured_at_ms = capture_writable_disk(&source, &disk)?;
        Ok((disk, layout, captured_at_ms))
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

fn open_writable_disk(root: &Path, layout: &DiskLayout) -> Result<File, VmmError> {
    let source = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(root.join(rootfs::writable_drive(layout.base_sha256.is_some())))
        .map_err(driver_error)?;
    let metadata = source.metadata().map_err(driver_error)?;
    if !metadata.is_file() || metadata.len() != layout.bytes {
        return Err(VmmError::Driver("invalid writable backup disk".into()));
    }
    Ok(source)
}

fn capture_writable_disk(source: &File, disk: &BackupDisk) -> Result<u64, VmmError> {
    if !host::reflink(source, disk.file.as_file()).map_err(driver_error)? {
        return Err(VmmError::Driver(
            "portable disk capture requires a reflink-enabled sandbox filesystem".into(),
        ));
    }
    crate::unix_millis()
}

fn capture_with_resume<T>(
    pause: impl FnOnce() -> Result<(), VmmError>,
    capture: impl FnOnce() -> Result<T, VmmError>,
    resume: impl FnOnce() -> Result<(), VmmError>,
) -> Result<T, VmmError> {
    // A timed-out pause may still have taken effect. Arm cleanup before it.
    let mut guard = ResumeOnDrop(Some(resume));
    let captured = pause().and_then(|()| capture());
    guard.0.take().unwrap()()?;
    captured
}

struct ResumeOnDrop<F: FnOnce() -> Result<(), VmmError>>(Option<F>);

impl<F: FnOnce() -> Result<(), VmmError>> Drop for ResumeOnDrop<F> {
    fn drop(&mut self) {
        if let Some(resume) = self.0.take()
            && let Err(error) = resume()
        {
            tracing::error!(%error, "backup capture cleanup failed");
        }
    }
}

fn resume_after_capture(
    id: Uuid,
    resume_failed: &AtomicBool,
    mut resume: impl FnMut() -> Result<(), VmmError>,
    mut state: impl FnMut() -> io::Result<String>,
) -> Result<(), VmmError> {
    let mut last_failure = String::new();
    for attempt in 0..RESUME_ATTEMPTS {
        if attempt > 0 {
            std::thread::sleep(RESUME_RETRY_DELAY);
        }
        let request = resume();
        last_failure = match state() {
            Ok(state) if state == "Running" => {
                resume_failed.store(false, Ordering::Release);
                return Ok(());
            }
            Ok(state) => format!("Firecracker reported {state}"),
            Err(error) => format!("could not read Firecracker state: {error}"),
        };
        if let Err(error) = request {
            last_failure = format!("{error}; {last_failure}");
        }
    }
    resume_failed.store(true, Ordering::Release);
    Err(VmmError::Driver(format!(
        "could not confirm VM {id} resumed after backup capture: {last_failure}"
    )))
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn capture_retries_resume_after_successful_reflink() {
        let failed = AtomicBool::new(false);
        let resumed = Cell::new(false);
        let attempts = Cell::new(0);
        let captured = capture_with_resume(
            || Ok(()),
            || Ok(42),
            || {
                resume_after_capture(
                    Uuid::nil(),
                    &failed,
                    || {
                        attempts.set(attempts.get() + 1);
                        if attempts.get() == 1 {
                            return Err(VmmError::Driver("injected resume timeout".into()));
                        }
                        resumed.set(true);
                        Ok(())
                    },
                    || Ok(if resumed.get() { "Running" } else { "Paused" }.into()),
                )
            },
        );
        assert_eq!(captured.unwrap(), 42);
        assert_eq!(attempts.get(), 2);
        assert!(!failed.load(Ordering::Acquire));
    }

    #[test]
    fn capture_checks_state_after_lost_resume_ack_even_when_reflink_fails() {
        let failed = AtomicBool::new(true);
        let captured = capture_with_resume(
            || Ok(()),
            || Err::<(), _>(VmmError::Driver("injected reflink error".into())),
            || {
                resume_after_capture(
                    Uuid::nil(),
                    &failed,
                    || Err(VmmError::Driver("injected resume timeout".into())),
                    || Ok("Running".into()),
                )
            },
        );
        assert_eq!(captured.unwrap_err().to_string(), "injected reflink error");
        assert!(!failed.load(Ordering::Acquire));
    }

    #[test]
    fn capture_marks_unconfirmed_resume_unhealthy_after_bounded_retries() {
        let failed = AtomicBool::new(false);
        let attempts = Cell::new(0);
        let captured = capture_with_resume(
            || Err(VmmError::Driver("injected pause timeout".into())),
            || panic!("cannot reflink after pause failed"),
            || {
                resume_after_capture(
                    Uuid::nil(),
                    &failed,
                    || {
                        attempts.set(attempts.get() + 1);
                        Err(VmmError::Driver("injected resume timeout".into()))
                    },
                    || Ok("Paused".into()),
                )
            },
        );
        let error: Result<(), _> = captured;
        assert!(
            error
                .unwrap_err()
                .to_string()
                .contains("Firecracker reported Paused")
        );
        assert_eq!(attempts.get(), RESUME_ATTEMPTS);
        assert!(failed.load(Ordering::Acquire));
    }
}
