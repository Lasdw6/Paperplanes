//! Single-host, jailed Firecracker driver for Linux.

mod host;
mod network;
mod rootfs;
mod socket;
mod warm;

use self::{
    host::{
        CGROUP_PARENT, MIB, available_disk_mib, available_memory_mib, cgroup_limits,
        check_capacity, memory_mib,
    },
    network::{Network, NetworkSetups, output},
    socket::{GuestReady, api, guest},
    warm::WarmStarts,
};
use crate::{
    Capabilities, CreatePhase, MachineConfig, PreparedImage, SNAPSHOT_FORMAT_VERSION, Snapshot,
    SnapshotMetadata, Vmm, VmmError, record_exec_phase,
};
use pp_guest::{Reply, Request};
use pp_profile::{Guest, ReadinessCheck};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io,
    num::NonZeroUsize,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{
            ffi::OsStrExt,
            fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt, chown},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex, MutexGuard, TryLockError,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

const MAX_SLOTS: u16 = 4096;
const UID_BASE: u32 = 200_000;
const FIRECRACKER_VERSION: &str = "v1.14.1";
const KERNEL: &str = "vmlinux";
const MEMORY: &str = "memory";
const VM_STATE: &str = "vmstate";

pub struct Firecracker {
    assets: PathBuf,
    jailer: PathBuf,
    binary: PathBuf,
    jails: PathBuf,
    snapshots: PathBuf,
    warm: WarmStarts,
    machines: Mutex<HashMap<Uuid, Arc<Machine>>>,
    snapshot_disk_mib: AtomicU64,
    network_setups: NetworkSetups,
    limits: HostLimits,
    metadata: SnapshotMetadata,
    _lock: File,
}

pub struct HostLimits {
    pub memory_reserve_mib: u64,
    pub disk_reserve_mib: u64,
    pub network_setup_concurrency: NonZeroUsize,
}

#[derive(Deserialize, Serialize)]
struct MachineRecord {
    id: Uuid,
    slot: u16,
    uid: u32,
    root: PathBuf,
    network: Network,
    config: MachineConfig,
}

struct Machine {
    directory: PathBuf,
    record: MachineRecord,
    process: Mutex<Option<Process>>,
    lifecycle: Mutex<()>,
    guest_operation: Mutex<()>,
    reserved_disk_mib: AtomicU64,
    network_started: AtomicBool,
    internal: AtomicBool,
}

struct SnapshotSpace<'a> {
    reserved: &'a AtomicU64,
    mib: u64,
}

impl Drop for SnapshotSpace<'_> {
    fn drop(&mut self) {
        self.reserved.fetch_sub(self.mib, Ordering::AcqRel);
    }
}

#[derive(Deserialize, Serialize)]
struct SnapshotRecord {
    snapshot: Snapshot,
    config: MachineConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rootfs_sha256: Option<String>,
}

#[derive(Clone, Copy)]
enum SnapshotFiles<'a> {
    Manual(&'a Path),
    Template(&'a Path),
}

impl<'a> SnapshotFiles<'a> {
    fn directory(self) -> &'a Path {
        match self {
            Self::Manual(path) | Self::Template(path) => path,
        }
    }
}

impl Firecracker {
    pub fn open(
        assets: &Path,
        state: &Path,
        sandbox_dir: &Path,
        database_dir: &Path,
        jailer: &Path,
        binary: &Path,
        limits: HostLimits,
    ) -> Result<Self, VmmError> {
        Self::initialize(
            assets,
            state,
            sandbox_dir,
            database_dir,
            jailer,
            binary,
            limits,
        )
        .map_err(driver_error)
    }

