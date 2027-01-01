use super::*;

pub(super) const STAGING_PREFIX: &str = ".state-backup-";
const CAPTURE_PAUSE: &str = "backup-pause.json";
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
        Ok(BackupDisk {
            file: self.portable_staging_file()?,
            reservation: Some(reservation),
        })
    }

    fn portable_staging_file(&self) -> Result<tempfile::NamedTempFile, VmmError> {
        tempfile::Builder::new()
            .prefix(STAGING_PREFIX)
            .tempfile_in(&self.snapshots)
            .map_err(driver_error)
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
        let _lifecycle = machine.lifecycle.try_lock().map_err(|error| match error {
            TryLockError::WouldBlock => VmmError::SleepBusy,
            TryLockError::Poisoned(error) => lock_error(error),
        })?;
        if machine.removing.load(Ordering::Acquire)
            || (machine.sleep_state() == Some(pp_api::power::SleepState::Sleeping)
                && !super::sleep::sleep_journal_readable(&machine.directory))
        {
            return Err(VmmError::InvalidState {
                id,
                operation: "capture disk",
            });
        }
        let parked = machine.releases_compute();
        if parked {
            if machine.alive().map_err(driver_error)? {
                return Err(VmmError::SleepBusy);
            }
        } else {
            if machine.sleep_state().is_some() {
                return Err(VmmError::SleepBusy);
            }
            machine.require_unparked().map_err(driver_error)?;
        }
        let config = &machine.record.config;
        let layout = DiskLayout {
            bytes: u64::from(config.resources.disk_mb.get()) * MIB,
            base_sha256: config.image.rootfs_sha256.clone(),
        };
        let disk = self.backup_disk(layout.bytes)?;
        let source = open_writable_disk(machine.root(), &layout)?;
        if parked {
            let captured_at_ms = capture_writable_disk(&source, &disk)?;
            return Ok((disk, layout, captured_at_ms));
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
        let marker = machine.directory.join(CAPTURE_PAUSE);
        let resume = || {
            resume_capture(
                id,
                &machine.directory,
                machine.uid(),
                &machine.backup_resume_failed,
            )?;
            machine.reattached_paused.store(false, Ordering::Release);
            clear_capture_pause(&machine.directory).map_err(driver_error)?;
            Ok(())
        };
        let capture = || capture_writable_disk(&source, &disk);
        let captured_at_ms = if state == "Paused" && !marker.try_exists().map_err(driver_error)? {
            capture()?
        } else {
            // A later capture can recover a VM already paused by a failed capture.
            if state == "Paused" {
                resume()?;
            }
            // Persist the intent before PATCH. The daemon can die before the
            // pause reply, or at any point before the VM is running again.
            write_json(&marker, &()).map_err(driver_error)?;
            capture_with_resume(
                || set_state(&machine.directory, machine.uid(), "Paused"),
                capture,
                resume,
            )?
        };
        Ok((disk, layout, captured_at_ms))
    }

    pub(super) fn capture_retained_backup(
        &self,
        id: Uuid,
    ) -> Result<(BackupDisk, DiskLayout, u64), VmmError> {
        self.capture_archived_disk(id, true)
    }

    pub(super) fn capture_archived_disk(
        &self,
        id: Uuid,
        reserve: bool,
    ) -> Result<(BackupDisk, DiskLayout, u64), VmmError> {
        if crate::retained_cutover_held() {
            return Err(VmmError::Driver(
                "retained disk cutover hold is active".into(),
            ));
        }
        let _retained = self.retained.lock().map_err(lock_error)?;
        let directory = self.retained_dir.join(id.to_string());
        if super::sleep::away::disk_removed(&directory) {
            return Err(VmmError::NotFound(id));
        }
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
        let disk = if reserve {
            self.backup_disk(layout.bytes)?
        } else {
            // Only a reflink will use this file, against the archive's charge.
            BackupDisk {
                file: self.portable_staging_file()?,
                reservation: None,
            }
        };
        let source = open_writable_disk(&directory.join("root"), &layout)?;
        let captured_at_ms = capture_writable_disk(&source, &disk)?;
        Ok((disk, layout, captured_at_ms))
    }

    pub(super) fn allocate_backup_disk(
        &self,
        id: Uuid,
        config: &MachineConfig,
        disk: BackupDisk,
        layout: &DiskLayout,
        check: CreateCheck<'_>,
    ) -> Result<(), VmmError> {
        self.allocate_portable_disk(id, config, disk, layout, check, None)
    }

    pub(super) fn allocate_portable_disk(
        &self,
        id: Uuid,
        config: &MachineConfig,
        mut disk: BackupDisk,
        layout: &DiskLayout,
        check: CreateCheck<'_>,
        order: Option<crate::PlacementLease>,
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
        let credit = if order.is_some() && disk.reservation.is_none() {
            self.retained_placement_credit(id)?
        } else {
            0
        };
        drop(disk.reservation.take());
        self.allocate(
            id,
            &config,
            Some(SnapshotFiles::PortableDisk(disk.file.path(), credit)),
            false,
            None,
            check,
        )?;
        self.start_disk_machine(id, check, order)
    }
}

