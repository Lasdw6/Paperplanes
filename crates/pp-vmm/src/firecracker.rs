//! Single-host, jailed Firecracker driver for Linux.

mod network;
mod socket;

use self::{
    network::{Network, TAP, output},
    socket::{api, guest},
};
use crate::{
    Capabilities, MachineConfig, PreparedImage, SNAPSHOT_FORMAT_VERSION, Snapshot,
    SnapshotMetadata, Vmm, VmmError,
};
use pp_guest::{Reply, Request};
use pp_profile::{Guest, ReadinessCheck};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{
            ffi::OsStrExt,
            fs::{FileTypeExt, OpenOptionsExt, PermissionsExt, chown},
        },
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

const MAX_SLOTS: u16 = 4096;
const UID_BASE: u32 = 200_000;
const FIRECRACKER_VERSION: &str = "v1.14.1";
const ROOTFS: &str = "rootfs.ext4";
const KERNEL: &str = "vmlinux";
const MEMORY: &str = "memory";
const VM_STATE: &str = "vmstate";

pub struct Firecracker {
    assets: PathBuf,
    jailer: PathBuf,
    binary: PathBuf,
    jails: PathBuf,
    snapshots: PathBuf,
    machines: HashMap<Uuid, Machine>,
    metadata: SnapshotMetadata,
    _lock: File,
}

#[derive(Clone, Deserialize, Serialize)]
struct MachineRecord {
    slot: u16,
    config: MachineConfig,
    pid: Option<u32>,
    boot_id: String,
}

struct Machine {
    directory: PathBuf,
    record: MachineRecord,
    process: Option<Process>,
}

#[derive(Deserialize, Serialize)]
struct SnapshotRecord {
    snapshot: Snapshot,
    config: MachineConfig,
}

impl Firecracker {
    pub fn open(
        assets: &Path,
        state: &Path,
        jailer: &Path,
        binary: &Path,
    ) -> Result<Self, VmmError> {
        Self::initialize(assets, state, jailer, binary).map_err(driver_error)
    }