    fn initialize(
        assets: &Path,
        state: &Path,
        sandbox_dir: &Path,
        database_dir: &Path,
        jailer: &Path,
        binary: &Path,
        limits: HostLimits,
    ) -> io::Result<Self> {
        if !fs::metadata("/dev/kvm").is_ok_and(|meta| meta.file_type().is_char_device()) {
            return Err(io::Error::other(
                "/dev/kvm is required. Use an x86-64 Linux KVM host such as AWS metal or Hetzner dedicated.",
            ));
        }
        Network::host_forwarding()?;
        let assets = assets.canonicalize()?;
        let binary = binary.canonicalize()?;
        let jailer = jailer.canonicalize()?;
        let binary_name = binary
            .file_name()
            .ok_or_else(|| io::Error::other("invalid Firecracker path"))?;
        let version = String::from_utf8_lossy(&output(Command::new(&binary).arg("--version"))?)
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap_or_default()
            .to_owned();
        if version != FIRECRACKER_VERSION {
            return Err(io::Error::other(format!(
                "expected Firecracker {FIRECRACKER_VERSION}, found {version}"
            )));
        }
        let cpu_model = fs::read_to_string("/proc/cpuinfo")?
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(key, _)| key.trim() == "model name")
            .map(|(_, value)| value.trim().to_owned())
            .ok_or_else(|| io::Error::other("cannot determine host CPU model"))?;
        fs::create_dir_all(state)?;
        let state = state.canonicalize()?;
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700))?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(state.join("node.lock"))?;
        lock.try_lock().map_err(io::Error::other)?;
        let legacy_instances = state.join("jails").join(binary_name);
        if legacy_instances.exists() && fs::read_dir(legacy_instances)?.next().is_some() {
            return Err(io::Error::other(
                "remove active sandboxes with the previous runtime before upgrading",
            ));
        }
        let sandbox_dir = sandbox_dir.canonicalize()?;
        let disks = fs::metadata(&sandbox_dir)?;
        if disks.dev() == fs::metadata(database_dir)?.dev() {
            return Err(io::Error::other(
                "sandbox disks and SQLite require separate filesystems",
            ));
        }
        if disks.uid() != 0 || disks.mode() & 0o022 != 0 {
            return Err(io::Error::other(
                "the sandbox directory must be root-owned and writable only by root",
            ));
        }
        let jails = sandbox_dir.join("jails");
        let instances = jails.join(binary_name);
        let snapshots = sandbox_dir.join("snapshots");
        fs::create_dir_all(&instances)?;
        fs::create_dir_all(&snapshots)?;
        if instances
            .join(Uuid::nil().to_string())
            .join("root/run/guest.sock")
            .as_os_str()
            .as_bytes()
            .len()
            >= 108
        {
            return Err(io::Error::other(
                "node state path is too long for Firecracker Unix sockets",
            ));
        }

        host::prepare_cgroups()?;
        reconcile(&instances, &snapshots)?;
        let warm = WarmStarts::open(sandbox_dir.join("warm-snapshots"))?;
        Ok(Self {
            assets,
            jailer,
            binary,
            jails,
            snapshots,
            warm,
            machines: Mutex::new(HashMap::new()),
            snapshot_disk_mib: AtomicU64::new(0),
            network_setups: NetworkSetups::new(limits.network_setup_concurrency),
            limits,
            metadata: SnapshotMetadata {
                format_version: SNAPSHOT_FORMAT_VERSION.into(),
                vmm: "firecracker".into(),
                vmm_version: version,
                cpu_model,
            },
            _lock: lock,
        })
    }

    fn machines(&self) -> Result<MutexGuard<'_, HashMap<Uuid, Arc<Machine>>>, VmmError> {
        self.machines.lock().map_err(lock_error)
    }

    fn machine(&self, id: Uuid) -> Result<Arc<Machine>, VmmError> {
        self.machines()?
            .get(&id)
            .cloned()
            .ok_or(VmmError::NotFound(id))
    }

    fn allocate(
        &self,
        id: Uuid,
        config: &MachineConfig,
        snapshot: Option<SnapshotFiles<'_>>,
        internal: bool,
    ) -> Result<(), VmmError> {
        let admission = CreatePhase::begin(id, "host_admit");
        for check in &config.readiness {
            if !matches!(check, ReadinessCheck::GuestAgent { .. }) {
                return Err(VmmError::Driver(
                    "Firecracker currently supports guest-agent readiness".into(),
                ));
            }
        }
        let mut requested_disk = disk_mib(config);
        if let Some(SnapshotFiles::Manual(dir)) = snapshot {
            for name in [MEMORY, VM_STATE] {
                requested_disk += fs::metadata(dir.join(name))
                    .map_err(driver_error)?
                    .len()
                    .div_ceil(MIB);
            }
        }
        let mut machines = self.machines()?;
        if machines.contains_key(&id) {
            return Err(VmmError::AlreadyExists(id));
        }
        let slots: HashSet<_> = machines
            .values()
            .map(|machine| machine.record.slot)
            .collect();
        let slot = (0..MAX_SLOTS)
            .find(|slot| !slots.contains(slot))
            .ok_or_else(|| VmmError::Driver("Firecracker network slots exhausted".into()))?;
        let reserved_memory = machines
            .values()
            .map(|machine| memory_mib(&machine.record.config.resources))
            .sum();
        let memory = available_memory_mib(self.limits.memory_reserve_mib, reserved_memory)
            .map_err(driver_error)?;
        check_capacity(
            "memory",
            memory,
            reserved_memory,
            memory_mib(&config.resources),
        )?;
        self.check_disk(&machines, requested_disk)?;
        let directory = self
            .jails
            .join(self.binary.file_name().expect("validated binary name"))
            .join(id.to_string());
        let record = MachineRecord {
            id,
            slot,
            uid: UID_BASE + u32::from(slot),
            root: directory.join("root"),
            network: Network::new(id, slot),
            config: config.clone(),
        };
        fs::create_dir(&directory).map_err(driver_error)?;
        let machine = Arc::new(Machine {
            directory,
            record,
            process: Mutex::new(None),
            lifecycle: Mutex::new(()),
            guest_operation: Mutex::new(()),
            reserved_disk_mib: AtomicU64::new(requested_disk),
            network_started: AtomicBool::new(false),
            internal: AtomicBool::new(internal),
        });
        if let Err(error) = machine.save() {
            let _ = fs::remove_dir_all(&machine.directory);
            return Err(driver_error(error));
        }
        let lifecycle = machine.lifecycle.lock().map_err(lock_error)?;
        machines.insert(id, Arc::clone(&machine));
        drop(machines);
        drop(admission);
        let staging = CreatePhase::begin(id, "disk_stage");
        let result = machine.stage(snapshot);
        drop(staging);
        if let Ok(copy_on_write) = result {
            let promised = if copy_on_write { disk_mib(config) } else { 0 };
            machine.reserved_disk_mib.store(promised, Ordering::Release);
        }
        drop(lifecycle);
        match result {
            Ok(_) => Ok(()),
            Err(error) if error.raw_os_error() == Some(libc::ENOSPC) => {
                self.destroy(id)?;
                Err(VmmError::HostCapacity {
                    resource: "disk",
                    limit: 0,
                    current: 0,
                })
            }
            Err(error) => Err(self.failed_create(id, error)),
        }
    }

    fn check_disk(
        &self,
        machines: &HashMap<Uuid, Arc<Machine>>,
        requested: u64,
    ) -> Result<(), VmmError> {
        // Clones retain the full logical budget until deletion. statvfs also
        // sees any extents already written, so the admission bound is conservative.
        let reserved = self.snapshot_disk_mib.load(Ordering::Acquire)
            + machines
                .values()
                .map(|machine| machine.reserved_disk_mib.load(Ordering::Acquire))
                .sum::<u64>();
        let disk = available_disk_mib(&self.jails, self.limits.disk_reserve_mib, reserved)
            .map_err(driver_error)?;
        check_capacity("disk", disk, reserved, requested)
    }

    fn reserve_snapshot(&self, config: &MachineConfig) -> Result<SnapshotSpace<'_>, VmmError> {
        let mib = disk_mib(config) + u64::from(config.resources.memory_mb.get());
        let machines = self.machines()?;
        self.check_disk(&machines, mib)?;
        self.snapshot_disk_mib.fetch_add(mib, Ordering::AcqRel);
        Ok(SnapshotSpace {
            reserved: &self.snapshot_disk_mib,
            mib,
        })
    }

    fn failed_create(&self, id: Uuid, error: io::Error) -> VmmError {
        match self.delete(id) {
            Ok(()) => driver_error(error),
            Err(cleanup) => VmmError::Driver(format!("{error}; cleanup failed: {cleanup}")),
        }
    }

    fn remove_vm(&self, id: Uuid, stop: bool) -> Result<(), VmmError> {
        let machine = match self.machine(id) {
            Err(VmmError::NotFound(_)) if stop => return Ok(()),
            result => result?,
        };
        let _lifecycle = machine.lifecycle.lock().map_err(lock_error)?;
        if !self
            .machines()?
            .get(&id)
            .is_some_and(|current| Arc::ptr_eq(current, &machine))
        {
            return Ok(());
        }
        if stop {
            machine.terminate().map_err(driver_error)?;
        } else if machine.alive().map_err(driver_error)? {
            return Err(VmmError::InvalidState {
                id,
                operation: "destroy",
            });
        } else {
            host::remove_cgroup(machine.record.id).map_err(driver_error)?;
        }
        machine.record.network.remove().map_err(driver_error)?;
        fs::remove_dir_all(&machine.directory).map_err(driver_error)?;
        self.machines()?.remove(&id);
        Ok(())
    }

    fn spawn(&self, machine: &Machine) -> io::Result<()> {
        if !machine.root().is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "VM jail was removed",
            ));
        }
        if machine.alive()? {
            return Err(io::Error::other("Firecracker process is already running"));
        }
        let cgroup = CreatePhase::begin(machine.record.id, "cgroup");
        machine.terminate()?;
        let limits = cgroup_limits(&machine.record.config.resources);
        drop(cgroup);
        let network = &machine.record.network;
        {
            let waiting = CreatePhase::begin(machine.record.id, "netns_wait");
            let _slot = self.network_setups.acquire();
            drop(waiting);
            let _network = CreatePhase::begin(machine.record.id, "netns_tap_nft");
            if machine.network_started.swap(true, Ordering::Relaxed) {
                network.remove()?;
            }
            network.create(machine.uid(), &machine.record.config.egress)?;
        }
        let _spawn = CreatePhase::begin(machine.record.id, "jailer_spawn");
        let root = machine.root();
        unlink(&root.join("api.sock"))?;
        unlink(&root.join("run/guest.sock"))?;
        let uid = machine.uid().to_string();
        let mut command = Command::new(&self.jailer);
        command
            .args(["--id", &machine.record.id.to_string(), "--exec-file"])
            .arg(&self.binary)
            .args([
                "--uid",
                &uid,
                "--gid",
                &uid,
                "--cgroup-version",
                "2",
                "--parent-cgroup",
                CGROUP_PARENT,
            ]);
        for limit in limits {
            command.arg("--cgroup").arg(limit);
        }
        command
            .arg("--chroot-base-dir")
            .arg(&self.jails)
            .arg("--netns")
            .arg(network.path())
            .args(["--", "--api-sock", "/api.sock"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        let parent = std::process::id();
        // Until the jailer joins the VM cgroup, it must die with the node. The
        // jailer's privilege drop clears PDEATHSIG after joining the cgroup.
        unsafe {
            command.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::getppid() as u32 != parent {
                    return Err(io::Error::from_raw_os_error(libc::ESRCH));
                }
                Ok(())
            });
        }
        *machine.process.lock().map_err(lock_io_error)? = Some(Process::new(command.spawn()?)?);
        machine.wait_api()?;
        // The jailer initially gives Firecracker ownership to create its API socket.
        chown(root, Some(0), Some(0))?;
        fs::set_permissions(root, fs::Permissions::from_mode(0o711))
    }

    fn verify_snapshot(&self, dir: &Path, snapshot: &Snapshot) -> Result<SnapshotRecord, VmmError> {
        if snapshot.metadata != self.metadata {
            return Err(VmmError::IncompatibleSnapshot(snapshot.id));
        }
        let path = dir.join("snapshot.json");
        let record: SnapshotRecord = read_json(&path).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                VmmError::SnapshotNotFound(snapshot.id)
            } else {
                driver_error(error)
            }
        })?;
        if &record.snapshot != snapshot || record.rootfs_sha256 != record.config.image.rootfs_sha256
        {
            return Err(VmmError::IncompatibleSnapshot(snapshot.id));
        }
        if let Some(digest) = record.rootfs_sha256.as_deref() {
            rootfs::check_snapshot_base(dir, digest).map_err(driver_error)?;
        }
        Ok(record)
    }

    fn configure_warm_root(&self, mut config: MachineConfig) -> Result<MachineConfig, VmmError> {
        if config.image.agent_protocol >= 3 {
            let directory = self
                .jails
                .parent()
                .expect("jails directory has a parent")
                .join("base-images");
            let (image, digest) =
                rootfs::managed_base(Path::new(&config.image.image_ref), &directory)
                    .map_err(driver_error)?;
            config.image.image_ref = image.to_string_lossy().into_owned();
            config.image.rootfs_sha256 = Some(digest);
        }
        Ok(config)
    }

    pub fn prepare_warm_pools(&self, profiles: &[pp_profile::Profile]) {
        self.warm.prepare_pools(self, profiles);
    }
}