pub(super) fn recover_capture_pause(
    id: Uuid,
    directory: &Path,
    uid: u32,
    state: &str,
    resume_failed: &AtomicBool,
) -> io::Result<bool> {
    if !directory.join(CAPTURE_PAUSE).try_exists()? {
        return Ok(state == "Paused");
    }
    match state {
        "Running" => {}
        "Paused" => {
            if let Err(error) = resume_capture(id, directory, uid, resume_failed) {
                tracing::error!(sandbox = %id, %error, "could not recover interrupted backup capture");
                return Ok(true);
            }
        }
        _ => {
            return Err(io::Error::other(format!(
                "unexpected VM state with a backup pause: {state}"
            )));
        }
    }
    clear_capture_pause(directory)?;
    Ok(false)
}

fn resume_capture(
    id: Uuid,
    directory: &Path,
    uid: u32,
    resume_failed: &AtomicBool,
) -> Result<(), VmmError> {
    sleep::require_awake_jail(directory).map_err(driver_error)?;
    resume_after_capture(
        id,
        resume_failed,
        || set_state(directory, uid, "Resumed"),
        || {
            socket::vm_state(api(
                &directory.join("root/api.sock"),
                uid,
                "GET",
                "/",
                serde_json::Value::Null,
                CreateCheck::default(),
                CAPTURE_RPC_TIMEOUT,
            )?)
        },
    )
}

pub(super) fn clear_capture_pause(directory: &Path) -> io::Result<()> {
    match fs::remove_file(directory.join(CAPTURE_PAUSE)) {
        Ok(()) => File::open(directory)?.sync_all(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

pub(super) fn open_writable_disk(root: &Path, layout: &DiskLayout) -> Result<File, VmmError> {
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

pub(super) fn capture_writable_disk(source: &File, disk: &BackupDisk) -> Result<u64, VmmError> {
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

fn set_state(directory: &Path, uid: u32, state: &str) -> Result<(), VmmError> {
    sleep::require_awake_jail(directory).map_err(driver_error)?;
    api(
        &directory.join("root/api.sock"),
        uid,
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
    use std::{
        cell::Cell,
        io::{Read, Write},
        os::unix::net::{UnixListener, UnixStream},
    };

    fn accept_capture_request(listener: &UnixListener) -> UnixStream {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream
                        .set_read_timeout(Some(Duration::from_secs(3)))
                        .unwrap();
                    return stream;
                }
                Err(error)
                    if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("did not receive the Firecracker request: {error}"),
            }
        }
    }

    #[test]
    fn reattach_resumes_capture_pauses_and_preserves_unmarked_pauses() {
        let jail = tempfile::tempdir().unwrap();
        let root = jail.path().join("root");
        fs::create_dir(&root).unwrap();
        let listener = UnixListener::bind(root.join("api.sock")).unwrap();
        listener.set_nonblocking(true).unwrap();
        let id = Uuid::new_v4();
        let uid = unsafe { libc::geteuid() };
        let failed = AtomicBool::new(false);
        // An unmarked pause may have been requested by the user. Stale
        // markers on a running VM only need to be removed.
        assert!(recover_capture_pause(id, jail.path(), uid, "Paused", &failed).unwrap());
        let marker = jail.path().join(CAPTURE_PAUSE);
        write_json(&marker, &()).unwrap();
        assert!(!recover_capture_pause(id, jail.path(), uid, "Running", &failed).unwrap());
        assert!(!marker.exists());
        write_json(&marker, &()).unwrap();

        thread::scope(|scope| {
            scope.spawn(|| {
                let mut patch = accept_capture_request(&listener);
                let mut request = [0; 256];
                let count = patch.read(&mut request).unwrap();
                assert!(request[..count].starts_with(b"PATCH /vm "));
                assert!(marker.exists());
                patch.write_all(b"HTTP/1.1 204 No Content\r\n\r\n").unwrap();
                let mut get = accept_capture_request(&listener);
                let count = get.read(&mut request).unwrap();
                assert!(request[..count].starts_with(b"GET / "));
                assert!(marker.exists());
                get.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 19\r\n\r\n{\"state\":\"Running\"}",
                )
                .unwrap();
            });
            assert!(!recover_capture_pause(id, jail.path(), uid, "Paused", &failed).unwrap());
        });
        assert!(!failed.load(Ordering::Acquire));
        assert!(!marker.exists());
    }

    #[test]
    fn reattach_flags_a_backup_pause_when_firecracker_cannot_resume() {
        let jail = tempfile::tempdir().unwrap();
        let marker = jail.path().join(CAPTURE_PAUSE);
        write_json(&marker, &()).unwrap();
        let failed = AtomicBool::new(false);
        let uid = unsafe { libc::geteuid() };
        assert!(
            recover_capture_pause(Uuid::new_v4(), jail.path(), uid, "Paused", &failed).unwrap()
        );
        assert!(failed.load(Ordering::Acquire));
        assert!(marker.exists());
    }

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