    fn initialize(assets: &Path, state: &Path, jailer: &Path, binary: &Path) -> io::Result<Self> {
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
        let jails = state.join("jails");
        let instances = jails.join(binary_name);
        let snapshots = state.join("snapshots");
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

        let boot = boot_id()?;
        let mut machines = HashMap::new();
        let mut slots = HashSet::new();
        for entry in fs::read_dir(instances)? {
            let entry = entry?;
            let Ok(id) = entry.file_name().to_string_lossy().parse::<Uuid>() else {
                continue;
            };
            let directory = entry.path();
            let record: MachineRecord = match read_json(&directory.join("vm.json")) {
                Ok(record) => record,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            if record.slot >= MAX_SLOTS || !slots.insert(record.slot) {
                return Err(io::Error::other(
                    "invalid or duplicate Firecracker network slot",
                ));
            }
            let mut machine = Machine {
                directory,
                record,
                process: None,
            };
            if let Some(pid) = machine.record.pid
                && machine.record.boot_id == boot
            {
                machine.process = Process::adopt(pid, &machine.root())?;
            }
            machines.insert(id, machine);
        }
        Ok(Self {
            assets,
            jailer,
            binary,
            jails,
            snapshots,
            machines,
            metadata: SnapshotMetadata {
                format_version: SNAPSHOT_FORMAT_VERSION.into(),
                vmm: "firecracker".into(),
                vmm_version: version,
                cpu_model,
            },
            _lock: lock,
        })
    }

    fn machine(&self, id: Uuid) -> Result<&Machine, VmmError> {
        self.machines.get(&id).ok_or(VmmError::NotFound(id))
    }

    fn allocate(&mut self, id: Uuid, config: &MachineConfig) -> Result<(), VmmError> {
        if self.machines.contains_key(&id) {
            return Err(VmmError::AlreadyExists(id));
        }
        for check in &config.readiness {
            if !matches!(check, ReadinessCheck::GuestAgent { .. }) {
                return Err(VmmError::Driver(
                    "Firecracker currently supports guest-agent readiness".into(),
                ));
            }
        }
        let slots: HashSet<_> = self
            .machines
            .values()
            .map(|machine| machine.record.slot)
            .collect();
        let slot = (0..MAX_SLOTS)
            .find(|slot| !slots.contains(slot))
            .ok_or_else(|| VmmError::Driver("Firecracker network slots exhausted".into()))?;
        let directory = self
            .jails
            .join(self.binary.file_name().expect("validated binary name"))
            .join(id.to_string());
        let record = MachineRecord {
            slot,
            config: config.clone(),
            pid: None,
            boot_id: boot_id().map_err(driver_error)?,
        };
        fs::create_dir(&directory).map_err(driver_error)?;
        let machine = Machine {
            directory,
            record,
            process: None,
        };
        if let Err(error) = machine.save() {
            let _ = fs::remove_dir_all(&machine.directory);
            return Err(driver_error(error));
        }
        self.machines.insert(id, machine);
        Ok(())
    }

    fn create_from(
        &mut self,
        id: Uuid,
        config: &MachineConfig,
        rootfs: &Path,
    ) -> Result<(), VmmError> {
        self.allocate(id, config)?;
        let result = self.machine(id)?.stage(rootfs);
        if let Err(error) = result {
            return Err(self.failed_create(id, error));
        }
        Ok(())
    }

    fn failed_create(&mut self, id: Uuid, error: io::Error) -> VmmError {
        match self.stop(id).and_then(|()| self.destroy(id)) {
            Ok(()) => driver_error(error),
            Err(cleanup) => VmmError::Driver(format!("{error}; cleanup failed: {cleanup}")),
        }
    }

    fn spawn(&mut self, id: Uuid) -> io::Result<()> {
        let machine = self.machines.get_mut(&id).expect("allocated machine");
        if machine
            .process
            .as_ref()
            .is_some_and(|process| process.alive())
        {
            return Err(io::Error::other("Firecracker process is already running"));
        }
        machine.terminate()?;
        let network = Network::new(id, machine.record.slot);
        network.remove()?;
        network.create(machine.uid(), &machine.record.config.egress)?;
        let root = machine.root();
        unlink(&root.join("api.sock"))?;
        unlink(&root.join("run/guest.sock"))?;
        let uid = machine.uid().to_string();
        let child = Command::new(&self.jailer)
            .args(["--id", &id.to_string(), "--exec-file"])
            .arg(&self.binary)
            .args([
                "--uid",
                &uid,
                "--gid",
                &uid,
                "--cgroup-version",
                "2",
                "--chroot-base-dir",
            ])
            .arg(&self.jails)
            .arg("--netns")
            .arg(network.path())
            .args(["--", "--api-sock", "/api.sock"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()?;
        machine.record.pid = Some(child.id());
        machine.record.boot_id = boot_id()?;
        machine.process = Some(Process::new(child)?);
        machine.save()?;
        machine.wait_api()?;
        // The jailer gives Firecracker ownership of its jail root to create its API socket.
        // After that, only the per-VM run directory needs to accept new sockets.
        chown(&root, Some(0), Some(0))?;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o711))
    }

    fn verify_snapshot(&self, snapshot: &Snapshot) -> Result<SnapshotRecord, VmmError> {
        if snapshot.metadata != self.metadata {
            return Err(VmmError::IncompatibleSnapshot(snapshot.id));
        }
        let path = self
            .snapshots
            .join(snapshot.id.to_string())
            .join("snapshot.json");
        let record: SnapshotRecord = read_json(&path).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                VmmError::SnapshotNotFound(snapshot.id)
            } else {
                driver_error(error)
            }
        })?;
        if &record.snapshot != snapshot {
            return Err(VmmError::IncompatibleSnapshot(snapshot.id));
        }
        Ok(record)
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

    fn prepare_image(&mut self, guest: &Guest) -> Result<PreparedImage, VmmError> {
        let image = resolve_asset(&self.assets, &guest.image_ref, "ext4").map_err(driver_error)?;
        let kernel =
            resolve_asset(&self.assets, &guest.kernel_ref, "vmlinux").map_err(driver_error)?;
        Ok(PreparedImage {
            image_ref: image.to_string_lossy().into_owned(),
            kernel_ref: kernel.to_string_lossy().into_owned(),
            kernel_args: guest.kernel_args.clone(),
        })
    }

    fn create(&mut self, id: Uuid, config: &MachineConfig) -> Result<(), VmmError> {
        self.create_from(id, config, Path::new(&config.image.image_ref))
    }

    fn start(&mut self, id: Uuid) -> Result<(), VmmError> {
        self.machine(id)?;
        self.spawn(id)
            .and_then(|()| self.machines[&id].cold_boot())
            .map_err(driver_error)
    }

    fn pause(&mut self, id: Uuid) -> Result<(), VmmError> {
        self.machine(id)?
            .api("PATCH", "/vm", json!({"state":"Paused"}))
            .map(|_| ())
            .map_err(driver_error)
    }

    fn resume(&mut self, id: Uuid) -> Result<(), VmmError> {
        let machine = self.machine(id)?;
        machine
            .api("PATCH", "/vm", json!({"state":"Resumed"}))
            .map_err(driver_error)?;
        if let Err(error) = machine.wait_guest().and_then(|()| machine.sync_clock()) {
            if let Err(rollback) = machine.api("PATCH", "/vm", json!({"state":"Paused"})) {
                return Err(VmmError::Driver(format!(
                    "{error}; pause rollback failed: {rollback}"
                )));
            }
            return Err(driver_error(error));
        }
        Ok(())
    }

    fn snapshot(&mut self, id: Uuid) -> Result<Snapshot, VmmError> {
        let machine = self.machine(id)?;
        if machine.state().map_err(driver_error)? != "Paused" {
            return Err(VmmError::InvalidState {
                id,
                operation: "snapshot",
            });
        }
        let snapshot = Snapshot {
            id: Uuid::new_v4(),
            metadata: self.metadata.clone(),
        };
        let dir = self.snapshots.join(snapshot.id.to_string());
        fs::create_dir(&dir).map_err(driver_error)?;
        let result = machine.make_snapshot(&dir).and_then(|()| {
            write_json(
                &dir.join("snapshot.json"),
                &SnapshotRecord {
                    snapshot: snapshot.clone(),
                    config: machine.record.config.clone(),
                },
            )
        });
        if let Err(error) = result {
            let _ = fs::remove_dir_all(&dir);
            return Err(driver_error(error));
        }
        Ok(snapshot)
    }

    fn restore(&mut self, id: Uuid, snapshot: &Snapshot) -> Result<(), VmmError> {
        let record = self.verify_snapshot(snapshot)?;
        let dir = self.snapshots.join(snapshot.id.to_string());
        self.create_from(id, &record.config, &dir.join(ROOTFS))?;
        let result = (|| -> io::Result<()> {
            let root = self.machines[&id].root();
            for name in [MEMORY, VM_STATE] {
                clone_file(&dir.join(name), &root.join(name))?;
                fs::set_permissions(root.join(name), fs::Permissions::from_mode(0o444))?;
            }
            self.spawn(id)?;
            self.machines[&id].api(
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

    fn stop(&mut self, id: Uuid) -> Result<(), VmmError> {
        let machine = self.machines.get_mut(&id).ok_or(VmmError::NotFound(id))?;
        machine.terminate().map_err(driver_error)
    }

    fn destroy(&mut self, id: Uuid) -> Result<(), VmmError> {
        let machine = self.machine(id)?;
        if machine.process.as_ref().is_some_and(Process::alive) {
            return Err(VmmError::InvalidState {
                id,
                operation: "destroy",
            });
        }
        Network::new(id, machine.record.slot)
            .remove()
            .map_err(driver_error)?;
        fs::remove_dir_all(&machine.directory).map_err(driver_error)?;
        self.machines.remove(&id);
        Ok(())
    }

    fn guest(&mut self, id: Uuid, request: Request) -> Result<Reply, VmmError> {
        let machine = self.machine(id)?;
        let timeout = match &request {
            Request::Exec(request) => {
                Duration::from_millis(pp_guest::exec_timeout(request).into())
                    + Duration::from_secs(5)
            }
            _ => Duration::from_secs(5),
        };
        machine.guest(request, timeout).map_err(driver_error)
    }
}

impl Machine {
    fn uid(&self) -> u32 {
        UID_BASE + u32::from(self.record.slot)
    }

    fn root(&self) -> PathBuf {
        self.directory.join("root")
    }

    fn save(&self) -> io::Result<()> {
        write_json(&self.directory.join("vm.json"), &self.record)
    }

    fn terminate(&mut self) -> io::Result<()> {
        if let Some(process) = &mut self.process {
            process.terminate()?;
            self.process = None;
        }
        self.record.pid = None;
        self.save()
    }

    fn stage(&self, rootfs: &Path) -> io::Result<()> {
        let root = self.root();
        fs::create_dir_all(root.join("run"))?;
        chown(root.join("run"), Some(self.uid()), Some(self.uid()))?;
        fs::set_permissions(root.join("run"), fs::Permissions::from_mode(0o700))?;
        let disk = root.join(ROOTFS);
        let disk_bytes = u64::from(self.record.config.resources.disk_mb.get()) * 1024 * 1024;
        let base = fs::metadata(rootfs)?.len();
        if disk_bytes < base {
            return Err(io::Error::other(
                "profile disk is smaller than the base image",
            ));
        }
        clone_file(rootfs, &disk)?;
        fs::set_permissions(&disk, fs::Permissions::from_mode(0o600))?;
        if disk_bytes > base {
            OpenOptions::new()
                .write(true)
                .open(&disk)?
                .set_len(disk_bytes)?;
            output(Command::new("resize2fs").arg(&disk))?;
        }
        chown(&disk, Some(self.uid()), Some(self.uid()))?;
        clone_file(
            Path::new(&self.record.config.image.kernel_ref),
            &root.join(KERNEL),
        )?;
        fs::set_permissions(root.join(KERNEL), fs::Permissions::from_mode(0o444))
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
        retry(Duration::from_secs(3), || {
            if !self.process.as_ref().is_some_and(Process::alive) {
                return Err(io::Error::other(
                    "Firecracker exited before its API became ready",
                ));
            }
            self.state().map(drop)
        })
    }

    fn cold_boot(&self) -> io::Result<()> {
        let config = &self.record.config;
        let mut boot_args = vec![
            "console=ttyS0 reboot=k panic=1 pci=off root=/dev/vda rw init=/sbin/pp-guest devtmpfs.mount=1".to_owned(),
            Network::boot_arg(),
            format!("PP_SHM_MB={}", config.resources.shm_mb),
        ];
        boot_args.extend(config.image.kernel_args.iter().cloned());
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
        self.api(
            "PUT",
            "/drives/rootfs",
            json!({
                "drive_id": "rootfs", "path_on_host": "/rootfs.ext4",
                "is_root_device": true, "is_read_only": false, "cache_type": "Writeback",
            }),
        )?;
        self.api(
            "PUT",
            "/network-interfaces/eth0",
            json!({
                "iface_id": "eth0", "host_dev_name": TAP, "guest_mac": "02:00:00:00:00:02",
            }),
        )?;
        self.api(
            "PUT",
            "/vsock",
            json!({"guest_cid": 3, "uds_path": "/run/guest.sock"}),
        )?;
        self.api("PUT", "/actions", json!({"action_type": "InstanceStart"}))?;
        self.wait_guest()?;
        self.sync_clock()
    }

    fn guest(&self, request: Request, timeout: Duration) -> io::Result<Reply> {
        guest(
            &self.root().join("run/guest.sock"),
            self.uid(),
            request,
            timeout,
        )
    }

    fn wait_guest(&self) -> io::Result<()> {
        let timeout = self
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
        retry(Duration::from_millis(timeout.into()), || {
            match self.guest(Request::Health, Duration::from_millis(250))? {
                Reply::Ok => Ok(()),
                _ => Err(io::Error::other("guest did not report ready")),
            }
        })
    }

    fn sync_clock(&self) -> io::Result<()> {
        let unix_ns = u64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(io::Error::other)?
                .as_nanos(),
        )
        .map_err(io::Error::other)?;
        match self.guest(Request::SetClock { unix_ns }, Duration::from_secs(1))? {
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
            clone_file(&root.join(ROOTFS), &dir.join(ROOTFS))
        })();
        if result.is_err() {
            let _ = unlink(&root.join("snapshot-memory"));
            let _ = unlink(&root.join("snapshot-state"));
        }
        result
    }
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

    fn adopt(pid: u32, root: &Path) -> io::Result<Option<Self>> {
        let pidfd = match Self::open(pid) {
            Ok(pidfd) => pidfd,
            Err(error) if error.raw_os_error() == Some(libc::ESRCH) => return Ok(None),
            Err(error) => return Err(error),
        };
        let process = Self { pidfd, child: None };
        let actual = fs::read_link(format!("/proc/{pid}/root"));
        match actual {
            Ok(actual) if actual == root => Ok(Some(process)),
            Ok(_) => Ok(None),
            Err(_) if !process.alive() => Ok(None),
            Err(error) => Err(error),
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

fn retry(timeout: Duration, mut check: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    let start = Instant::now();
    loop {
        match check() {
            Ok(()) => return Ok(()),
            Err(error) if start.elapsed() >= timeout => return Err(error),
            Err(_) => thread::sleep(Duration::from_millis(20)),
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
    output(
        Command::new("cp")
            .args(["--reflink=auto", "--sparse=always", "--"])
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
    fs::rename(temp, path)
}

fn unlink(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn boot_id() -> io::Result<String> {
    Ok(fs::read_to_string("/proc/sys/kernel/random/boot_id")?
        .trim()
        .to_owned())
}

fn driver_error(error: io::Error) -> VmmError {
    VmmError::Driver(error.to_string())
}