impl Vmm for Firecracker {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            pause: true,
            snapshots: true,
            vmm_version: self.metadata.vmm_version.clone(),
            cpu_model: self.metadata.cpu_model.clone(),
        }
    }

    fn prepare_image(&self, guest: &Guest) -> Result<PreparedImage, VmmError> {
        let image = resolve_asset(&self.assets, &guest.image_ref, "ext4").map_err(driver_error)?;
        let kernel =
            resolve_asset(&self.assets, &guest.kernel_ref, "vmlinux").map_err(driver_error)?;
        let agent_protocol = match fs::read_to_string(image.with_extension("pp-guest")) {
            Ok(version) => version.trim().parse::<u32>().map_err(|_| {
                VmmError::Driver("invalid guest protocol version in image metadata".into())
            })?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
            Err(error) => return Err(driver_error(error)),
        };
        Ok(PreparedImage {
            image_ref: image.to_string_lossy().into_owned(),
            kernel_ref: kernel.to_string_lossy().into_owned(),
            kernel_args: guest.kernel_args.clone(),
            agent_protocol,
            rootfs_sha256: None,
        })
    }

    fn create(&self, id: Uuid, config: &MachineConfig) -> Result<(), VmmError> {
        self.allocate(id, config, None, false)
    }

    fn start(&self, id: Uuid) -> Result<(), VmmError> {
        let machine = self.machine(id)?;
        let ready = {
            let _lifecycle = machine.lifecycle.lock().map_err(lock_error)?;
            self.spawn(&machine).map_err(driver_error)?;
            let ready = (machine.record.config.image.agent_protocol >= 1)
                .then(|| GuestReady::bind(&machine.root().join("run"), machine.uid()))
                .transpose()
                .map_err(driver_error)?;
            let _boot = CreatePhase::begin(id, "firecracker_boot");
            machine.cold_boot(ready.is_some()).map_err(driver_error)?;
            ready
        };
        let _guest_ready = CreatePhase::begin(id, "guest_ready");
        machine
            .wait_guest(ready)
            .and_then(|()| machine.sync_clock())
            .map_err(driver_error)
    }

    fn start_warm(&self, id: Uuid, profile: &str, config: &MachineConfig) -> Result<(), VmmError> {
        self.warm.launch(self, id, profile, config)
    }

    fn pause(&self, id: Uuid) -> Result<(), VmmError> {
        let machine = self.machine(id)?;
        let _lifecycle = machine.lifecycle.lock().map_err(lock_error)?;
        machine
            .api("PATCH", "/vm", json!({"state":"Paused"}))
            .map(|_| ())
            .map_err(driver_error)
    }

    fn resume(&self, id: Uuid) -> Result<(), VmmError> {
        let machine = self.machine(id)?;
        {
            let _lifecycle = machine.lifecycle.lock().map_err(lock_error)?;
            machine
                .api("PATCH", "/vm", json!({"state":"Resumed"}))
                .map_err(driver_error)?;
        }
        if let Err(error) = machine.wait_guest(None).and_then(|()| machine.sync_clock()) {
            if let Err(rollback) = machine.api("PATCH", "/vm", json!({"state":"Paused"})) {
                return Err(VmmError::Driver(format!(
                    "{error}; pause rollback failed: {rollback}"
                )));
            }
            return Err(driver_error(error));
        }
        Ok(())
    }

    fn snapshot(&self, id: Uuid) -> Result<Snapshot, VmmError> {
        self.capture_snapshot(id, &self.snapshots)
    }

    fn restore(&self, id: Uuid, snapshot: &Snapshot) -> Result<(), VmmError> {
        let dir = self.snapshots.join(snapshot.id.to_string());
        let record = self.verify_snapshot(&dir, snapshot)?;
        self.restore_at(id, &record.config, SnapshotFiles::Manual(&dir), false)
    }

    fn stop(&self, id: Uuid) -> Result<(), VmmError> {
        let machine = self.machine(id)?;
        let _lifecycle = machine.lifecycle.lock().map_err(lock_error)?;
        machine.terminate().map_err(driver_error)
    }

    fn destroy(&self, id: Uuid) -> Result<(), VmmError> {
        self.remove_vm(id, false)
    }

    fn delete(&self, id: Uuid) -> Result<(), VmmError> {
        self.remove_vm(id, true)
    }

    fn inventory(&self) -> Result<Vec<Uuid>, VmmError> {
        Ok(self
            .machines()?
            .iter()
            .filter_map(|(id, vm)| (!vm.internal.load(Ordering::Acquire)).then_some(*id))
            .collect())
    }

    fn guest(&self, id: Uuid, request: Request) -> Result<Reply, VmmError> {
        let machine = self.machine(id)?;
        let _active = match machine.guest_operation.try_lock() {
            Ok(active) => active,
            Err(TryLockError::WouldBlock) => return Err(VmmError::GuestBusy),
            Err(TryLockError::Poisoned(error)) => return Err(lock_error(error)),
        };
        let timeout = match &request {
            Request::Exec(request) => {
                Duration::from_millis(pp_guest::exec_timeout(request).into())
                    + Duration::from_secs(5)
            }
            _ => Duration::from_secs(5),
        };
        let exec = matches!(&request, Request::Exec(_));
        let reply = machine
            .guest(request, timeout, exec.then_some(id))
            .map_err(driver_error)?;
        if let Reply::Exec(response) = &reply
            && let Some(timings) = &response.timings
        {
            for (phase, elapsed) in [
                ("exec_received", timings.receive_us),
                ("exec_spawned", timings.spawn_us),
                ("exec_exited", timings.run_us),
            ] {
                record_exec_phase(id, phase, Duration::from_micros(elapsed));
            }
            if let Some(read_bytes) = timings.read_bytes {
                tracing::info!(
                    target: "pp_exec", sandbox = %id, read_bytes,
                    "sandbox exec guest disk"
                );
            }
        }
        Ok(reply)
    }
}

