//! Durable single-use checkpoints for VMs that keep their writable drive and identity.
use super::*;
use pp_api::power::{SandboxActivity, SandboxPower, SleepState};
use std::io::Read;

const JOURNAL: &str = "sleep.json";
const SLEEP_MEMORY: &str = "sleep-memory";
const SLEEP_VMSTATE: &str = "sleep-vmstate";
pub(super) const BLOCK_GUESTS: usize = usize::MAX;
const CAPTURING: u8 = 1;
const REQUESTED: u8 = 2;
const COMMITTING: u8 = 3;
const STATE_BUDGET_MIB: u64 = 16;

#[cfg(test)]
fn checkpoint_test_fault(point: &str) {
    if std::env::var("PP_SLEEP_TEST_FAULT").as_deref() == Ok(point) {
        std::process::exit(72);
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Capturing,
    AbortingCapture,
    Asleep,
    Loading,
    Waking,
    Failed,
    Awake,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct Journal {
    pub(super) id: Uuid,
    phase: Phase,
    compatibility: Compatibility,
    memory_bytes: u64,
    #[serde(default)]
    pause_ms: u64,
    #[serde(default)]
    mapped_mib: u64,
    state_bytes: u64,
    boot: u64,
    asleep_until_ms: u64,
    #[serde(default)]
    digests: Option<[String; 2]>,
    lease: Option<SleepLease>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
struct SleepLease {
    lease: VmLease,
    window: leases::LeaseWindow,
    boot_ms: u64,
}

impl SleepLease {
    fn due(self, boot: Uuid, captured_boot: Uuid) -> bool {
        let now = crate::unix_millis().unwrap_or(u64::MAX);
        now < self.window.wall_ms
            || now >= self.lease.expires_at_ms
            || (boot == captured_boot && leases::boot_millis().unwrap_or(u64::MAX) >= self.boot_ms)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct Compatibility {
    boot_id: Uuid,
    host_kernel: String,
    vmm: SnapshotMetadata,
    executable: FileStamp,
    firecracker: FileStamp,
    guest_kernel: FileStamp,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct FileStamp {
    dev: u64,
    inode: u64,
    size: u64,
    changed: (i64, i64),
}

impl FileStamp {
    fn read(path: &Path) -> io::Result<Self> {
        let stat = fs::metadata(path)?;
        Ok(Self {
            dev: stat.dev(),
            inode: stat.ino(),
            size: stat.len(),
            changed: (stat.mtime(), stat.mtime_nsec()),
        })
    }
}

fn read_journal(directory: &Path) -> io::Result<Option<Journal>> {
    let path = directory.join(JOURNAL);
    match fs::symlink_metadata(&path) {
        Ok(stat) if stat.is_file() && stat.uid() == 0 && stat.mode() & 0o077 == 0 => {
            read_json(&path).map(Some)
        }
        Ok(_) => Err(io::Error::other("invalid sleep journal permissions")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub(super) fn has_marker(directory: &Path) -> io::Result<bool> {
    Ok(read_journal(directory)?
        .is_some_and(|journal| !matches!(journal.phase, Phase::Awake | Phase::AbortingCapture)))
}

pub(super) fn require_awake_jail(directory: &Path) -> io::Result<()> {
    if has_marker(directory)? {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "VM is fenced by its sleep journal",
        ));
    }
    Ok(())
}

enum CheckpointCall {
    Pause,
    Save,
    AbortCapture,
    LoadPaused,
    ResumeConsumed,
    BootDisk,
}

#[cfg(test)]
thread_local! {
    pub(super) static HOLD_SAVED_SOURCE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(super) static DROP_WAKE_ACK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

impl Journal {
    fn save(&self, directory: &Path) -> io::Result<()> {
        write_json(&directory.join(JOURNAL), self)
    }

    fn storage_mib(&self) -> u64 {
        self.memory_bytes.div_ceil(MIB) + self.state_bytes.div_ceil(MIB)
    }
}

fn discard_files(root: &Path) -> io::Result<()> {
    unlink(&root.join(SLEEP_MEMORY))?;
    unlink(&root.join(SLEEP_VMSTATE))?;
    File::open(root)?.sync_all()
}

pub(super) fn awake_image_mib(directory: &Path) -> io::Result<u64> {
    Ok(read_journal(directory)?
        .filter(|journal| journal.phase == Phase::Awake)
        .map_or(0, |journal| journal.mapped_mib.max(journal.storage_mib())))
}

pub(super) fn recover(
    instances: &Path,
    cgroups: &Path,
    boot_id: Uuid,
) -> io::Result<Vec<(MachineRecord, Journal)>> {
    let mut parked = Vec::new();
    for (physical, directory) in vm_entries(instances)? {
        let Some(mut journal) = read_journal(&directory)? else {
            continue;
        };
        let record: MachineRecord = read_json(&directory.join("vm.json"))?;
        validate_machine_record(&directory, physical, &record)?;
        if record.owner != Some(MachineOwner::Sandbox(journal.id))
            || journal.id.is_nil()
            || retained::hosted_lease_sandbox(&directory)? != journal.lease.map(|_| journal.id)
        {
            return Err(io::Error::other(
                "sleep journal does not match VM ownership",
            ));
        }
        let live = survivor_populated(cgroups, physical)?;
        if journal.phase == Phase::Awake && live {
            discard_files(&record.root)?;
            continue;
        }
        if live
            && matches!(journal.phase, Phase::Capturing | Phase::AbortingCapture)
            && journal.lease.is_none()
            && journal.compatibility.boot_id == boot_id
            && probe_survivor(&record, cgroups)
                .is_ok_and(|peer| matches!(peer.state.as_str(), "Running" | "Paused"))
        {
            // Let startup prove the recovered network before admitting or resuming the peer.
            discard_files(&record.root)?;
            journal.phase = Phase::AbortingCapture;
            journal.memory_bytes = 0;
            journal.state_bytes = 0;
            journal.save(&directory)?;
            continue;
        }
        if live {
            host::remove_cgroup_at(&cgroups.join(physical.to_string()))?;
        }
        if journal.phase == Phase::Loading {
            journal.phase = Phase::Asleep;
            journal.save(&directory)?;
        }
        if journal.phase != Phase::Asleep {
            // Capturing had no commit. Waking permanently spent the snapshot.
            discard_files(&record.root)?;
            journal.phase = Phase::Failed;
            journal.memory_bytes = 0;
            journal.state_bytes = 0;
            journal.save(&directory)?;
        }
        parked.push((record, journal));
    }
    Ok(parked)
}

impl Machine {
    pub(super) fn require_unparked(&self) -> io::Result<()> {
        if self.sleep_state().is_some() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "VM is changing power state or sleeping",
            ));
        }
        require_awake_jail(&self.directory)
    }

    fn checkpoint_api(&self, call: CheckpointCall, check: CreateCheck<'_>) -> io::Result<()> {
        let journal = read_journal(&self.directory)?.ok_or(io::ErrorKind::InvalidData)?;
        let (method, path, body) = match (call, journal.phase) {
            (CheckpointCall::Pause, Phase::Capturing) => {
                ("PATCH", "/vm", json!({"state":"Paused"}))
            }
            (CheckpointCall::Save, Phase::Capturing) => (
                "PUT",
                "/snapshot/create",
                json!({
                    "snapshot_type":"Full",
                    "snapshot_path":format!("/{SLEEP_VMSTATE}"),
                    "mem_file_path":format!("/{SLEEP_MEMORY}"),
                }),
            ),
            (CheckpointCall::AbortCapture, Phase::Capturing) => {
                ("PATCH", "/vm", json!({"state":"Resumed"}))
            }
            (CheckpointCall::LoadPaused, Phase::Loading) => (
                "PUT",
                "/snapshot/load",
                json!({
                    "snapshot_path":format!("/{SLEEP_VMSTATE}"),
                    "mem_backend":{"backend_type":"File","backend_path":format!("/{SLEEP_MEMORY}")},
                    "resume_vm":false,
                }),
            ),
            (CheckpointCall::ResumeConsumed, Phase::Waking) => {
                for name in [SLEEP_MEMORY, SLEEP_VMSTATE] {
                    match fs::symlink_metadata(self.root().join(name)) {
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                        Err(error) => return Err(error),
                        Ok(_) => {
                            return Err(io::Error::other("sleep checkpoint name still exists"));
                        }
                    }
                }
                ("PATCH", "/vm", json!({"state":"Resumed"}))
            }
            (CheckpointCall::BootDisk, Phase::Waking)
                if journal.memory_bytes == 0 && journal.state_bytes == 0 =>
            {
                ("PUT", "/actions", json!({"action_type":"InstanceStart"}))
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "invalid sleep checkpoint transition",
                ));
            }
        };
        self.raw_api(method, path, body, check).map(drop)
    }

    pub(super) fn sleep_state(&self) -> Option<SleepState> {
        match self.sleep_phase.load(Ordering::Acquire) {
            1 => Some(SleepState::Sleeping),
            2 => Some(SleepState::Asleep),
            3 => Some(SleepState::Waking),
            4 => Some(SleepState::Failed),
            _ => None,
        }
    }

    fn set_sleep_state(&self, state: Option<SleepState>) {
        let value = match state {
            None | Some(SleepState::Awake) => 0,
            Some(SleepState::Sleeping) => 1,
            Some(SleepState::Asleep) => 2,
            Some(SleepState::Waking) => 3,
            Some(SleepState::Failed) => 4,
        };
        self.sleep_phase.store(value, Ordering::Release);
    }

    pub(super) fn signal_sleep_demand(&self) {
        let _ = self.sleep_demand.compare_exchange(
            CAPTURING,
            REQUESTED,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }

    pub(super) fn releases_compute(&self) -> bool {
        matches!(
            self.sleep_state(),
            Some(SleepState::Asleep | SleepState::Failed)
        )
    }

    fn sleep_probe(&self, sync_disks: bool) -> io::Result<SandboxActivity> {
        let reply = self.guest(
            Request::SleepActivity { sync_disks },
            Duration::from_secs(30),
            None,
        )?;
        match reply {
            Reply::SleepActivity {
                background_processes,
                network_may_be_active,
                vmgenid,
                cpu_busy_percent,
            } => Ok(SandboxActivity {
                guest_operations: 0,
                background_processes,
                network_may_be_active,
                vmgenid,
                cpu_busy_percent,
                changing_state: false,
            }),
            _ => Err(io::Error::other("guest sleep activity is unavailable")),
        }
    }

    fn save_sleep_files(&self) -> io::Result<(u64, u64)> {
        let root = self.root();
        let memory = snapshot_file(&root.join(SLEEP_MEMORY), self.uid())?;
        let state = snapshot_file(&root.join(SLEEP_VMSTATE), self.uid())?;
        self.checkpoint_api(CheckpointCall::Save, CreateCheck::default())?;
        // Reopen after the API call so we verify the same files that restore will open.
        let memory = seal_snapshot(&root.join(SLEEP_MEMORY), &memory, self.uid())?;
        let state = seal_snapshot(&root.join(SLEEP_VMSTATE), &state, self.uid())?;
        if memory != u64::from(self.record.config.resources.memory_mb.get()) * MIB
            || state == 0
            || state > STATE_BUDGET_MIB * MIB
        {
            return Err(io::Error::other("invalid sleep snapshot size"));
        }
        let disk = if self.record.config.image.rootfs_sha256.is_some() {
            rootfs::UPPER
        } else {
            rootfs::LEGACY_ROOT
        };
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(root.join(disk))?
            .sync_all()?;
        File::open(root)?.sync_all()?;
        Ok((memory, state))
    }
}

fn snapshot_file(path: &Path, uid: u32) -> io::Result<File> {
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    fchown(&file, Some(uid), Some(uid))?;
    Ok(file)
}

fn seal_snapshot(path: &Path, created: &File, uid: u32) -> io::Result<u64> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let actual = file.metadata()?;
    let original = created.metadata()?;
    if !actual.is_file() || actual.dev() != original.dev() || actual.ino() != original.ino() {
        return Err(io::Error::other(
            "Firecracker replaced the sleep snapshot file",
        ));
    }
    if actual.uid() != uid || actual.gid() != uid || actual.mode() & 0o777 != 0o600 {
        return Err(io::Error::other("invalid sleep snapshot permissions"));
    }
    file.sync_all()?;
    Ok(actual.len())
}

fn idle_for_sleep(activity: &SandboxActivity, policy: pp_profile::SleepPolicy) -> bool {
    activity
        .cpu_busy_percent
        .is_some_and(|percent| percent <= 5)
        && activity
            .background_processes
            .is_some_and(|count| count == 0 || policy.allow_background)
        && activity
            .network_may_be_active
            .is_some_and(|active| !active || policy.allow_connections)
}

fn snapshot_digests(root: &Path) -> io::Result<[String; 2]> {
    use sha2::{Digest, Sha256};
    let hash = |name| -> io::Result<String> {
        let mut file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(root.join(name))?;
        let mut digest = Sha256::new();
        io::copy(&mut file, &mut digest)?;
        Ok(format!("{:x}", digest.finalize()))
    };
    Ok([hash(SLEEP_MEMORY)?, hash(SLEEP_VMSTATE)?])
}

fn usable_snapshot(vm: &Machine, journal: &Journal, compatibility: &Compatibility) -> bool {
    journal.phase == Phase::Asleep
        && &journal.compatibility == compatibility
        && [
            (SLEEP_MEMORY, journal.memory_bytes),
            (SLEEP_VMSTATE, journal.state_bytes),
        ]
        .into_iter()
        .all(|(name, bytes)| {
            bytes > 0
                && fs::symlink_metadata(vm.root().join(name)).is_ok_and(|stat| {
                    stat.is_file()
                        && stat.uid() == vm.uid()
                        && stat.gid() == vm.uid()
                        && stat.mode() & 0o777 == 0o600
                        && stat.len() == bytes
                })
        })
}

impl Firecracker {
    pub(super) fn resume_interrupted_sleeps(&self) -> Result<(), VmmError> {
        let machines = self
            .machines()?
            .iter()
            .map(|(id, vm)| (*id, Arc::clone(vm)))
            .collect::<Vec<_>>();
        for (id, vm) in machines {
            let Some(mut journal) = read_journal(&vm.directory).map_err(driver_error)? else {
                continue;
            };
            if journal.phase != Phase::AbortingCapture {
                continue;
            }
            if vm.reattached_paused.load(Ordering::Acquire) {
                self.resume(id)?;
            }
            journal.phase = Phase::Awake;
            journal.save(&vm.directory).map_err(driver_error)?;
        }
        Ok(())
    }

    pub fn set_sleep_options(&mut self, enabled: bool, reserve_slots: u32) {
        self.sleep_enabled = enabled;
        self.wake_reserve_slots = reserve_slots.min(self.limits.max_sandboxes.get());
    }

    fn sleep_compatibility(&self, vm: &Machine) -> io::Result<Compatibility> {
        Ok(Compatibility {
            boot_id: self.boot_id,
            host_kernel: fs::read_to_string("/proc/sys/kernel/osrelease")?
                .trim()
                .into(),
            vmm: self.metadata.clone(),
            executable: FileStamp::read(Path::new("/proc/self/exe"))?,
            firecracker: FileStamp::read(&self.binary)?,
            guest_kernel: FileStamp::read(&vm.root().join(KERNEL))?,
        })
    }

    pub(super) fn power(&self, id: Uuid) -> Result<SandboxPower, VmmError> {
        let vm = self.machine(id)?;
        let journal = read_journal(&vm.directory).map_err(driver_error)?;
        Ok(SandboxPower {
            generation: 1,
            boot: journal.as_ref().map_or(1, |journal| journal.boot),
            power: vm.sleep_state().unwrap_or(SleepState::Awake),
            pause_ms: journal.as_ref().map_or(0, |journal| journal.pause_ms),
            snapshot_bytes: journal
                .as_ref()
                .filter(|_| vm.releases_compute())
                .map_or(0, |journal| journal.memory_bytes + journal.state_bytes),
            waiting_for_boot_confirmation: journal.is_some_and(|journal| {
                vm.sleep_state().is_some() && journal.compatibility.boot_id != self.boot_id
            }),
        })
    }

    fn check_sleep_enabled(&self, vm: &Machine) -> Result<(), VmmError> {
        if !self.sleep_enabled
            || !cfg!(target_arch = "x86_64")
            || vm.record.config.image.agent_protocol < pp_guest::SLEEP_PROTOCOL
        {
            return Err(VmmError::SleepUnavailable);
        }
        Ok(())
    }

    fn check_sleep_upgrade(&self, id: Uuid) -> Result<(), VmmError> {
        self.require_resource_admission(id)?;
        if !self.refill_allowed() {
            return Err(VmmError::InvalidState {
                id,
                operation: "sleep or wake during a runtime upgrade",
            });
        }
        Ok(())
    }

    pub(super) fn get_sleep_activity(&self, id: Uuid) -> Result<SandboxActivity, VmmError> {
        let vm = self.machine(id)?;
        self.check_sleep_enabled(&vm)?;
        let count = vm.guest_operations.load(Ordering::Acquire);
        let lifecycle = vm.lifecycle.try_lock();
        let changing_state = lifecycle.is_err() || vm.sleep_state().is_some();
        let mut result = if count == 0 && !changing_state {
            vm.sleep_probe(false).unwrap_or(SandboxActivity {
                guest_operations: 0,
                background_processes: None,
                network_may_be_active: None,
                vmgenid: false,
                cpu_busy_percent: None,
                changing_state,
            })
        } else {
            SandboxActivity {
                guest_operations: 0,
                background_processes: None,
                network_may_be_active: None,
                vmgenid: false,
                cpu_busy_percent: None,
                changing_state,
            }
        };
        let count = vm.guest_operations.load(Ordering::Acquire).max(count);
        result.guest_operations = if count == BLOCK_GUESTS { 0 } else { count };
        Ok(result)
    }

    fn reserve_sleep_disk(&self, vm: &Machine) -> Result<SnapshotSpace, VmmError> {
        let mib = u64::from(vm.record.config.resources.memory_mb.get()) + STATE_BUDGET_MIB;
        let machines = self.machines()?;
        self.check_disk(&machines, mib)?;
        self.snapshot_disk_mib.fetch_add(mib, Ordering::AcqRel);
        Ok(SnapshotSpace {
            reserved: Arc::clone(&self.snapshot_disk_mib),
            mib,
        })
    }

    pub(super) fn park(&self, id: Uuid, policy: pp_profile::SleepPolicy) -> Result<(), VmmError> {
        let vm = self.machine(id)?;
        self.check_sleep_enabled(&vm)?;
        self.check_sleep_upgrade(id)?;
        let _lifecycle = vm.lifecycle.try_lock().map_err(|_| VmmError::SleepBusy)?;
        if vm.sleep_state() == Some(SleepState::Asleep) {
            return Ok(());
        }
        if vm.sleep_state().is_some()
            || vm.internal.load(Ordering::Acquire)
            || vm.clone_pending.load(Ordering::Acquire)
            || vm.removing.load(Ordering::Acquire)
            || vm.lease_expired.load(Ordering::Acquire)
            || !vm.alive().map_err(driver_error)?
            || vm
                .state(CreateCheck::default(), Duration::from_secs(3))
                .map_err(driver_error)?
                != "Running"
        {
            return Err(VmmError::InvalidState {
                id,
                operation: "sleep",
            });
        }
        vm.guest_operations
            .compare_exchange(0, BLOCK_GUESTS, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| VmmError::SleepBusy)?;
        vm.sleep_demand.store(CAPTURING, Ordering::Release);
        vm.set_sleep_state(Some(SleepState::Sleeping));
        let result = self.park_quiesced(id, &vm, policy);
        vm.sleep_demand.store(0, Ordering::Release);
        if vm.sleep_state() == Some(SleepState::Sleeping)
            && read_journal(&vm.directory)
                .map_err(driver_error)?
                .is_none_or(|journal| journal.phase == Phase::Awake)
        {
            vm.set_sleep_state(None);
        }
        if vm.sleep_state().is_none() {
            vm.guest_operations.store(0, Ordering::Release);
        }
        result
    }

    fn park_quiesced(
        &self,
        id: Uuid,
        vm: &Machine,
        policy: pp_profile::SleepPolicy,
    ) -> Result<(), VmmError> {
        let activity = vm.sleep_probe(false).map_err(driver_error)?;
        if !policy.enabled || !idle_for_sleep(&activity, policy) {
            return Err(VmmError::SleepBusy);
        }
        let _disk = self.reserve_sleep_disk(vm)?;
        let compatibility = self.sleep_compatibility(vm).map_err(driver_error)?;
        let lease =
            self.leases
                .sleep_window(id)
                .map_err(driver_error)?
                .map(|(lease, window, boot_ms)| SleepLease {
                    lease,
                    window,
                    boot_ms,
                });
        if vm.hosted.load(Ordering::Acquire) != lease.is_some()
            || lease.is_some_and(|lease| lease.due(self.boot_id, self.boot_id))
        {
            return Err(VmmError::InvalidState {
                id,
                operation: "sleep without a current lease",
            });
        }
        let previous = read_journal(&vm.directory).map_err(driver_error)?;
        let boot = previous.as_ref().map_or(1, |journal| journal.boot);
        let mapped_mib = previous
            .as_ref()
            .map_or(0, |journal| journal.mapped_mib.max(journal.storage_mib()));
        let now = crate::unix_millis()?;
        let mut journal = Journal {
            id,
            phase: Phase::Capturing,
            compatibility,
            memory_bytes: 0,
            pause_ms: 0,
            mapped_mib,
            state_bytes: 0,
            boot,
            asleep_until_ms: now.saturating_add(u64::from(policy.max_sleep_seconds.get()) * 1000),
            digests: None,
            lease,
        };
        journal.save(&vm.directory).map_err(driver_error)?;
        let mut paused_since = None;
        let capture = (|| {
            // Check again after guest sync, immediately before stopping vCPUs.
            let flushed = vm.sleep_probe(true).map_err(driver_error)?;
            if !idle_for_sleep(&flushed, policy) {
                return Err(VmmError::SleepBusy);
            }
            paused_since = Some(Instant::now());
            vm.checkpoint_api(CheckpointCall::Pause, CreateCheck::default())
                .map_err(driver_error)?;
            #[cfg(test)]
            checkpoint_test_fault("paused");
            discard_files(vm.root()).map_err(driver_error)?;
            (journal.memory_bytes, journal.state_bytes) =
                vm.save_sleep_files().map_err(driver_error)?;
            journal.digests = Some(snapshot_digests(vm.root()).map_err(driver_error)?);
            self.check_sleep_upgrade(id)?;
            if vm.lease_expired.load(Ordering::Acquire) {
                return Err(VmmError::InvalidState {
                    id,
                    operation: "sleep after lease expiry",
                });
            }
            vm.sleep_demand
                .compare_exchange(CAPTURING, COMMITTING, Ordering::AcqRel, Ordering::Acquire)
                .map_err(|_| VmmError::SleepBusy)?;
            Ok(())
        })();
        if let Err(error) = capture {
            let rollback = (|| -> io::Result<()> {
                discard_files(vm.root())?;
                if vm.state(CreateCheck::default(), Duration::from_secs(3))? == "Paused" {
                    vm.checkpoint_api(CheckpointCall::AbortCapture, CreateCheck::default())?;
                }
                journal.phase = Phase::Awake;
                journal.memory_bytes = 0;
                journal.state_bytes = 0;
                journal.save(&vm.directory)
            })();
            if rollback.is_ok() {
                vm.set_sleep_state(None);
            } else {
                self.fail_sleep(vm, &mut journal).map_err(driver_error)?;
            }
            return Err(error);
        }
        // Commit the complete, synced checkpoint before terminating its source.
        journal.phase = Phase::Asleep;
        journal.pause_ms = paused_since
            .expect("complete capture paused the VM")
            .elapsed()
            .as_millis() as u64;
        if let Err(error) = journal.save(&vm.directory) {
            self.fail_sleep(vm, &mut journal).map_err(driver_error)?;
            return Err(driver_error(error));
        }
        #[cfg(test)]
        checkpoint_test_fault("saved");
        vm.reserved_disk_mib.store(
            disk_mib(&vm.record.config.resources) + journal.storage_mib(),
            Ordering::Release,
        );
        #[cfg(test)]
        if HOLD_SAVED_SOURCE.with(std::cell::Cell::get) {
            return Err(VmmError::Driver("injected sleep teardown failure".into()));
        }
        self.release_sleep_compute(vm).map_err(driver_error)?;
        self.leases.remove(id);
        vm.set_sleep_state(Some(SleepState::Asleep));
        Ok(())
    }

    fn release_sleep_compute(&self, vm: &Machine) -> io::Result<()> {
        vm.terminate()?;
        if vm.network_started.load(Ordering::Acquire) {
            vm.record.network.remove(&self.host_network)?;
            vm.network_started.store(false, Ordering::Release);
        }
        vm.network_prepared.store(false, Ordering::Release);
        Ok(())
    }

    fn fail_sleep(&self, vm: &Machine, journal: &mut Journal) -> io::Result<()> {
        self.release_sleep_compute(vm)?;
        self.leases.remove(journal.id);
        discard_files(vm.root())?;
        journal.phase = Phase::Failed;
        journal.memory_bytes = 0;
        journal.state_bytes = 0;
        journal.save(&vm.directory)?;
        vm.reserved_disk_mib
            .store(disk_mib(&vm.record.config.resources), Ordering::Release);
        vm.set_sleep_state(Some(SleepState::Failed));
        Ok(())
    }

    pub(super) fn unpark(&self, id: Uuid, allow_memory_loss: bool) -> Result<bool, VmmError> {
        let vm = self.machine(id)?;
        self.check_sleep_upgrade(id)?;
        vm.signal_sleep_demand();
        let lifecycle = vm.lifecycle.try_lock().map_err(|_| VmmError::SleepBusy)?;
        if vm.sleep_state().is_none() && vm.alive().map_err(driver_error)? {
            return Ok(read_journal(&vm.directory)
                .map_err(driver_error)?
                .is_some_and(|journal| {
                    journal.phase == Phase::Awake && journal.memory_bytes != 0
                }));
        }
        if !vm.releases_compute()
            || vm.removing.load(Ordering::Acquire)
            || vm.alive().map_err(driver_error)?
        {
            return Err(VmmError::InvalidState {
                id,
                operation: "wake",
            });
        }
        let mut journal = read_journal(&vm.directory)
            .map_err(driver_error)?
            .ok_or_else(|| VmmError::Driver("missing sleep journal".into()))?;
        if journal.id != id {
            return Err(VmmError::Driver(
                "sleep journal belongs to a different sandbox".into(),
            ));
        }
        if journal
            .lease
            .is_some_and(|lease| lease.due(self.boot_id, journal.compatibility.boot_id))
        {
            return Err(VmmError::NotFound(id));
        }
        if journal.compatibility.boot_id != self.boot_id {
            return Err(VmmError::BootConfirmationRequired);
        }
        let compatibility = self.sleep_compatibility(&vm).map_err(driver_error)?;
        let memory_restored = crate::unix_millis()? < journal.asleep_until_ms
            && usable_snapshot(&vm, &journal, &compatibility)
            && snapshot_digests(vm.root()).ok() == journal.digests
            && journal.digests.is_some();
        if !memory_restored && !allow_memory_loss {
            return Err(VmmError::WakeMemoryLossRequired);
        }
        self.reserve_wake(&vm)?;
        let prior = vm.sleep_state_before_wake(&journal);
        journal.phase = if memory_restored {
            Phase::Loading
        } else {
            Phase::Waking
        };
        // A crash during load can return to Asleep after killing the paused loader.
        // A cold start or resume requires the durable consumed marker first.
        if let Err(error) = journal.save(&vm.directory) {
            vm.set_sleep_state(prior);
            return Err(driver_error(error));
        }
        let check = CreateCheck::default().for_sandbox(id);
        let mut wake_unconfirmed = false;
        let result = (|| -> io::Result<()> {
            self.check_sleep_upgrade(id).map_err(io::Error::other)?;
            vm.record_disk_rate_limit(self.launch_disk_rate_limit(id, &vm.record.config)?)?;
            self.spawn_in_jail(&vm, check)?;
            // Establish the production firewall and its capacity claim before
            // loading memory. Keep external traffic blocked until guest Wake.
            vm.record
                .network
                .set_host_link_up(&self.host_network, false)?;
            if let Some(lease) = journal.lease {
                retained::update_waking_lease(
                    &vm.directory,
                    self.boot_id,
                    lease.lease,
                    lease.boot_ms,
                )?;
                if !self.leases.install(id, &vm, lease.window, lease.lease)? {
                    return Err(io::Error::other("lease expired while waking"));
                }
            }
            if memory_restored {
                vm.checkpoint_api(CheckpointCall::LoadPaused, check)?;
                #[cfg(test)]
                checkpoint_test_fault("loaded");
                vm.update_disk_rate_limit(vm.disk_rate_limit()?, true, check)?;
                vm.update_internet_rate_limit(self.logical_cpus, check)?;
                journal.phase = Phase::Waking;
                journal.save(&vm.directory)?;
                #[cfg(test)]
                checkpoint_test_fault("consumed_names_present");
                discard_files(vm.root())?;
                #[cfg(test)]
                checkpoint_test_fault("consumed");
                wake_unconfirmed = true;
                vm.checkpoint_api(CheckpointCall::ResumeConsumed, check)?;
                #[cfg(test)]
                checkpoint_test_fault("resumed");
                vm.wait_guest(None, check)?;
                let mut seed = [0; 32];
                File::open("/dev/urandom")?.read_exact(&mut seed)?;
                if !matches!(
                    vm.guest(
                        Request::Wake {
                            unix_ns: unix_time_ns()?,
                            seed
                        },
                        Duration::from_secs(3),
                        None
                    )?,
                    Reply::WakeReady
                ) {
                    return Err(io::Error::other(
                        "guest wake clock or entropy initialization failed",
                    ));
                }
                #[cfg(test)]
                if DROP_WAKE_ACK.with(std::cell::Cell::get) {
                    return Err(io::Error::other("injected lost guest Wake confirmation"));
                }
                wake_unconfirmed = false;
            } else {
                discard_files(vm.root())?;
                journal.memory_bytes = 0;
                journal.state_bytes = 0;
                journal.boot = journal
                    .boot
                    .checked_add(1)
                    .ok_or(io::ErrorKind::InvalidData)?;
                journal.save(&vm.directory)?;
                vm.configure_cold_boot(false, self.logical_cpus, check)?;
                vm.checkpoint_api(CheckpointCall::BootDisk, check)?;
                vm.finish_boot(None, check)?;
            }
            if vm.lease_expired.load(Ordering::Acquire) || !vm.alive()? {
                return Err(io::Error::other("VM exited during wake"));
            }
            vm.record
                .network
                .set_host_link_up(&self.host_network, true)?;
            journal.mapped_mib = journal.storage_mib();
            journal.phase = Phase::Awake;
            journal.save(&vm.directory)
        })();
        if let Err(error) = result {
            if journal.phase == Phase::Loading {
                self.release_sleep_compute(&vm).map_err(driver_error)?;
                self.leases.remove(id);
                journal.phase = Phase::Asleep;
                journal.save(&vm.directory).map_err(driver_error)?;
                vm.set_sleep_state(Some(SleepState::Asleep));
            } else {
                self.fail_sleep(&vm, &mut journal).map_err(driver_error)?;
            }
            if wake_unconfirmed {
                if allow_memory_loss {
                    drop(lifecycle);
                    return self.unpark(id, true);
                }
                return Err(VmmError::WakeMemoryLossRequired);
            }
            return Err(driver_error(error));
        }
        vm.reserved_disk_mib.store(
            disk_mib(&vm.record.config.resources) + journal.storage_mib(),
            Ordering::Release,
        );
        vm.set_sleep_state(None);
        vm.guest_operations.store(0, Ordering::Release);
        Ok(memory_restored)
    }

    fn reserve_wake(&self, vm: &Machine) -> Result<(), VmmError> {
        self.host_network
            .check_egress_capacity(&vm.record.config.egress)
            .map_err(driver_error)?;
        let mut memory = Memory::read(self.limits.oversubscription).map_err(driver_error)?;
        let machines = self.machines()?;
        let active = active_sandboxes(&machines);
        check_capacity(
            "sandbox slots",
            u64::from(self.limits.max_sandboxes.get()).saturating_sub(active),
            active,
            1,
        )?;
        if self.limits.oversubscription.memory > 1 {
            memory.refresh_swap().map_err(driver_error)?;
        }
        let config = &vm.record.config;
        let (usage, numa_usage) =
            commitments(&self.numa, machines.values().map(Arc::as_ref), config);
        let numa_node = self
            .placement()
            .select(&memory, &usage, &numa_usage, config, || {
                self.numa.sample(&memory)
            })?;
        if numa_node != vm.record.numa_node
            || memory.swap_mib(self.limits.oversubscription, config) != vm.record.swap_mib
        {
            return Err(VmmError::HostCapacity {
                resource: "original VM placement",
                limit: 0,
                current: 0,
            });
        }
        self.check_active_fds(&machines)?;
        vm.set_sleep_state(Some(SleepState::Waking));
        Ok(())
    }

    pub(super) fn load_sleepers(
        &self,
        sleepers: Vec<(MachineRecord, Journal)>,
    ) -> Result<(), VmmError> {
        for (record, journal) in sleepers {
            let directory = self.instances().join(record.id.to_string());
            let reserved = disk_mib(&record.config.resources) + journal.storage_mib();
            let updated = record.disk_rate_limit;
            let warm_profile = record.warm_profile.clone();
            let vm = Arc::new(Machine {
                directory,
                record,
                process: Mutex::new(None),
                lifecycle: Mutex::new(()),
                guest_operations: AtomicUsize::new(BLOCK_GUESTS),
                sleep_phase: std::sync::atomic::AtomicU8::new(0),
                sleep_demand: std::sync::atomic::AtomicU8::new(0),
                reserved_disk_mib: AtomicU64::new(reserved),
                retain_disk: AtomicBool::new(journal.lease.is_some()),
                hosted: AtomicBool::new(journal.lease.is_some()),
                lease_expired: AtomicBool::new(false),
                network_started: AtomicBool::new(false),
                network_prepared: AtomicBool::new(false),
                internal: AtomicBool::new(false),
                removing: AtomicBool::new(false),
                exited: AtomicBool::new(false),
                backup_resume_failed: AtomicBool::new(false),
                reattached_paused: AtomicBool::new(false),
                clone_pending: AtomicBool::new(false),
                spawned: AtomicBool::new(true),
                warm_profile,
                recovered_internal: false,
                recovered_internal_paused: false,
                updated_disk_rate_limit: Mutex::new(updated),
            });
            vm.set_sleep_state(vm.sleep_state_before_wake(&journal));
            self.machines()?.insert(journal.id, vm);
        }
        Ok(())
    }

    pub(super) fn renew_sleeping_lease(
        &self,
        vm: &Machine,
        lease: VmLease,
    ) -> Result<bool, VmmError> {
        let Some(mut journal) = read_journal(&vm.directory).map_err(driver_error)? else {
            return Ok(false);
        };
        let Some(current) = journal.lease else {
            return Ok(false);
        };
        let captured_boot = journal.compatibility.boot_id;
        if self.boot_id != captured_boot || current.due(self.boot_id, captured_boot) {
            return Ok(false);
        }
        if lease == current.lease {
            return Ok(true);
        }
        let Some(boot_ms) = current.window.deadline(lease) else {
            return Ok(false);
        };
        let proposal = SleepLease {
            lease,
            boot_ms,
            ..current
        };
        if lease.revision <= current.lease.revision || proposal.due(self.boot_id, captured_boot) {
            return Ok(false);
        }
        journal.lease = Some(proposal);
        journal.save(&vm.directory).map_err(driver_error)?;
        Ok(true)
    }

    pub(super) fn checks_sleep_expiry(&self) -> bool {
        self.sleep_enabled
            || self
                .machines()
                .is_ok_and(|machines| machines.values().any(|vm| vm.sleep_state().is_some()))
    }

    pub(super) fn expire_sleep(&self, vm: &Arc<Machine>) -> Result<bool, VmmError> {
        let Ok(_guard) = vm.lifecycle.try_lock() else {
            return Ok(true);
        };
        if vm.removing.load(Ordering::Acquire) || vm.sleep_state().is_none() {
            return Ok(false);
        }
        let Some(mut journal) = read_journal(&vm.directory).map_err(driver_error)? else {
            return Err(VmmError::Driver(
                "transitional VM has no sleep journal".into(),
            ));
        };
        if !vm.releases_compute() {
            self.release_sleep_compute(vm).map_err(driver_error)?;
            self.leases.remove(journal.id);
            match journal.phase {
                Phase::Asleep => vm.set_sleep_state(Some(SleepState::Asleep)),
                Phase::Loading => {
                    journal.phase = Phase::Asleep;
                    journal.save(&vm.directory).map_err(driver_error)?;
                    vm.set_sleep_state(Some(SleepState::Asleep));
                }
                _ => self.fail_sleep(vm, &mut journal).map_err(driver_error)?,
            }
        }
        if journal
            .lease
            .is_some_and(|lease| lease.due(self.boot_id, journal.compatibility.boot_id))
        {
            self.remove_locked(journal.id, vm, true)?;
        } else if journal.phase == Phase::Asleep && crate::unix_millis()? >= journal.asleep_until_ms
        {
            self.fail_sleep(vm, &mut journal).map_err(driver_error)?;
        }
        Ok(false)
    }
}

impl Machine {
    fn sleep_state_before_wake(&self, journal: &Journal) -> Option<SleepState> {
        Some(if journal.phase == Phase::Asleep {
            SleepState::Asleep
        } else {
            SleepState::Failed
        })
    }
}