impl Firecracker {
    fn capture_snapshot(&self, id: Uuid, directory: &Path) -> Result<Snapshot, VmmError> {
        let machine = self.machine(id)?;
        let _lifecycle = machine.lifecycle.lock().map_err(lock_error)?;
        if machine.state().map_err(driver_error)? != "Paused" {
            return Err(VmmError::InvalidState {
                id,
                operation: "snapshot",
            });
        }
        let _space = self.reserve_snapshot(&machine.record.config)?;
        let snapshot = Snapshot {
            id: Uuid::new_v4(),
            metadata: self.metadata.clone(),
        };
        let dir = directory.join(snapshot.id.to_string());
        fs::create_dir(&dir).map_err(driver_error)?;
        let result = machine.make_snapshot(&dir).and_then(|()| {
            write_json(
                &dir.join("snapshot.json"),
                &SnapshotRecord {
                    snapshot: snapshot.clone(),
                    config: machine.record.config.clone(),
                    rootfs_sha256: machine.record.config.image.rootfs_sha256.clone(),
                },
            )
        });
        if let Err(error) = result {
            let _ = fs::remove_dir_all(&dir);
            return Err(driver_error(error));
        }
        Ok(snapshot)
    }

    fn restore_at(
        &self,
        id: Uuid,
        config: &MachineConfig,
        files: SnapshotFiles<'_>,
        internal: bool,
    ) -> Result<(), VmmError> {
        self.allocate(id, config, Some(files), internal)?;
        let machine = self.machine(id)?;
        let result = (|| -> io::Result<()> {
            let _lifecycle = machine.lifecycle.lock().map_err(lock_io_error)?;
            self.spawn(&machine)?;
            let _restore = CreatePhase::begin(id, "snapshot_load");
            machine.api(
                "PUT",
                "/snapshot/load",
                json!({
                    "snapshot_path": "/vmstate",
                    "mem_backend": {"backend_type": "File", "backend_path": "/memory"},
                    "resume_vm": false,
                }),
            )?;
            Ok(())
        })();
        if let Err(error) = result {
            return Err(self.failed_create(id, error));
        }
        Ok(())
    }
}

impl Machine {
    fn uid(&self) -> u32 {
        self.record.uid
    }

    fn root(&self) -> &Path {
        &self.record.root
    }

    fn save(&self) -> io::Result<()> {
        write_json(&self.directory.join("vm.json"), &self.record)?;
        File::open(self.directory.parent().expect("VM directory has a parent"))?.sync_all()
    }

    fn alive(&self) -> io::Result<bool> {
        Ok(self
            .process
            .lock()
            .map_err(lock_io_error)?
            .as_ref()
            .is_some_and(Process::alive))
    }

    fn terminate(&self) -> io::Result<()> {
        let mut process = self.process.lock().map_err(lock_io_error)?;
        if let Some(child) = process.as_mut() {
            child.terminate()?;
            *process = None;
        }
        host::remove_cgroup(self.record.id)
    }

    fn stage(&self, snapshot: Option<SnapshotFiles<'_>>) -> io::Result<bool> {
        let root = self.root();
        fs::create_dir_all(root.join("run"))?;
        chown(root.join("run"), Some(self.uid()), Some(self.uid()))?;
        fs::set_permissions(root.join("run"), fs::Permissions::from_mode(0o700))?;
        let cloned = rootfs::stage(
            root,
            &self.record.config,
            snapshot.map(SnapshotFiles::directory),
            self.uid(),
        )?;
        clone_file(
            Path::new(&self.record.config.image.kernel_ref),
            &root.join(KERNEL),
        )?;
        fs::set_permissions(root.join(KERNEL), fs::Permissions::from_mode(0o444))?;
        if let Some(files) = snapshot {
            for name in [MEMORY, VM_STATE] {
                let source = files.directory().join(name);
                let destination = root.join(name);
                match files {
                    SnapshotFiles::Manual(_) => {
                        clone_file(&source, &destination)?;
                        fs::set_permissions(&destination, fs::Permissions::from_mode(0o444))?;
                    }
                    // Private mappings share clean pages from the root-owned inode.
                    SnapshotFiles::Template(_) => fs::hard_link(source, destination)?,
                }
            }
        }
        Ok(cloned)
    }

    fn api(
        &self,
        method: &str,
        path: &str,
        body: serde_json::Value,
    ) -> io::Result<serde_json::Value> {
        api(
            &self.root().join("api.sock"),
            self.uid(),
            method,
            path,
            body,
        )
    }

    fn state(&self) -> io::Result<String> {
        self.api("GET", "/", serde_json::Value::Null)?["state"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| io::Error::other("Firecracker did not report its VM state"))
    }

    fn wait_api(&self) -> io::Result<()> {
        retry(Duration::from_secs(3), |_| {
            if !self.alive()? {
                return Err(io::Error::other(
                    "Firecracker exited before its API became ready",
                ));
            }
            self.state().map(drop)
        })
    }

    fn cold_boot(&self, notify_ready: bool) -> io::Result<()> {
        let config = &self.record.config;
        let digest = config.image.rootfs_sha256.as_deref();
        let access = if digest.is_some() { "ro" } else { "rw" };
        let mut boot_args = vec![
            format!(
                "console=ttyS0 reboot=k panic=1 pci=off root=/dev/vda {access} init=/sbin/pp-guest devtmpfs.mount=1"
            ),
            Network::boot_arg(),
            format!("PP_SHM_MB={}", config.resources.shm_mb),
        ];
        boot_args.extend(config.image.kernel_args.iter().cloned());
        if notify_ready {
            boot_args.push("PP_NOTIFY_READY=1".into());
        }
        if digest.is_some() {
            boot_args.push("PP_SHARED_ROOTFS=1".into());
        }
        self.api(
            "PUT",
            "/boot-source",
            json!({
                "kernel_image_path": "/vmlinux", "boot_args": boot_args.join(" "),
            }),
        )?;
        self.api(
            "PUT",
            "/machine-config",
            json!({
                "vcpu_count": config.resources.vcpu, "mem_size_mib": config.resources.memory_mb,
            }),
        )?;
        if let Some(digest) = digest {
            self.attach_drive("rootfs", &rootfs::base_name(digest)?, true, true)?;
            self.attach_drive("upper", rootfs::UPPER, false, false)?;
        } else {
            self.attach_drive("rootfs", rootfs::LEGACY_ROOT, true, false)?;
        }
        self.api(
            "PUT",
            "/network-interfaces/eth0",
            json!({
                "iface_id": "eth0", "host_dev_name": self.record.network.tap(), "guest_mac": "02:00:00:00:00:02",
            }),
        )?;
        self.api(
            "PUT",
            "/vsock",
            json!({"guest_cid": 3, "uds_path": "/run/guest.sock"}),
        )?;
        self.api("PUT", "/actions", json!({"action_type": "InstanceStart"}))?;
        Ok(())
    }

    fn attach_drive(
        &self,
        id: &str,
        file: &str,
        is_root_device: bool,
        is_read_only: bool,
    ) -> io::Result<()> {
        self.api(
            "PUT",
            &format!("/drives/{id}"),
            json!({
                "drive_id": id, "path_on_host": format!("/{file}"),
                "is_root_device": is_root_device, "is_read_only": is_read_only,
                "cache_type": "Writeback",
                "rate_limiter": {"bandwidth": {"size": host::DISK_BYTES_PER_REFILL, "refill_time": host::DISK_REFILL_MS}},
            }),
        ).map(drop)
    }

    fn guest(&self, request: Request, timeout: Duration, exec: Option<Uuid>) -> io::Result<Reply> {
        guest(
            &self.root().join("run/guest.sock"),
            self.uid(),
            request,
            timeout,
            exec,
        )
    }

    fn readiness_timeout(&self) -> Duration {
        let timeout_ms = self
            .record
            .config
            .readiness
            .iter()
            .filter_map(|check| match check {
                ReadinessCheck::GuestAgent { timeout_ms } => Some(timeout_ms.get()),
                _ => None,
            })
            .min()
            .unwrap_or(15_000);
        Duration::from_millis(timeout_ms.into())
    }

    fn wait_guest(&self, ready: Option<GuestReady>) -> io::Result<()> {
        let timeout = self.readiness_timeout();
        if let Some(ready) = ready {
            let pidfd = self
                .process
                .lock()
                .map_err(lock_io_error)?
                .as_ref()
                .ok_or_else(|| io::Error::from(io::ErrorKind::BrokenPipe))?
                .pidfd
                .try_clone()?;
            return ready.wait(&pidfd, self.uid(), timeout);
        }
        retry(timeout, |remaining| {
            if !self.alive()? {
                return Err(io::Error::from(io::ErrorKind::BrokenPipe));
            }
            match self.guest(
                Request::Health,
                remaining.min(Duration::from_millis(250)),
                None,
            )? {
                Reply::Ok => Ok(()),
                _ => Err(io::Error::other("guest did not report ready")),
            }
        })
    }

    fn sync_clock(&self) -> io::Result<()> {
        let unix_ns = unix_time_ns()?;
        match self.guest(Request::SetClock { unix_ns }, Duration::from_secs(1), None)? {
            Reply::Ok => Ok(()),
            _ => Err(io::Error::other("guest clock synchronization failed")),
        }
    }

    fn make_snapshot(&self, dir: &Path) -> io::Result<()> {
        let root = self.root();
        for name in ["snapshot-memory", "snapshot-state"] {
            let target = root.join(name);
            unlink(&target)?;
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&target)?;
            chown(&target, Some(self.uid()), Some(self.uid()))?;
        }
        let result = (|| -> io::Result<()> {
            self.api("PUT", "/snapshot/create", json!({
                "snapshot_type": "Full", "snapshot_path": "/snapshot-state", "mem_file_path": "/snapshot-memory",
            }))?;
            fs::rename(root.join("snapshot-state"), dir.join(VM_STATE))?;
            fs::rename(root.join("snapshot-memory"), dir.join(MEMORY))?;
            let mode = if self.reserved_disk_mib.load(Ordering::Acquire) == 0 {
                // Avoid turning a preallocated disk into an unbudgeted clone.
                "--reflink=never"
            } else {
                "--reflink=auto"
            };
            rootfs::capture(
                root,
                dir,
                self.record.config.image.rootfs_sha256.as_deref(),
                mode,
            )
        })();
        if result.is_err() {
            let _ = unlink(&root.join("snapshot-memory"));
            let _ = unlink(&root.join("snapshot-state"));
        }
        result
    }
}

fn unix_time_ns() -> io::Result<u64> {
    let unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?;
    u64::try_from(unix.as_nanos()).map_err(io::Error::other)
}

struct Process {
    pidfd: OwnedFd,
    child: Option<Child>,
}

impl Process {
    fn open(pid: u32) -> io::Result<OwnedFd> {
        // pidfd keeps signal delivery bound to this process even if its PID is reused.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) })
    }

    fn new(mut child: Child) -> io::Result<Self> {
        match Self::open(child.id()) {
            Ok(pidfd) => Ok(Self {
                pidfd,
                child: Some(child),
            }),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                Err(error)
            }
        }
    }

    fn alive(&self) -> bool {
        matches!(self.wait_exit(0), Ok(false))
    }

    fn wait_exit(&self, milliseconds: i32) -> io::Result<bool> {
        let mut descriptor = libc::pollfd {
            fd: self.pidfd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        loop {
            match unsafe { libc::poll(&mut descriptor, 1, milliseconds) } {
                0 => return Ok(false),
                result if result > 0 => return Ok(true),
                _ => {
                    let error = io::Error::last_os_error();
                    if error.kind() != io::ErrorKind::Interrupted {
                        return Err(error);
                    }
                }
            }
        }
    }

    fn terminate(&mut self) -> io::Result<()> {
        if !self.wait_exit(0)? {
            let result = unsafe {
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    self.pidfd.as_raw_fd(),
                    libc::SIGKILL,
                    std::ptr::null::<libc::siginfo_t>(),
                    0,
                )
            };
            if result < 0 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::ESRCH) {
                    return Err(error);
                }
            }
            if !self.wait_exit(3000)? {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Firecracker did not exit",
                ));
            }
        }
        if let Some(child) = &mut self.child {
            child.wait()?;
        }
        Ok(())
    }
}

fn retry<T>(timeout: Duration, mut check: impl FnMut(Duration) -> io::Result<T>) -> io::Result<T> {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match check(remaining) {
            Ok(value) => return Ok(value),
            Err(error)
                if Instant::now() >= deadline || error.kind() == io::ErrorKind::BrokenPipe =>
            {
                return Err(error);
            }
            Err(_) => thread::sleep(
                deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(20)),
            ),
        }
    }
}

fn resolve_asset(directory: &Path, name: &str, extension: &str) -> io::Result<PathBuf> {
    if name.is_empty()
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
    {
        return Err(io::Error::other(
            "Firecracker image and kernel references must be local asset names",
        ));
    }
    let path = directory.join(format!("{name}.{extension}"));
    if !path.is_file() {
        return Err(io::Error::other(format!(
            "missing Firecracker asset {}",
            path.display()
        )));
    }
    Ok(path)
}

fn clone_file(from: &Path, to: &Path) -> io::Result<()> {
    copy_file(from, to, "--reflink=auto")
}

fn copy_file(from: &Path, to: &Path, reflink: &str) -> io::Result<()> {
    output(
        Command::new("cp")
            .args([reflink, "--sparse=always", "--"])
            .arg(from)
            .arg(to),
    )
    .map(drop)
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<T> {
    Ok(serde_json::from_reader(File::open(path)?)?)
}

fn write_json(path: &Path, value: &impl Serialize) -> io::Result<()> {
    let temp = path.with_extension("tmp");
    let file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(&temp)?;
    serde_json::to_writer(&file, value)?;
    file.sync_all()?;
    fs::rename(temp, path)?;
    File::open(path.parent().expect("record has a parent directory"))?.sync_all()
}

fn unlink(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn lock_io_error<T>(_: std::sync::PoisonError<T>) -> io::Error {
    io::Error::other("Firecracker lock was poisoned")
}

fn lock_error<T>(_: std::sync::PoisonError<T>) -> VmmError {
    VmmError::Driver("Firecracker lock was poisoned".into())
}

fn disk_mib(config: &MachineConfig) -> u64 {
    u64::from(config.resources.disk_mb.get())
        + fs::metadata(&config.image.kernel_ref).map_or(0, |file| file.len().div_ceil(MIB))
        + 16
}

fn reconcile(instances: &Path, snapshots: &Path) -> io::Result<()> {
    // Before the node starts accepting requests, kill any VM from the previous
    // daemon, even one whose jailer joined its cgroup before create returned.
    for entry in fs::read_dir(host::cgroup_root())? {
        let entry = entry?;
        if let Ok(id) = entry.file_name().to_string_lossy().parse::<Uuid>() {
            host::remove_cgroup(id)?;
        }
    }
    for entry in fs::read_dir(instances)? {
        let entry = entry?;
        let Ok(id) = entry.file_name().to_string_lossy().parse::<Uuid>() else {
            continue;
        };
        let dir = entry.path();
        match read_json::<MachineRecord>(&dir.join("vm.json")) {
            Ok(record)
                if record.id == id
                    && record.root == dir.join("root")
                    && record.slot < MAX_SLOTS
                    && record.uid == UID_BASE + u32::from(record.slot)
                    && record.network == Network::new(id, record.slot) =>
            {
                record.network.remove()?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            _ => return Err(io::Error::other(format!("invalid VM record for {id}"))),
        }
        fs::remove_dir_all(dir)?;
    }
    Network::remove_orphans()?;
    for entry in fs::read_dir(snapshots)? {
        let entry = entry?;
        if entry.file_name().to_string_lossy().parse::<Uuid>().is_ok()
            && !entry.path().join("snapshot.json").exists()
        {
            fs::remove_dir_all(entry.path())?;
        }
    }
    Ok(())
}

fn driver_error(error: io::Error) -> VmmError {
    VmmError::Driver(error.to_string())
}
