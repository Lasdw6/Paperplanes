//! Single-host, jailed Firecracker driver for Linux.

mod backup;
mod capacity;
mod census;
mod host;
mod launch_assets;
mod leases;
mod network;
mod numa;
mod placement;
mod reaper;
mod record_recovery;
mod retained;
mod rootfs;
mod sleep;

/// On-disk format understood by both sides of a held hosted cutover.
/// A runtime author changing the journal, published evidence, saved CPU/device
/// state interpretation, or the guest resume protocol must check the format-1
/// fixture and bump this version for an incompatible reader or writer.
pub const SLEEP_CHECKPOINT_FORMAT: u32 = 2;

/// Verify the stopped sleep inventory using this build's checkpoint reader.
pub fn verify_sleep_cutover(
    sandbox_dir: &Path,
    firecracker: &Path,
    verify_data: bool,
) -> io::Result<String> {
    verify_sleep_cutover_for_rollback(sandbox_dir, firecracker, verify_data, false)
}

/// During a fenced rollback the original reader can verify a previous boot's
/// files. The node still requires boot confirmation before starting the guest.
pub fn verify_sleep_cutover_for_rollback(
    sandbox_dir: &Path,
    firecracker: &Path,
    verify_data: bool,
    rollback: bool,
) -> io::Result<String> {
    sleep::cutover::verify(sandbox_dir, firecracker, verify_data, rollback, None)
}

pub fn verify_isolated_sleeper(
    sandbox_dir: &Path,
    firecracker: &Path,
    physical: &str,
    sandbox: &str,
) -> io::Result<String> {
    let physical = physical.parse().map_err(io::Error::other)?;
    let sandbox = sandbox.parse().map_err(io::Error::other)?;
    sleep::cutover::verify(
        sandbox_dir,
        firecracker,
        true,
        true,
        Some((physical, sandbox)),
    )
}
pub fn sleep_cutover_storage_error(error: &io::Error) -> bool {
    sleep::cutover::is_storage_error(error)
}

pub fn sleep_cutover_confirmed_damage(error: &io::Error) -> bool {
    sleep::cutover::is_isolated_checkpoint_damage(error)
}

mod socket;
mod storage_command;
mod upgrade_handoff;
mod warm;
mod write_out;

#[cfg(test)]
mod reattach_integration;

use self::{
    capacity::{Commitment, Memory},
    host::{
        CGROUP_PARENT, DiskRateLimit, LaunchCredits, MIB, VolumeIo, available_disk_mib,
        cgroup_limits, check_capacity, disk_budget_mib, memory_mib,
    },
    network::{HostNetwork, Network, NetworkPool, NetworkSetups, output},
    socket::{
        FirecrackerPeer, GuestReady, GuestTiming, api, guest, guest_async, open_child_directory,
        open_directory, probe_firecracker_peer, unlink_at,
    },
    upgrade_handoff::{Survivor, UpgradeHandoff},
    warm::WarmStarts,
};
use crate::{
    BackupDisk, Capabilities, CreateCheck, CreatePhase, DiskLayout, ExecPhase, GuestFuture,
    InstanceDiagnostics, LeaseStatus, MachineConfig, NodeDiagnostics, PreparedImage,
    SNAPSHOT_FORMAT_VERSION, Snapshot, SnapshotMetadata, VmLease, Vmm, VmmError,
};
use pp_api::{RecoveryCheck, RecoveryErrorClass, WarmPoolStatus, hosted::ImageCheck};
use pp_guest::{Reply, Request};
use pp_profile::{Guest, Profile, ReadinessCheck, Resources};
use serde::{Deserialize, Serialize};
use serde_json::json;
pub use sleep::SLEEP_CPU_PERCENT;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{self, Read},
    num::NonZeroUsize,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{
            ffi::OsStrExt,
            fs::{FileExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt, fchown},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex, MutexGuard, TryLockError,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::io::{Interest, unix::AsyncFd};
use uuid::Uuid;

pub use capacity::Oversubscription;
pub use host::DiskBudget;
pub use reaper::ExitReaper;
use storage_command::run as run_storage_command;

const MAX_SLOTS: u16 = 4096;
const DEFAULT_MAX_NETWORK_POOL_SIZE: u16 = 256;
pub const MAX_NETWORK_POOL_SIZE: u16 = 1024;
const UID_BASE: u32 = 200_000;
const WARM_PROFILE_SLOTS: &str = "warm profile slots";
const WAKE_RESERVED_SLOTS: &str = "sandbox slots with wake reserve";
const SANDBOX_SLOTS: &str = "sandbox slots";
const SPOT_INTERRUPTION: &str = "spot interruption";
static CLOSED_WARM_EGRESS: pp_profile::Egress = pp_profile::Egress {
    mode: pp_profile::EgressMode::DenyByDefault,
    allowlist: Vec::new(),
};
const FIRECRACKER_VERSION: &str = "v1.19.0";
const KERNEL: &str = "vmlinux";
const MEMORY: &str = "memory";
const VM_STATE: &str = "vmstate";
// Reading the largest image from a slow disk ends well before this.
const IMAGE_CHECK_IS_SLOW: Duration = Duration::from_secs(300);
const GUEST_DISCONNECT_EXIT_GRACE: Duration = Duration::from_millis(100);
const STARTUP_CLEANUP_WORKERS: usize = 8;

pub struct Firecracker {
    upgrade_state: PathBuf,
    upgrade_fence: PathBuf,
    assets: PathBuf,
    jailer: PathBuf,
    binary: PathBuf,
    jails: PathBuf,
    snapshots: PathBuf,
    warm: WarmStarts,
    verified_bases: rootfs::VerifiedBases,
    launch_assets: launch_assets::LaunchAssets,
    machines: Arc<Mutex<HashMap<Uuid, Arc<Machine>>>>,
    exit_events: Arc<reaper::ExitEvents>,
    exits: reaper::Exits,
    leases: leases::LeaseMonitor,
    boot_id: Uuid,
    snapshot_disk_mib: Arc<AtomicU64>,
    retained_dir: PathBuf,
    retained: Mutex<()>,
    retained_disk_mib: Arc<AtomicU64>,
    sandbox_record_issues: Vec<pp_api::SandboxRecordIssue>,
    network_setups: NetworkSetups,
    network_pool: NetworkPool,
    host_network: Arc<HostNetwork>,
    limits: HostLimits,
    logical_cpus: u64,
    #[cfg(test)]
    memory_ceiling_mib: Option<u64>,
    numa: numa::Topology,
    volume_io: VolumeIo,
    launch_credits: Mutex<LaunchCredits>,
    fd_capacity: usize,
    metadata: SnapshotMetadata,
    sleep_enabled: bool,
    sleep_cpu_percent: u8,
    sleep_copies_memory: bool,
    sleep_writer: Arc<Mutex<sleep::SaveRates>>,
    idle_sleep_epoch: Mutex<u64>,
    wake_queue: Mutex<sleep::WakeQueue>,
    save_queue: sleep::SaveQueue,
    wake_reserve_slots: u32,
    _lock: File,
}

pub struct HostLimits {
    pub max_sandboxes: std::num::NonZeroU32,
    pub oversubscription: Oversubscription,
    pub memory_reserve_mib: u64,
    pub disk_reserve_mib: u64,
    pub disk_budget: DiskBudget,
    pub network_setup_concurrency: NonZeroUsize,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum MachineOwner {
    Internal,
    Sandbox(Uuid),
}

#[derive(Clone, Deserialize, Serialize)]
struct MachineRecord {
    id: Uuid,
    slot: u16,
    uid: u32,
    root: PathBuf,
    network: Network,
    config: MachineConfig,
    #[serde(default)]
    swap_mib: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    numa_node: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    disk_rate_limit: Option<DiskRateLimit>,
    #[serde(default)]
    reserved_disk_mib: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner: Option<MachineOwner>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    warm_profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    clone_initialized: Option<bool>,
}

struct Machine {
    directory: PathBuf,
    record: MachineRecord,
    process: Mutex<Option<Process>>,
    lifecycle: Mutex<()>,
    sleep_lease_updates: Mutex<()>,
    guest_operations: AtomicUsize,
    sleep_phase: std::sync::atomic::AtomicU8,
    sleep_demand: std::sync::atomic::AtomicU8,
    wake_ready: AtomicBool,
    // A save from before the node restarted still keeps the guest paused.
    finishing_save: AtomicBool,
    idle_sleep_cancelled: Mutex<u64>,
    reserved_disk_mib: AtomicU64,
    sleep_image_mib: AtomicU64,
    /// As the sleep journal says.
    away: Mutex<Option<crate::AwayStage>>,
    verified_sleep_image: Mutex<Option<sleep::VerifiedImage>>,
    anonymous_sleep_memory: AtomicBool,
    // The unlinked image this process woke from. Only a copy of it is ever
    // written, and no wake can start from it.
    sleep_base: Mutex<Option<Arc<File>>>,
    // Set for good once an image failed its check against guest memory.
    sleep_saves_all_memory: AtomicBool,
    // When a repeat sleep last ran out of time. No other has succeeded since.
    slow_repeat_sleep: Mutex<Option<Instant>>,
    // Boot-clock times of the current outage while reading the saved memory.
    sleep_unreadable: Mutex<Option<sleep::Unreadable>>,
    retain_disk: AtomicBool,
    hosted: AtomicBool,
    lease_expired: AtomicBool,
    network_started: AtomicBool,
    network_prepared: AtomicBool,
    internal: AtomicBool,
    removing: AtomicBool,
    exited: AtomicBool,
    backup_resume_failed: AtomicBool,
    reattached_paused: AtomicBool,
    clone_pending: AtomicBool,
    spawned: AtomicBool,
    warm_profile: Option<String>,
    idle_warm: AtomicBool,
    recovered_internal: bool,
    recovered_internal_paused: bool,
    updated_disk_rate_limit: Mutex<Option<DiskRateLimit>>,
    on_wake: sleep::OnWakeState,
    sleep_drops_memory: AtomicBool,
}

pub(crate) struct SnapshotSpace {
    reserved: Arc<AtomicU64>,
    mib: u64,
}

impl Drop for SnapshotSpace {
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    disk_rate_limit: Option<DiskRateLimit>,
}

#[derive(Clone, Copy)]
enum SnapshotFiles<'a> {
    Manual(&'a Path, Option<DiskRateLimit>),
    Template(&'a Path, &'a str, Option<&'a warm::Admission<'a>>),
    PortableDisk(&'a Path, u64),
}

impl<'a> SnapshotFiles<'a> {
    fn directory(self) -> &'a Path {
        match self {
            Self::Manual(path, _) | Self::Template(path, ..) | Self::PortableDisk(path, _) => path,
        }
    }
}

/// Fence unverified host links before opening the node and its storage.
pub fn fence_node_startup_networks(
    sandbox_dir: &Path,
    firecracker: &Path,
    max_sandboxes: u32,
) -> io::Result<()> {
    let lock = HostNetwork::startup_lock();
    if matches!(lock, Ok(None)) {
        return Err(network::host_lock_held());
    }
    // Even when the lock directory is broken, close unverified links before
    // reporting the startup failure. Keep a successfully acquired lock alive
    // through the preflight so helpers cannot race a running node.
    let jails = sandbox_dir.join("jails");
    let cgroups = host::cgroup_root();
    let result = network::fence_unverified_startup_links(max_sandboxes, |candidates| {
        verify_startup_sandboxes(jails, cgroups, Some(firecracker.to_owned()), candidates)
    });
    match lock {
        Ok(_) => result,
        Err(error) => fence_inventory_error(Err(error), || result),
    }
}

fn recovery_egress(record: &MachineRecord) -> &pp_profile::Egress {
    let off = record.config.egress.mode != pp_profile::EgressMode::Internet;
    if (record.owner == Some(MachineOwner::Internal) && (off || record.warm_profile.is_some()))
        || (off && record.clone_initialized == Some(false))
    {
        &CLOSED_WARM_EGRESS
    } else {
        &record.config.egress
    }
}

// Collect proofs within one startup budget. Keep the links already verified
// if a later record or network namespace stalls.
fn verify_startup_sandboxes(
    instances: PathBuf,
    cgroups: PathBuf,
    firecracker: Option<PathBuf>,
    candidates: std::collections::BTreeMap<String, (u64, bool)>,
) -> std::collections::BTreeSet<String> {
    verify_startup_sandboxes_with_workers(instances, cgroups, firecracker, candidates, 8)
}

fn verify_startup_sandboxes_with_workers(
    instances: PathBuf,
    cgroups: PathBuf,
    firecracker: Option<PathBuf>,
    candidates: std::collections::BTreeMap<String, (u64, bool)>,
    workers: usize,
) -> std::collections::BTreeSet<String> {
    if candidates.is_empty() {
        return Default::default();
    }
    let (send, receive) = std::sync::mpsc::channel();
    let deadline = Instant::now() + Duration::from_secs(1);
    let worker = thread::Builder::new()
        .name("startup-network-policies".into())
        .spawn(move || {
            let instances = if let Some(binary) = firecracker {
                let binary = binary.canonicalize().unwrap_or(binary);
                instances.join(binary.file_name().unwrap_or_default())
            } else {
                instances
            };
            let jobs = Mutex::new(vm_entries(&instances).unwrap_or_default().into_iter());
            let off_policies = network::OffPolicyCache::default();
            let verify = || {
                while Instant::now() < deadline {
                    let Some((id, jail)) = jobs
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .next()
                    else {
                        break;
                    };
                    let Some(record) = read_json::<MachineRecord>(&jail.join("vm.json")).ok()
                    else {
                        continue;
                    };
                    if validate_machine_record(&jail, id, &record).is_err() {
                        continue;
                    }
                    if sleep::parked_at_startup(&jail).unwrap_or(true) {
                        continue;
                    }
                    let device = record.network.identity().host_dev;
                    let Some(&(index, host_guard)) = candidates.get(&device) else {
                        continue;
                    };
                    if !survivor_populated(&cgroups, id).unwrap_or(false) {
                        continue;
                    }
                    let egress = recovery_egress(&record);
                    let verified = if egress.mode == pp_profile::EgressMode::Internet {
                        host_guard
                    } else {
                        let pids =
                            fs::read_to_string(cgroups.join(id.to_string()).join("cgroup.procs"))
                                .unwrap_or_default();
                        pids.lines().filter_map(|pid| pid.parse().ok()).any(|pid| {
                            Instant::now() < deadline
                                && socket::startup_peer_namespace(pid, record.uid).is_ok_and(
                                    |namespace| {
                                        network::startup_off_rules_match(
                                            &namespace,
                                            index,
                                            egress,
                                            &off_policies,
                                        )
                                    },
                                )
                        })
                    };
                    if verified && send.send(device).is_err() {
                        break;
                    }
                }
            };
            thread::scope(|scope| {
                for _ in 0..workers.min(candidates.len()) {
                    let _ = thread::Builder::new()
                        .name("startup-network-policy".into())
                        .spawn_scoped(scope, verify);
                }
            });
        });
    let mut verified = std::collections::BTreeSet::new();
    if worker.is_ok() {
        while let Ok(device) =
            receive.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            verified.insert(device);
        }
    }
    verified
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
        if limits.oversubscription.memory > 1 {
            Memory::read(limits.oversubscription)?.require_swap()?;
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
        let cpu_model = host_cpu_model()?;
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
        let warm_snapshots = sandbox_dir.join("warm-snapshots");
        fs::create_dir_all(&instances)?;
        fs::create_dir_all(&snapshots)?;
        fs::create_dir_all(&warm_snapshots)?;
        let retained_dir = sandbox_dir.join("retained");
        fs::create_dir_all(&retained_dir)?;
        for directory in [&instances, &snapshots, &warm_snapshots, &retained_dir] {
            if directory.metadata()?.dev() != disks.dev() {
                return Err(io::Error::other(format!(
                    "{} must be on the sandbox filesystem",
                    directory.display()
                )));
            }
        }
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

        let volume_io = VolumeIo::prepare(&sandbox_dir, &limits.disk_budget)?;
        let numa = numa::Topology::open(&host::cgroup_root(), limits.memory_reserve_mib)?;
        let boot_id = crate::machine_boot_id()?;
        placement::prune_deleted_journals(&state, boot_id)?;
        let logical_cpus = thread::available_parallelism()?.get() as u64;
        let host_network = Arc::new(HostNetwork::lock(limits.max_sandboxes.get())?);
        let upgrade_fence = database_dir.join(".paperplanes-upgrade");
        let cgroups = host::cgroup_root();
        let boot_record = state.join("node-boot.json");
        let recovery_started = Instant::now();
        let network_pool = NetworkPool::new(Arc::clone(&host_network), MAX_SLOTS, UID_BASE);
        let metadata = SnapshotMetadata {
            format_version: SNAPSHOT_FORMAT_VERSION.into(),
            vmm: "firecracker".into(),
            vmm_version: version,
            cpu_model,
        };
        let mut sandbox_record_issues =
            fence_inventory_error(record_recovery::scan_jails(&instances, &cgroups), || {
                host_network.fence_inventory_links()
            })?;
        let excluded_jails: HashSet<_> = sandbox_record_issues
            .iter()
            .filter_map(|issue| issue.instance_id)
            .collect();
        let mut sleepers = fence_inventory_error(
            sleep::recover(&instances, &cgroups, boot_id, &excluded_jails),
            || host_network.fence_inventory_links(),
        )?;
        let (handoff, previous_boot, rebooted, (survivors, departed)) = fence_inventory_error(
            (|| {
                let handoff = UpgradeHandoff::for_startup(&state, boot_id, &upgrade_fence)?;
                let previous_boot = match read_json::<Uuid>(&boot_record) {
                    Ok(previous) => Some(previous),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                    Err(error) => return Err(error),
                };
                let rebooted = previous_boot.is_some_and(|previous| previous != boot_id);
                let cohort = handoff.as_ref().map(|handoff| handoff.survivors.as_slice());
                #[cfg(test)]
                if let Some(hook) = sleep::AFTER_RECOVER.with(std::cell::RefCell::take) {
                    hook();
                }
                let mut inventory =
                    startup_inventory(&instances, &cgroups, cohort, rebooted, &excluded_jails)?;
                if rebooted {
                    let slots = sleepers.iter().map(|(record, _)| record.slot).collect();
                    sleep::park_after_reboot(
                        &instances,
                        &state,
                        boot_id,
                        slots,
                        &mut inventory.1,
                        |record| sleep::disk_compatibility(boot_id, &metadata, &binary, record),
                    );
                }
                let known = sleepers
                    .iter()
                    .map(|(record, _)| record.id)
                    .chain(inventory.0.iter().map(|(_, record, _)| record.id))
                    .chain(excluded_jails.iter().copied())
                    .collect();
                sleepers.extend(sleep::recover_departed(
                    &instances, &cgroups, boot_id, &known,
                )?);
                Ok((handoff, previous_boot, rebooted, inventory))
            })(),
            || host_network.fence_inventory_links(),
        )?;
        recover_networks(
            &host_network,
            &instances,
            &survivors,
            &departed,
            rebooted,
            logical_cpus,
        )?;
        cleanup_parallel(&departed, |id| {
            // rmdir can remove an empty cgroup. It cannot stop a live process.
            match fs::remove_dir(cgroups.join(id.to_string())) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                result => result,
            }
        })?;
        let retained_disk_mib = retained::recover_retained(
            &instances,
            &retained_dir,
            boot_id,
            &departed,
            &mut sandbox_record_issues,
        )?;
        let preserved_disk_mib = sandbox_record_issues
            .iter()
            .filter_map(|issue| issue.disk_mib)
            .sum::<u64>();
        cleanup_parallel(&departed, |id| {
            remove_jail(&instances.join(id.to_string()), *id, None)
        })?;
        cleanup_deleted_jails(&instances)?;
        cleanup_snapshot_staging(&snapshots)?;
        let mut occupied_slots = HashSet::new();
        let mut identities = HashSet::new();
        for (id, record, _) in &survivors {
            occupied_slots.insert(record.slot);
            identities.insert(*id);
            network_pool.reserve_survivor(record.slot);
        }
        for (record, marker) in &sleepers {
            if !occupied_slots.insert(record.slot) || !identities.insert(marker.id) {
                return Err(io::Error::other("duplicate parked VM slot or identity"));
            }
            network_pool.reserve_survivor(record.slot);
        }
        let warm = WarmStarts::open(warm_snapshots)?;
        let vmm = Self {
            upgrade_state: state.clone(),
            upgrade_fence,
            logical_cpus,
            #[cfg(test)]
            memory_ceiling_mib: None,
            numa,
            assets,
            jailer,
            binary,
            jails,
            snapshots,
            warm,
            verified_bases: rootfs::VerifiedBases::default(),
            launch_assets: launch_assets::LaunchAssets::open(&sandbox_dir)?,
            machines: Arc::new(Mutex::new(HashMap::new())),
            exit_events: Arc::new(reaper::ExitEvents::new()?),
            exits: Default::default(),
            leases: leases::LeaseMonitor::start()?,
            boot_id,
            snapshot_disk_mib: Arc::new(AtomicU64::new(0)),
            retained_dir,
            retained: Mutex::new(()),
            retained_disk_mib: Arc::new(AtomicU64::new(
                retained_disk_mib.saturating_add(preserved_disk_mib),
            )),
            sandbox_record_issues,
            network_setups: NetworkSetups::new(limits.network_setup_concurrency),
            network_pool,
            host_network,
            launch_credits: Mutex::new(LaunchCredits::new(&limits.disk_budget, Instant::now())),
            limits,
            volume_io,
            fd_capacity: host::vm_fd_capacity()?,
            metadata,
            sleep_enabled: false,
            sleep_cpu_percent: SLEEP_CPU_PERCENT,
            sleep_copies_memory: false,
            sleep_writer: Arc::default(),
            idle_sleep_epoch: Mutex::new(0),
            wake_queue: Mutex::default(),
            save_queue: sleep::SaveQueue::default(),
            wake_reserve_slots: 1,
            _lock: lock,
        };
        let attached = survivors
            .iter()
            .filter_map(|(id, record, _)| {
                matches!(record.owner, Some(MachineOwner::Sandbox(_))).then_some(*id)
            })
            .collect();
        vmm.load_sleepers(sleepers).map_err(io::Error::other)?;
        vmm.load_reattached(survivors).map_err(io::Error::other)?;
        vmm.resume_interrupted_sleeps().map_err(io::Error::other)?;
        vmm.recover_waking_guests().map_err(io::Error::other)?;
        vmm.resume_on_wake().map_err(io::Error::other)?;
        if let Some(handoff) = handoff {
            handoff.acknowledge(&state, attached)?;
        }
        if previous_boot != Some(boot_id) {
            write_json(&boot_record, &boot_id)?;
        }
        tracing::info!(
            target: "pp_startup",
            elapsed_ms = recovery_started.elapsed().as_millis() as u64,
            "node resource recovery completed"
        );
        Ok(vmm)
    }

    fn load_reattached(
        &self,
        survivors: Vec<(Uuid, MachineRecord, FirecrackerPeer)>,
    ) -> Result<(), VmmError> {
        for (id, record, peer) in survivors {
            let directory = self.instances().join(record.id.to_string());
            let saved_limit = record.disk_rate_limit;
            let internal = record.owner == Some(MachineOwner::Internal);
            let clone_pending = internal || record.clone_initialized == Some(false);
            let warm_profile = record.warm_profile.clone();
            let recovering_wake = sleep::reattaches_wake(&directory).map_err(driver_error)?;
            let saving = sleep::save_interrupted(&directory).map_err(driver_error)?;
            let backup_resume_failed = AtomicBool::new(false);
            // Firecracker may still be saving, so its state says nothing yet.
            let paused = !recovering_wake
                && !saving
                && backup::recover_capture_pause(
                    id,
                    &directory,
                    record.uid,
                    &peer.state,
                    &backup_resume_failed,
                )
                .map_err(driver_error)?;
            let arc = Arc::new(Machine {
                directory,
                record,
                process: Mutex::new(Some(
                    Process::reattach_pidfd(peer.into_pidfd()).map_err(driver_error)?,
                )),
                lifecycle: Mutex::new(()),
                sleep_lease_updates: Mutex::new(()),
                guest_operations: AtomicUsize::new(0),
                sleep_phase: std::sync::atomic::AtomicU8::new(0),
                sleep_demand: std::sync::atomic::AtomicU8::new(0),
                wake_ready: AtomicBool::new(false),
                finishing_save: AtomicBool::new(false),
                idle_sleep_cancelled: Mutex::new(0),
                reserved_disk_mib: AtomicU64::new(0),
                sleep_image_mib: AtomicU64::new(0),
                away: Mutex::new(None),
                verified_sleep_image: Mutex::new(None),
                anonymous_sleep_memory: AtomicBool::new(false),
                sleep_base: Mutex::new(None),
                sleep_saves_all_memory: AtomicBool::new(false),
                slow_repeat_sleep: Mutex::new(None),
                sleep_unreadable: Mutex::new(None),
                retain_disk: AtomicBool::new(false),
                hosted: AtomicBool::new(false),
                lease_expired: AtomicBool::new(false),
                network_started: AtomicBool::new(true),
                network_prepared: AtomicBool::new(true),
                internal: AtomicBool::new(internal),
                removing: AtomicBool::new(false),
                exited: AtomicBool::new(false),
                clone_pending: AtomicBool::new(clone_pending),
                spawned: AtomicBool::new(true),
                warm_profile,
                idle_warm: AtomicBool::new(false),
                recovered_internal: internal,
                recovered_internal_paused: internal && paused,
                backup_resume_failed,
                reattached_paused: AtomicBool::new(paused && !internal),
                updated_disk_rate_limit: Mutex::new(saved_limit),
                on_wake: Default::default(),
                sleep_drops_memory: AtomicBool::new(false),
            });
            {
                let mut process = arc.process.lock().map_err(lock_error)?;
                if let Some(child) = process.as_mut() {
                    child
                        .watch(Arc::clone(&self.exit_events))
                        .map_err(driver_error)?;
                }
            }
            if recovering_wake {
                arc.guest_operations
                    .store(sleep::BLOCK_GUESTS, Ordering::Release);
                arc.set_sleep_state(Some(pp_api::power::SleepState::Waking));
            }
            let requested = saved_limit
                .map(|limit| limit.refillable_credit_mib)
                .unwrap_or_else(|| {
                    self.disk_rate_limit(&arc.record.config, 0)
                        .refillable_credit_mib
                });
            let (disk_mib, image_mib) = sleep::awake_disk_reservation(
                &arc.directory,
                adopted_disk_mib(&arc.record).map_err(driver_error)?,
            )
            .map_err(driver_error)?;
            arc.reserved_disk_mib.store(disk_mib, Ordering::Release);
            arc.sleep_image_mib.store(
                if saving {
                    image_mib.max(sleep::full_image_mib(&arc.record.config.resources))
                } else {
                    image_mib
                },
                Ordering::Release,
            );
            self.grant_disk_credits(requested, true)
                .map_err(driver_error)?;
            self.volume_io
                .set_peak(
                    arc.record.id,
                    &arc.record.config.resources,
                    &self.limits.disk_budget,
                )
                .map_err(driver_error)?;
            self.machines()?.insert(id, arc);
            tracing::info!(sandbox = %id, internal, "reattached to a running Firecracker VM");
        }
        Ok(())
    }

    fn machines(&self) -> Result<MutexGuard<'_, HashMap<Uuid, Arc<Machine>>>, VmmError> {
        self.machines.lock().map_err(lock_error)
    }

    fn instances(&self) -> PathBuf {
        self.jails
            .join(self.binary.file_name().expect("validated binary name"))
    }

    fn has_record_issue(&self, id: Uuid) -> bool {
        self.sandbox_record_issues
            .iter()
            .any(|issue| issue.sandbox_id == id || issue.instance_id == Some(id))
    }

    fn machine(&self, id: Uuid) -> Result<Arc<Machine>, VmmError> {
        self.machines()?
            .get(&id)
            .cloned()
            .ok_or(VmmError::NotFound(id))
    }

    fn start_disk_machine(
        &self,
        id: Uuid,
        check: CreateCheck<'_>,
        order: Option<crate::PlacementLease>,
    ) -> Result<(), VmmError> {
        let machine = self.machine(id)?;
        let ready = {
            let _lifecycle = machine.lifecycle.lock().map_err(lock_error)?;
            if let Some(order) = order {
                #[cfg(test)]
                placement::pause_placement_test(id, "disk_installed");
                self.mark_placement_lease(id, &machine, order)?;
                #[cfg(test)]
                placement::pause_placement_test(id, "lease_saved");
            }
            self.spawn(&machine, check).map_err(driver_error)?;
            if let Some(order) = order {
                #[cfg(test)]
                placement::pause_placement_test(id, "spawned");
                self.arm_placement_lease(id, &machine, order)?;
                #[cfg(test)]
                placement::pause_placement_test(id, "lease_armed");
            }
            let ready = (machine.record.config.image.agent_protocol >= 1)
                .then(|| GuestReady::bind(machine.root(), machine.uid()))
                .transpose()
                .map_err(driver_error)?;
            let _boot = CreatePhase::begin(id, "firecracker_boot");
            if !machine.awaiting_clone_init() {
                let limit = self
                    .launch_disk_rate_limit(id, &machine.record.config)
                    .map_err(driver_error)?;
                machine
                    .record_disk_rate_limit(limit)
                    .map_err(driver_error)?;
            }
            machine
                .cold_boot(ready.is_some(), self.logical_cpus, check)
                .map_err(driver_error)?;
            ready
        };
        let _guest_ready = CreatePhase::begin(id, "guest_ready");
        machine.finish_boot(ready, check).map_err(driver_error)
    }

    fn allocate(
        &self,
        id: Uuid,
        config: &MachineConfig,
        snapshot: Option<SnapshotFiles<'_>>,
        internal: bool,
        cold_warm_profile: Option<(&str, &warm::Admission<'_>)>,
        check: CreateCheck<'_>,
    ) -> Result<Arc<Machine>, VmmError> {
        let check = check.for_sandbox(id);
        if !internal {
            self.host_network
                .check_egress_capacity(&config.egress)
                .map_err(driver_error)?;
        }
        self.require_resource_admission(id)?;
        config.resources.validate_vcpu()?;
        check.check()?;
        let admission = CreatePhase::begin(id, "host_admit");
        for check in &config.readiness {
            if !matches!(check, ReadinessCheck::GuestAgent { .. }) {
                return Err(VmmError::Driver(
                    "Firecracker currently supports guest-agent readiness".into(),
                ));
            }
        }
        let disk_budget = disk_mib(&config.resources);
        let mut requested_disk = disk_budget;
        if let Some(SnapshotFiles::Manual(dir, _)) = snapshot {
            for name in [MEMORY, VM_STATE] {
                requested_disk += fs::metadata(dir.join(name))
                    .map_err(driver_error)?
                    .len()
                    .div_ceil(MIB);
            }
        }
        let disk_rate_limit = match snapshot {
            Some(SnapshotFiles::Manual(_, limit)) => limit,
            Some(SnapshotFiles::Template(..)) => Some(self.disk_rate_limit(config, 0)),
            Some(SnapshotFiles::PortableDisk(..)) => Some(self.disk_rate_limit(config, 0)),
            None if internal => Some(DiskRateLimit::TEMPLATE),
            None if cold_warm_profile.is_some() => Some(self.disk_rate_limit(config, 0)),
            _ => Some(self.disk_rate_limit(config, u32::MAX)),
        };
        let directory = self.instances().join(id.to_string());
        let warm = match snapshot {
            Some(SnapshotFiles::Template(_, profile, admission)) => Some((profile, admission)),
            _ => cold_warm_profile.map(|(profile, admission)| (profile, Some(admission))),
        };
        let warm_profile = warm.map(|(profile, _)| profile.to_owned());
        let disk_to_reserve = match snapshot {
            Some(SnapshotFiles::PortableDisk(_, credit)) => requested_disk.saturating_sub(credit),
            _ => requested_disk,
        };

        let policy = self.limits.oversubscription;
        let claim = |check: CreateCheck<'_>| {
            // Sample the kernel outside the shared lock. Take all outstanding
            // commitments into account again under the lock before claiming.
            let mut memory = self.host_memory().map_err(driver_error)?;
            let admission_wait = Instant::now();
            let machines = self.machines()?;
            let waited = admission_wait.elapsed();
            check.check()?;
            if !internal {
                check_spot_drain()?;
            } else if warm_profile.is_some() {
                // A refill may have started before a claimant began reclaiming
                // capacity. Check again while holding the reservation lock.
                self.warm.check_refill_admission()?;
            }
            if machines.contains_key(&id) || machines.values().any(|vm| vm.record.id == id) {
                return Err(VmmError::AlreadyExists(id));
            }
            check_warm_slots(
                machines.values().map(Arc::as_ref),
                config,
                warm_profile.as_deref(),
            )?;
            if policy.memory > 1 {
                memory.refresh_swap().map_err(driver_error)?;
            }
            let slot = self
                .claim_slot(&machines, id, config, &memory, disk_to_reserve)
                .inspect_err(|_| CreatePhase::record(id, "host_admit_wait", waited))?;
            Ok((machines, slot, memory.swap_mib(policy, config), waited))
        };
        let (mut machines, (slot, network, prepared, numa_node), swap_mib, waited) =
            if warm_profile.is_none() {
                self.warm.prioritize(
                    self,
                    check,
                    warm::CapacityRequest::Create {
                        config,
                        profile: None,
                        disk: disk_to_reserve,
                        template: internal,
                    },
                    |check, _| claim(check),
                )?
            } else {
                claim(check)?
            };
        let record = MachineRecord {
            id,
            slot,
            uid: UID_BASE + u32::from(slot),
            root: directory.join("root"),
            network,
            config: config.clone(),
            swap_mib,
            numa_node,
            disk_rate_limit,
            reserved_disk_mib: requested_disk,
            owner: Some(if internal {
                MachineOwner::Internal
            } else {
                MachineOwner::Sandbox(id)
            }),
            clone_initialized: warm_profile.is_some().then_some(false),
            warm_profile: warm_profile.clone(),
        };
        let machine = Arc::new(Machine {
            directory,
            record,
            process: Mutex::new(None),
            lifecycle: Mutex::new(()),
            sleep_lease_updates: Mutex::new(()),
            guest_operations: AtomicUsize::new(0),
            sleep_phase: std::sync::atomic::AtomicU8::new(0),
            sleep_demand: std::sync::atomic::AtomicU8::new(0),
            wake_ready: AtomicBool::new(false),
            finishing_save: AtomicBool::new(false),
            idle_sleep_cancelled: Mutex::new(0),
            reserved_disk_mib: AtomicU64::new(requested_disk),
            sleep_image_mib: AtomicU64::new(0),
            away: Mutex::new(None),
            verified_sleep_image: Mutex::new(None),
            anonymous_sleep_memory: AtomicBool::new(false),
            sleep_base: Mutex::new(None),
            sleep_saves_all_memory: AtomicBool::new(false),
            slow_repeat_sleep: Mutex::new(None),
            sleep_unreadable: Mutex::new(None),
            retain_disk: AtomicBool::new(false),
            hosted: AtomicBool::new(false),
            lease_expired: AtomicBool::new(false),
            network_started: AtomicBool::new(prepared),
            network_prepared: AtomicBool::new(prepared),
            internal: AtomicBool::new(internal),
            removing: AtomicBool::new(false),
            exited: AtomicBool::new(false),
            backup_resume_failed: AtomicBool::new(false),
            reattached_paused: AtomicBool::new(false),
            spawned: AtomicBool::new(false),
            clone_pending: AtomicBool::new(warm_profile.is_some()),
            warm_profile,
            idle_warm: AtomicBool::new(false),
            recovered_internal: false,
            recovered_internal_paused: false,
            updated_disk_rate_limit: Mutex::new(None),
            on_wake: Default::default(),
            sleep_drops_memory: AtomicBool::new(false),
        });
        let _lifecycle = machine.lifecycle.lock().map_err(lock_error)?;
        machines.insert(id, Arc::clone(&machine));
        drop(machines);
        if let Some((_, Some(admission))) = warm {
            admission.admitted();
        }
        CreatePhase::record(id, "host_admit_wait", waited);
        drop(admission);

        {
            let _persist = CreatePhase::begin(id, "jail_record");
            if let Err(error) = fs::create_dir(&machine.directory) {
                let mut machines = self.machines()?;
                self.network_pool
                    .abandon(slot, machine.record.network.clone(), prepared);
                machines.remove(&id);
                self.warm.capacity_released();
                return Err(driver_error(error));
            }
            if let Err(error) = machine.save() {
                // A failed directory sync may leave vm.json visible. Keep its
                // slot reserved if we cannot remove the record.
                return match machine.remove_directory() {
                    Ok(()) => {
                        let mut machines = self.machines()?;
                        self.network_pool
                            .abandon(slot, machine.record.network.clone(), prepared);
                        machines.remove(&id);
                        self.warm.capacity_released();
                        Err(driver_error(error))
                    }
                    Err(cleanup) => {
                        self.network_pool.commit(prepared);
                        machine.removing.store(true, Ordering::Release);
                        machine.internal.store(false, Ordering::Release);
                        Err(VmmError::Driver(format!(
                            "{error}; cleanup failed: {cleanup}"
                        )))
                    }
                };
            }
        }
        self.network_pool.commit(prepared);
        let staging = CreatePhase::begin(id, "disk_stage");
        let result = machine.stage(snapshot, &self.verified_bases, &self.launch_assets, check);
        drop(staging);
        if let Ok(copy_on_write) = result {
            let promised = if copy_on_write { disk_budget } else { 0 };
            machine.reserved_disk_mib.store(promised, Ordering::Release);
        }
        match result {
            Ok(_) => Ok(Arc::clone(&machine)),
            Err(error) => {
                self.remove_locked(id, &machine, false)?;
                if error.raw_os_error() == Some(libc::ENOSPC) {
                    return Err(VmmError::HostCapacity {
                        resource: "disk",
                        limit: 0,
                        current: 0,
                    });
                }
                Err(driver_error(error))
            }
        }
    }

    fn claim_slot(
        &self,
        machines: &HashMap<Uuid, Arc<Machine>>,
        id: Uuid,
        config: &MachineConfig,
        memory: &Memory,
        requested_disk: u64,
    ) -> Result<(u16, Network, bool, Option<u32>), VmmError> {
        let machines_iter = machines.values().map(Arc::as_ref);
        let (usage, numa_usage) = create_commitments(
            &self.numa,
            machines_iter.clone(),
            config,
            wake_reservations(machines_iter, self.wake_reserve_slots),
        );
        self.check_create_slots(machines)?;
        let numa_node = self
            .placement()
            .select(memory, &usage, &numa_usage, config, || {
                self.numa.sample(memory)
            })?;
        self.check_active_fds(machines)?;
        self.check_disk(machines, requested_disk)?;
        self.network_pool
            .claim(id)
            .map(|(slot, network, prepared)| (slot, network, prepared, numa_node))
            .ok_or(VmmError::HostCapacity {
                resource: "network slots",
                limit: u32::from(MAX_SLOTS),
                current: u32::from(MAX_SLOTS),
            })
    }

    fn check_create_slots(&self, machines: &HashMap<Uuid, Arc<Machine>>) -> Result<(), VmmError> {
        let asleep = machines.values().filter(|vm| vm.releases_compute()).count() as u64;
        let reserve = asleep.min(u64::from(self.wake_reserve_slots));
        if !self.sleep_enabled && reserve == 0 {
            return Ok(());
        }
        let active = active_sandboxes(machines);
        let limit = u64::from(self.limits.max_sandboxes.get());
        check_capacity(
            WAKE_RESERVED_SLOTS,
            limit.saturating_sub(active),
            active,
            reserve + 1,
        )
    }

    fn check_active_fds(&self, machines: &HashMap<Uuid, Arc<Machine>>) -> Result<(), VmmError> {
        let active = machines
            .values()
            .filter(|machine| !machine.releases_compute())
            .count();
        check_capacity(
            "file descriptors",
            self.fd_capacity.saturating_sub(active) as u64,
            active as u64,
            1,
        )
    }

    fn host_memory(&self) -> io::Result<Memory> {
        let memory = Memory::read(self.limits.oversubscription)?;
        #[cfg(test)]
        let memory = Memory {
            total: memory
                .total
                .min(self.memory_ceiling_mib.unwrap_or(u64::MAX)),
            ..memory
        };
        Ok(memory)
    }

    fn placement(&self) -> Placement<'_> {
        Placement {
            topology: &self.numa,
            cpus: self.logical_cpus,
            reserve: self.limits.memory_reserve_mib,
            policy: self.limits.oversubscription,
        }
    }

    fn check_disk(
        &self,
        machines: &HashMap<Uuid, Arc<Machine>>,
        requested: u64,
    ) -> Result<(), VmmError> {
        // Clones retain the full logical budget until deletion. statvfs also
        // sees any extents already written, so the admission bound is conservative.
        let reserved =
            disk_commitment_mib(machines, &self.snapshot_disk_mib, &self.retained_disk_mib);
        let disk = available_disk_mib(&self.jails, self.limits.disk_reserve_mib, reserved)
            .map_err(driver_error)?;
        check_capacity("disk", disk, reserved, requested)
    }

    fn check_warm_admission(&self) -> Result<(), VmmError> {
        check_spot_drain()?;
        let free = available_disk_mib(&self.jails, 0, 0).map_err(driver_error)?;
        check_capacity("disk", free, 0, self.limits.disk_reserve_mib)
    }

    fn check_warm_headroom(&self, config: &MachineConfig) -> Result<(), VmmError> {
        let policy = self.limits.oversubscription;
        if policy.memory == 1 {
            return Ok(());
        }
        let memory = self.host_memory().map_err(driver_error)?;
        memory.check_pressure(
            self.limits.memory_reserve_mib,
            memory_mib(&config.resources),
            policy.effective(config).memory > 1,
        )
    }

    fn reserve_snapshot(
        &self,
        machine: &Machine,
        check: CreateCheck<'_>,
    ) -> Result<SnapshotSpace, VmmError> {
        let config = &machine.record.config;
        let mib = snapshot_disk_mib(config);
        self.warm.prioritize(
            self,
            check,
            warm::CapacityRequest::Snapshot {
                disk: mib,
                internal: machine.internal.load(Ordering::Acquire),
            },
            |check, _| {
                let machines = self.machines()?;
                check.check()?;
                self.check_disk(&machines, mib)?;
                self.snapshot_disk_mib.fetch_add(mib, Ordering::AcqRel);
                Ok(SnapshotSpace {
                    reserved: Arc::clone(&self.snapshot_disk_mib),
                    mib,
                })
            },
        )
    }

    fn failed_create_locked(&self, id: Uuid, machine: &Arc<Machine>, error: io::Error) -> VmmError {
        match self.remove_locked(id, machine, true) {
            Ok(()) => driver_error(error),
            Err(cleanup) => VmmError::Driver(format!("{error}; cleanup failed: {cleanup}")),
        }
    }

    fn remove_vm(&self, id: Uuid, stop: bool, protect_retained: bool) -> Result<(), VmmError> {
        if self.has_record_issue(id) {
            return Err(VmmError::InvalidState {
                id,
                operation: "remove storage with a missing or unreadable record",
            });
        }
        let machine = match self.machine(id) {
            Err(VmmError::NotFound(_)) if stop => {
                let machines = self.machines()?;
                // Adopted pool machines keep the original jail directory and host ID.
                if machines.values().any(|machine| machine.record.id == id) {
                    return Ok(());
                }
                drop(machines);
                let dir = self.instances().join(id.to_string());
                if protect_retained {
                    self.check_retained_delete_during_cutover(id, &dir)?;
                }
                host::remove_cgroup(id).map_err(driver_error)?;
                return remove_jail(&dir, id, Some(&self.host_network)).map_err(driver_error);
            }
            result => result?,
        };
        machine.signal_sleep_demand();
        let _lifecycle = machine.lifecycle.lock().map_err(lock_error)?;
        if protect_retained
            && !(machine.record.owner == Some(MachineOwner::Internal)
                && machine.internal.load(Ordering::Acquire))
        {
            self.check_retained_delete_during_cutover(id, &machine.directory)?;
        }
        self.remove_locked(id, &machine, stop)
    }

    // The lifecycle guard is held by the caller. Fence adoption under the
    // admission lock before cleaning up any resource used by this reservation.
    fn remove_locked(&self, id: Uuid, machine: &Arc<Machine>, stop: bool) -> Result<(), VmmError> {
        if machine.sleep_state().is_some() && crate::retained_cutover_held() {
            return Err(VmmError::SleepBusy);
        }
        {
            let machines = self.machines()?;
            if !machines
                .get(&id)
                .is_some_and(|current| Arc::ptr_eq(current, machine))
            {
                return Ok(());
            }
            if !stop && machine.alive().map_err(driver_error)? {
                return Err(VmmError::InvalidState {
                    id,
                    operation: "destroy",
                });
            }
            machine.removing.store(true, Ordering::Release);
        }
        let cleanup = (|| -> io::Result<()> {
            if stop {
                machine.terminate()?;
            } else {
                machine.forget_sleep_base();
                host::remove_cgroup(machine.record.id)?;
            }
            if machine.network_started.load(Ordering::Relaxed) {
                machine.record.network.remove(&self.host_network)?;
            }
            machine.remove_directory()
        })();
        if let Err(error) = cleanup {
            // A failed pool or template cleanup must be retried by reconciliation.
            machine.internal.store(false, Ordering::Release);
            return Err(driver_error(error));
        }
        let mut machines = self.machines()?;
        machines.remove(&id);
        self.network_pool.release(machine.record.slot);
        self.warm.capacity_released();
        drop(machines);
        if machine.hosted.load(Ordering::Acquire) {
            self.leases.remove(id);
        }
        Ok(())
    }

    fn spawn(&self, machine: &Machine, check: CreateCheck<'_>) -> io::Result<()> {
        machine.require_unparked()?;
        self.spawn_in_jail(machine, check)
    }

    fn spawn_in_jail(&self, machine: &Machine, check: CreateCheck<'_>) -> io::Result<()> {
        check.check().map_err(io::Error::other)?;
        if machine.removing.load(Ordering::Acquire) || !machine.root().is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "VM jail was removed",
            ));
        }
        let cgroup = CreatePhase::begin(machine.record.id, "cgroup");
        let restarting = machine.spawned.load(Ordering::Relaxed);
        if restarting {
            if machine.alive()? {
                return Err(io::Error::other("Firecracker process is already running"));
            }
            machine.terminate()?;
        }
        machine.forget_sleep_base();
        machine
            .anonymous_sleep_memory
            .store(false, Ordering::Release);
        let config = &machine.record.config;
        let limits = cgroup_limits(&config.resources, machine.record.swap_mib);
        let numa_limits = machine
            .record
            .numa_node
            .map(|node| self.numa.jailer_limits(node))
            .transpose()?;
        drop(cgroup);
        let network = &machine.record.network;
        network::check_internet_image(&config.egress, config.image.agent_protocol)?;
        // Template guests still need the profile's boot settings (including
        // DNS), but only an initialized, owned sandbox can use a NAT share.
        let egress = if machine.clone_pending.load(Ordering::Acquire)
            || machine.internal.load(Ordering::Acquire)
        {
            &CLOSED_WARM_EGRESS
        } else {
            &machine.record.config.egress
        };
        if machine.network_prepared.swap(false, Ordering::Relaxed) {
            let _network = CreatePhase::begin(machine.record.id, "network_pool_claim");
            network.apply_egress(&self.host_network, egress)?;
        } else {
            let waiting = CreatePhase::begin(machine.record.id, "netns_wait");
            let _slot = self.network_setups.acquire();
            check.check().map_err(io::Error::other)?;
            drop(waiting);
            let _network = CreatePhase::begin(machine.record.id, "netns_tap_nft");
            if machine.network_started.swap(true, Ordering::Relaxed) {
                network.remove(&self.host_network)?;
            }
            network.create(&self.host_network, machine.uid(), egress)?;
        }
        let _spawn = CreatePhase::begin(machine.record.id, "jailer_spawn");
        check.check().map_err(io::Error::other)?;
        let root = machine.root();
        let root_dir = open_directory(root)?;
        if restarting {
            let run = open_child_directory(&root_dir, c"run")?;
            unlink_at(&root_dir, c"api.sock")?;
            unlink_at(&run, c"guest.sock")?;
            clear_jailer_devices(&root_dir)?;
            let binary = self.binary.file_name().ok_or(io::ErrorKind::InvalidInput)?;
            let pid_file = std::ffi::CString::new([binary.as_bytes(), b".pid"].concat())
                .map_err(io::Error::other)?;
            unlink_at(&root_dir, &pid_file)?;
        }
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
        for limit in limits.into_iter().chain(numa_limits.into_iter().flatten()) {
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
        {
            let _exec = CreatePhase::begin(machine.record.id, "jailer_exec");
            let mut process = machine.process.lock().map_err(lock_io_error)?;
            check.check().map_err(io::Error::other)?;
            machine.spawned.store(true, Ordering::Relaxed);
            let child = process.insert(Process::new(command.spawn()?)?);
            child.watch(Arc::clone(&self.exit_events))?;
        }
        {
            let _ready = CreatePhase::begin(machine.record.id, "jailer_api_ready");
            machine.wait_api(check)?;
            if let Some(node) = machine.record.numa_node {
                self.numa.verify(
                    node,
                    &host::cgroup_root().join(machine.record.id.to_string()),
                )?;
                tracing::debug!(sandbox = %machine.record.id, numa_node = node, "VM NUMA placement applied");
            }
        }
        if let Err(error) = self.volume_io.set_peak(
            machine.record.id,
            &machine.record.config.resources,
            &self.limits.disk_budget,
        ) {
            machine.terminate()?;
            return Err(error);
        }
        // The jailer initially gives Firecracker ownership to create its API socket.
        fchown(&root_dir, Some(0), Some(0))?;
        root_dir.set_permissions(fs::Permissions::from_mode(0o711))
    }

    fn verify_snapshot(
        &self,
        dir: &Path,
        snapshot: &Snapshot,
        check: CreateCheck<'_>,
    ) -> Result<SnapshotRecord, VmmError> {
        check.check()?;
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
            self.verified_bases
                .open(
                    &dir.join(rootfs::base_name(digest).map_err(driver_error)?),
                    digest,
                    check,
                )
                .map_err(driver_error)?;
        }
        Ok(record)
    }

    fn configure_warm_root(&self, mut config: MachineConfig) -> Result<MachineConfig, VmmError> {
        // A warm launch can stage the root image before allocating a VM. Check
        // whether this profile can fit even on an empty host before staging.
        self.limits
            .oversubscription
            .check_cpu(self.logical_cpus, &config, 0, 0)?;
        if config.image.agent_protocol >= 3 {
            let (image, digest) = self.managed_base(&config).map_err(driver_error)?;
            config.image.image_ref = image.to_string_lossy().into_owned();
            config.image.rootfs_sha256 = Some(digest);
        }
        Ok(config)
    }

    fn managed_base(&self, config: &MachineConfig) -> io::Result<(PathBuf, String)> {
        let directory = self
            .jails
            .parent()
            .expect("jails directory has a parent")
            .join("base-images");
        rootfs::managed_base(Path::new(&config.image.image_ref), &directory)
    }

    pub fn prepare_warm_profiles(self: &Arc<Self>, profiles: &[Profile]) -> Result<(), VmmError> {
        self.warm.prepare_profiles(self, profiles)
    }

    fn refill_allowed(&self) -> bool {
        upgrade_handoff::admit_resources(
            &self.upgrade_state,
            &self.upgrade_fence,
            self.boot_id,
            None,
        )
        .is_ok_and(|allowed| allowed)
    }

    fn require_resource_admission(&self, id: Uuid) -> Result<(), VmmError> {
        if self.has_record_issue(id) {
            return Err(VmmError::AlreadyExists(id));
        }
        let started = Instant::now();
        let allowed = upgrade_handoff::admit_resources(
            &self.upgrade_state,
            &self.upgrade_fence,
            self.boot_id,
            Some(id),
        );
        CreatePhase::record_debug(id, "upgrade_admission", started.elapsed());
        if allowed.map_err(driver_error)? {
            Ok(())
        } else {
            Err(VmmError::Driver("runtime upgrade in progress".into()))
        }
    }

    pub fn shutdown_network_pool(&self) -> io::Result<()> {
        self.network_pool.shutdown()
    }

    pub fn stop_warm_refill(&self) {
        self.warm.stop_refill();
    }

    pub fn shutdown_warm_pool(&self) -> Result<(), VmmError> {
        let mut result = self.warm.join_refill();
        let idle: Vec<_> = self
            .machines()?
            .iter()
            .filter(|&(&id, vm)| vm.needs_warm_shutdown(id))
            .map(|(&id, vm)| (id, Arc::clone(vm)))
            .collect();
        for (id, vm) in idle {
            let cleanup =
                vm.remove_if_idle_warm_on_shutdown(id, || self.remove_locked(id, &vm, true));
            if let Err(error) = cleanup {
                tracing::warn!(%id, %error, "warm VM cleanup will be retried on restart");
                if result.is_ok() {
                    result = Err(error);
                }
            }
        }
        result
    }

    pub fn prepare_network_pool(
        &mut self,
        profiles: &[Profile],
        size: Option<u16>,
    ) -> Result<(), VmmError> {
        let configured = size.unwrap_or(DEFAULT_MAX_NETWORK_POOL_SIZE);
        if configured > MAX_NETWORK_POOL_SIZE {
            return Err(VmmError::Driver(format!(
                "network pool cannot exceed {MAX_NETWORK_POOL_SIZE} stacks"
            )));
        }
        if configured == 0 {
            return Ok(());
        }
        let policy = self.limits.oversubscription;
        let reserve = self.limits.memory_reserve_mib;
        let memory = Memory::read(policy).map_err(driver_error)?;
        let disk_reserve = self.limits.disk_reserve_mib;
        let disk_committed = {
            let machines = self.machines()?;
            disk_commitment_mib(&machines, &self.snapshot_disk_mib, &self.retained_disk_mib)
        };
        let disk =
            available_disk_mib(&self.jails, disk_reserve, disk_committed).map_err(driver_error)?;
        let demands: Vec<_> = profiles
            .iter()
            .map(|profile| (profile, disk_mib(&profile.resources)))
            .collect();
        let ceiling = demands
            .iter()
            .map(|&(profile, disk_per_vm)| {
                network_profile_limit(
                    profile,
                    &memory,
                    reserve,
                    policy,
                    self.logical_cpus,
                    disk / disk_per_vm,
                )
            })
            .max()
            .unwrap_or(0)
            .min(self.fd_capacity as u64)
            .min(u64::from(MAX_SLOTS)) as usize;
        let target = usize::from(configured).min(ceiling);
        let smallest_guest = profiles
            .iter()
            .map(|profile| memory_mib(&profile.resources))
            .min()
            .unwrap_or(0);
        let smallest_disk = demands.iter().map(|(_, disk)| *disk).min().unwrap_or(0);
        let storage = self.jails.clone();
        let machines = Arc::clone(&self.machines);
        let snapshot_disk = Arc::clone(&self.snapshot_disk_mib);
        let retained_disk = Arc::clone(&self.retained_disk_mib);
        let host_has_headroom = move || {
            let Ok(disk_committed) = machines
                .lock()
                .map(|machines| disk_commitment_mib(&machines, &snapshot_disk, &retained_disk))
            else {
                return false;
            };
            // A prewarmed stack uses a namespace mountpoint under /run. It
            // allocates no sandbox-volume bytes. Only prepare another stack
            // when it could be used by at least the least disk-intensive VM.
            Memory::read(policy).is_ok_and(|memory| {
                memory
                    .check_pressure(reserve, smallest_guest, false)
                    .is_ok()
            }) && available_disk_mib(&storage, disk_reserve, disk_committed)
                .is_ok_and(|disk| disk >= smallest_disk)
                && host::host_fd_headroom(1).unwrap_or(false)
        };
        let fence = self.upgrade_fence.clone();
        let state = self.upgrade_state.clone();
        let boot_id = self.boot_id;
        self.network_pool
            .start(
                target,
                ceiling,
                move || {
                    upgrade_handoff::admit_resources(&state, &fence, boot_id, None)
                        .is_ok_and(|allowed| allowed)
                },
                host_has_headroom,
            )
            .map_err(driver_error)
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
        prepare_guest_image(&self.assets, guest)
    }

    fn image_check(&self, config: &MachineConfig) -> ImageCheck {
        if config.image.agent_protocol < 3 {
            return ImageCheck::Ready;
        }
        // A create reports an error with the image itself.
        self.managed_base(config)
            .and_then(|(path, digest)| {
                self.verified_bases
                    .state(&path, &digest, IMAGE_CHECK_IS_SLOW)
            })
            .unwrap_or(ImageCheck::Failed)
    }

    fn create(&self, id: Uuid, config: &MachineConfig) -> Result<(), VmmError> {
        self.create_checked(id, config, CreateCheck::default())
    }

    fn create_checked(
        &self,
        id: Uuid,
        config: &MachineConfig,
        check: CreateCheck<'_>,
    ) -> Result<(), VmmError> {
        self.allocate(id, config, None, false, None, check)
            .map(drop)
    }

    fn start(&self, id: Uuid) -> Result<(), VmmError> {
        self.start_checked(id, CreateCheck::default())
    }

    fn start_checked(&self, id: Uuid, check: CreateCheck<'_>) -> Result<(), VmmError> {
        self.start_disk_machine(id, check, None)
    }

    fn start_warm(
        &self,
        id: Uuid,
        profile: &str,
        warmup: &[Vec<String>],
        config: &MachineConfig,
        check: CreateCheck<'_>,
    ) -> Result<(), VmmError> {
        self.require_resource_admission(id)?;
        config.resources.validate_vcpu()?;
        check_spot_drain()?;
        warm::require_clone_support(config)?;
        let config = self.configure_warm_root(config.clone())?;
        self.warm.prioritize(
            self,
            check,
            warm::CapacityRequest::Create {
                config: &config,
                profile: Some(profile),
                disk: disk_mib(&config.resources),
                template: false,
            },
            |check, admission| {
                self.warm
                    .launch(self, id, profile, warmup, &config, (check, admission))
            },
        )
    }

    fn pause(&self, id: Uuid) -> Result<(), VmmError> {
        self.pause_checked(id, CreateCheck::default())
    }

    fn resume(&self, id: Uuid) -> Result<(), VmmError> {
        let machine = self.machine(id)?;
        let _lifecycle = machine.lifecycle.lock().map_err(lock_error)?;
        machine.require_unparked().map_err(driver_error)?;
        machine.resume_locked()
    }

    fn sleep(&self, id: Uuid, policy: pp_profile::SleepPolicy) -> Result<(), VmmError> {
        self.sleep_now(id, policy)
    }

    fn set_on_wake(&self, id: Uuid, command: Option<pp_profile::OnWake>) -> Result<(), VmmError> {
        self.machine(id)?.set_on_wake(command)
    }

    fn set_keep_memory(&self, id: Uuid, keep: bool) -> Result<(), VmmError> {
        self.machine(id)?
            .sleep_drops_memory
            .store(!keep, Ordering::Release);
        Ok(())
    }

    fn begin_idle_sleep(&self) -> bool {
        if self.sleep_enabled
            && cfg!(target_arch = "x86_64")
            && let Ok(mut epoch) = self.idle_sleep_epoch.lock()
        {
            // A restarted API has no history of guest activity. Disarm any
            // attempt its previous process left running on this node.
            *epoch = crate::create_clock_us();
            return true;
        }
        false
    }

    fn idle_sleep(
        &self,
        id: Uuid,
        policy: pp_profile::SleepPolicy,
        attempt: crate::IdleSleepAttempt,
    ) -> Result<(), VmmError> {
        self.park(id, policy, Some(attempt), crate::create_clock_us(), None)
    }

    fn cancel_idle_sleep(&self, id: Uuid, attempt: u64) -> Result<(), VmmError> {
        let vm = self.machine(id)?;
        let mut cancelled = vm.idle_sleep_cancelled.lock().map_err(lock_error)?;
        *cancelled = (*cancelled).max(attempt);
        Ok(())
    }

    fn wait_idle_sleep(&self, id: Uuid, attempt: u64, deleting: bool) -> Result<(), VmmError> {
        let vm = self.machine(id)?;
        {
            let mut cancelled = vm.idle_sleep_cancelled.lock().map_err(lock_error)?;
            *cancelled = (*cancelled).max(attempt);
            vm.signal_sleep_demand();
        }
        let _lifecycle = sleep::sleep_lock_before(
            &vm.lifecycle,
            Instant::now() + sleep::SLEEP_OPERATION_WAIT,
            || Ok(()),
        )?;
        if deleting {
            self.stop_transition_for_delete(&vm)?;
        }
        if let Some(state) = vm.sleep_state() {
            let readable = sleep::sleep_journal_readable(&vm.directory);
            let can_clean_up = deleting && (vm.removing.load(Ordering::Acquire) || !readable);
            if !can_clean_up && (!readable || state == pp_api::power::SleepState::Sleeping) {
                return Err(VmmError::SleepBusy);
            }
        }
        Ok(())
    }

    fn wake(&self, id: Uuid, allow_memory_loss: bool) -> Result<bool, VmmError> {
        self.unpark(id, allow_memory_loss, false)
    }

    fn wake_managed(&self, id: Uuid, allow_memory_loss: bool) -> Result<bool, VmmError> {
        self.unpark(id, allow_memory_loss, true)
    }

    fn sandbox_activity(&self, id: Uuid) -> Result<pp_api::power::SandboxActivity, VmmError> {
        self.get_sleep_activity(id)
    }

    fn sleep_available(&self) -> bool {
        self.checks_sleep_expiry()
    }

    fn sandbox_power(&self, id: Uuid) -> Result<pp_api::power::SandboxPower, VmmError> {
        self.power(id)
    }

    fn wake_reserve_slots(&self) -> Option<u32> {
        self.sleep_available().then_some(self.wake_reserve_slots)
    }

    fn power_inventory(&self) -> Result<crate::PowerInventory, VmmError> {
        let machines = self.machines()?;
        let mut inventory = crate::PowerInventory {
            awake: Vec::new(),
            sleeping: BTreeMap::new(),
            away: BTreeMap::new(),
        };
        for (&id, vm) in machines.iter() {
            if vm.internal.load(Ordering::Acquire) || vm.exited.load(Ordering::Acquire) {
                continue;
            }
            match vm.sleep_state() {
                Some(state) => {
                    inventory.sleeping.insert(id, state);
                    if let Some(stage) = *vm.away.lock().map_err(lock_error)? {
                        inventory.away.insert(id, stage);
                    }
                }
                None => inventory.awake.push(id),
            }
        }
        Ok(inventory)
    }

    fn snapshot(&self, id: Uuid) -> Result<Snapshot, VmmError> {
        self.capture_snapshot(id, &self.snapshots, CreateCheck::default())
    }

    fn restore(&self, id: Uuid, snapshot: &Snapshot) -> Result<(), VmmError> {
        let dir = self.snapshots.join(snapshot.id.to_string());
        let record =
            self.verify_snapshot(&dir, snapshot, CreateCheck::default().for_sandbox(id))?;
        self.restore_at(
            id,
            &record.config,
            SnapshotFiles::Manual(&dir, record.disk_rate_limit),
            false,
            CreateCheck::default(),
        )
        .map(drop)
    }

    fn capture_disk(&self, id: Uuid) -> Result<(BackupDisk, DiskLayout, u64), VmmError> {
        self.capture_backup_disk(id)
    }

    fn sleep_image(&self, id: Uuid, parked_at_ms: u64) -> Result<crate::SleepImage, VmmError> {
        self.open_sleep_image(id, parked_at_ms)
    }

    fn ended_sleep_copies(&self) -> Result<Vec<(Uuid, Vec<crate::SleepCopyNote>)>, VmmError> {
        self.notes_of_ended_sleeps()
    }

    fn forget_sleep_copies(
        &self,
        id: Uuid,
        notes: &[crate::SleepCopyNote],
    ) -> Result<(), VmmError> {
        self.forget_sleep_notes(id, notes)
    }

    fn leave_sleep(
        &self,
        id: Uuid,
        parked_at_ms: u64,
        away: &crate::SleepAway,
    ) -> Result<(), VmmError> {
        self.leave(id, parked_at_ms, away)
    }

    fn confirm_sleep_left(&self, id: Uuid, copy: Uuid) -> Result<(), VmmError> {
        self.confirm_left(id, copy)
    }

    fn remove_left_files(&self, id: Uuid, copy: Uuid) -> Result<(), VmmError> {
        self.remove_left(id, copy)
    }

    fn sleep_away(&self, id: Uuid) -> Result<Option<crate::SleepAway>, VmmError> {
        self.away(id)
    }

    fn open_sleep_return(&self, id: Uuid) -> Result<Option<Box<dyn crate::SleepReturn>>, VmmError> {
        self.open_return(id)
    }

    fn has_failed_backup_resume(&self) -> bool {
        self.machines
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .values()
            .any(|vm| {
                vm.backup_resume_failed.load(Ordering::Acquire)
                    && !vm.exited.load(Ordering::Acquire)
            })
    }

    fn placement_boot_id(&self) -> Option<Uuid> {
        Some(self.boot_id)
    }

    fn check_placement_guest(&self, id: Uuid, generation: u64) -> Result<(), VmmError> {
        self.placement_guest_allowed(id, generation)
    }

    fn fence_placement(&self, id: Uuid, generation: u64) -> Result<(), VmmError> {
        self.fence_placement_launch(id, generation)
    }

    fn prepare_placement(
        &self,
        id: Uuid,
        order: crate::PlacementLease,
        retained: bool,
    ) -> Result<crate::PlacementPreparation, VmmError> {
        self.claim_placement(id, order, retained)
    }

    fn stage_retained_placement(&self, id: Uuid) -> Result<(BackupDisk, DiskLayout), VmmError> {
        self.stage_placement_source(id)
    }

    fn boot_placement_disk(
        &self,
        id: Uuid,
        config: &MachineConfig,
        disk: BackupDisk,
        layout: &DiskLayout,
        order: crate::PlacementLease,
        check: CreateCheck<'_>,
    ) -> Result<(), VmmError> {
        self.allocate_portable_disk(id, config, disk, layout, check, Some(order))
    }

    fn retry_placement(&self, id: Uuid, generation: u64) -> Result<(), VmmError> {
        self.mark_placement_retryable(id, generation)
    }

    fn pending_placement_prunes(&self) -> Result<Vec<(Uuid, u64)>, VmmError> {
        placement::pending_prunes(&self.upgrade_state).map_err(driver_error)
    }

    fn prune_placement_journal(&self, id: Uuid) -> Result<(), VmmError> {
        placement::prune_deleted_journal(&self.placement_path(id), self.boot_id)
            .map_err(driver_error)
    }

    fn placement_deleted(
        &self,
        id: Uuid,
        generation: Option<u64>,
        after_us: u64,
    ) -> Result<bool, VmmError> {
        self.schedule_placement_cleanup(id, generation, after_us)
    }

    fn fail_placement(
        &self,
        id: Uuid,
        generation: u64,
        failure: crate::PlacementFailure,
    ) -> Result<(), VmmError> {
        if let Err(error) = self.record_placement_failure(id, generation, failure) {
            tracing::warn!(sandbox = %id, generation, %error, "could not record placement failure");
        }
        self.complete_placement(id, false).map(drop)
    }

    fn finish_placement(&self, id: Uuid, ready: bool) -> Result<u64, VmmError> {
        self.complete_placement(id, ready)
    }

    fn check_placement_capture(&self, id: Uuid, generation: u64) -> Result<(), VmmError> {
        self.check_placement_capture_source(id, generation)
    }

    fn retire_placement_through(&self, id: Uuid, generation: u64) -> Result<bool, VmmError> {
        self.retire_placement_at_or_below(id, generation)
    }

    fn keep_sleeping_placement(
        &self,
        id: Uuid,
        kept: crate::KeptPlacement,
    ) -> Result<bool, VmmError> {
        self.keep_sleeper_after_reboot(id, kept)
    }

    fn supersede_placement(&self, id: Uuid) -> Result<(), VmmError> {
        self.retire_retained(id)?;
        self.verify_no_placement_jail(id)?;
        match self.retained_status_with_untracked_jails(id, true)? {
            LeaseStatus::Retired { .. } | LeaseStatus::Missing => self.discard_retired_memory(id),
            _ => Err(VmmError::InvalidState {
                id,
                operation: "verify placement retirement",
            }),
        }
    }

    fn stage_backup_disk(&self, bytes: u64) -> Result<BackupDisk, VmmError> {
        self.backup_disk(bytes)
    }

    fn create_from_disk(
        &self,
        id: Uuid,
        config: &MachineConfig,
        disk: BackupDisk,
        layout: &DiskLayout,
        check: CreateCheck<'_>,
    ) -> Result<(), VmmError> {
        self.allocate_backup_disk(id, config, disk, layout, check)
    }

    fn stop(&self, id: Uuid) -> Result<(), VmmError> {
        let machine = self.machine(id)?;
        let _lifecycle = machine.lifecycle.lock().map_err(lock_error)?;
        machine.terminate().map_err(driver_error)
    }

    fn destroy(&self, id: Uuid) -> Result<(), VmmError> {
        self.remove_vm(id, false, false)
    }

    fn install_hosted_lease(
        &self,
        id: Uuid,
        seconds: u32,
        maximum_seconds: u32,
    ) -> Result<u64, VmmError> {
        self.require_resource_admission(id)?;
        self.persist_initial_lease(id, seconds, maximum_seconds)
    }

    fn set_hosted_lease(&self, id: Uuid, lease: VmLease) -> Result<bool, VmmError> {
        self.persist_lease(id, lease)
    }

    fn hosted_lease_status(&self, id: Uuid) -> Result<LeaseStatus, VmmError> {
        match self.retained_status(id) {
            // Startup stopped this sandbox and kept its files. Missing would say
            // that its disk is gone.
            Ok(LeaseStatus::Missing) | Err(_) if self.has_record_issue(id) => {
                Ok(LeaseStatus::Quarantined { expired: false })
            }
            status => status,
        }
    }

    fn confirm_hosted_disk_missing(&self, id: Uuid) -> Result<bool, VmmError> {
        if self.has_record_issue(id) {
            return Ok(false);
        }
        Ok(self.retained_status_with_untracked_jails(id, true)? == LeaseStatus::Missing)
    }

    fn retire(&self, id: Uuid) -> Result<(), VmmError> {
        self.retire_retained(id)
    }

    fn release_hosted_disk(&self, id: Uuid) -> Result<bool, VmmError> {
        if self.has_record_issue(id) {
            return Ok(false);
        }
        self.release_retained_hosted_disk(id)
    }

    fn delete(&self, id: Uuid) -> Result<(), VmmError> {
        if retained::held_recovery_lease(&self.instances(), id)
            .map_err(driver_error)?
            .is_some()
        {
            return Err(VmmError::Driver(
                "quarantined sleeper needs operator recovery".into(),
            ));
        }
        if crate::retained_cutover_held() {
            // Under the hold, even a concurrent retirement must leave its
            // archive for a later delete after cutover.
            return self.remove_vm(id, true, true);
        }
        self.remove_vm(id, true, false)?;
        let retained = self.retained_dir.join(id.to_string());
        if retained.exists() || retained.with_extension("delete.json").exists() {
            self.delete_retained(id)?;
        }
        self.delete_placement_source(id)
    }

    fn inventory(&self) -> Result<Vec<Uuid>, VmmError> {
        Ok(self.power_inventory()?.awake)
    }

    fn reattached_paused(&self) -> Result<Vec<Uuid>, VmmError> {
        Ok(self
            .machines()?
            .iter()
            .filter_map(|(id, vm)| {
                (vm.reattached_paused.load(Ordering::Acquire) && !vm.exited.load(Ordering::Acquire))
                    .then_some(*id)
            })
            .collect())
    }

    fn warm_pool_health(&self) -> BTreeMap<String, RecoveryCheck<WarmPoolStatus>> {
        let mut health = self.warm.health();
        if self.verified_bases.check_is_slow(IMAGE_CHECK_IS_SLOW) {
            if health.is_empty() {
                health.insert("sandbox-image".into(), RecoveryCheck::default());
            }
            for check in health.values_mut() {
                check.record_failure(
                    WarmPoolStatus::Failing,
                    RecoveryErrorClass::Storage,
                    std::num::NonZeroU32::MIN,
                );
                check.last_error = Some(
                    "the sandbox image is still being checked, so no new sandbox can start; check the server's disk".into(),
                );
            }
        }
        health
    }

    fn admission_capacity(
        &self,
        config: &MachineConfig,
        warm_profile: Option<&str>,
    ) -> Result<Option<pp_api::hosted::AdmissionCapacity>, VmmError> {
        use pp_api::hosted::Resources;

        let policy = self.limits.oversubscription;
        let reserve = self.limits.memory_reserve_mib;
        // Copy only in-memory state under the create lock. In particular,
        // polling process liveness and sampling procfs/filesystems happen below.
        let (machines, retained) = {
            let machines = self.machines()?;
            let snapshot = machines
                .iter()
                .map(|(&id, vm)| {
                    (
                        id,
                        Arc::clone(vm),
                        vm.reserved_disk_mib.load(Ordering::Acquire)
                            + vm.sleep_image_mib.load(Ordering::Acquire),
                    )
                })
                .collect::<Vec<_>>();
            let retained = self.snapshot_disk_mib.load(Ordering::Acquire)
                + self.retained_disk_mib.load(Ordering::Acquire);
            (snapshot, retained)
        };

        let memory = Memory::read(policy).map_err(driver_error)?;
        let admission_open = check_spot_drain().is_ok()
            && (warm_profile.is_none() || self.check_warm_headroom(config).is_ok());
        let prepared_config = warm_profile.filter(|_| admission_open).and_then(|profile| {
            self.configure_warm_root(config.clone())
                .ok()
                .map(|config| (profile, config))
        });
        let can_adopt = self.check_warm_admission().is_ok();
        let idle = self.warm.idle_clones(
            prepared_config
                .as_ref()
                .map(|(profile, config)| (*profile, config)),
        )?;

        let (committed, _) = commitments(
            &self.numa,
            machines.iter().map(|(_, vm, _)| vm.as_ref()),
            config,
        );
        let used_disk = retained + machines.iter().map(|(_, _, disk)| disk).sum::<u64>();
        let (disk, free_disk) =
            disk_budget_mib(&self.jails, self.limits.disk_reserve_mib).map_err(driver_error)?;
        let remaining_disk = free_disk.saturating_sub(used_disk);
        let disk_per_vm = disk_mib(&config.resources);
        let mut nodes = self.numa.sample(&memory).map_err(driver_error)?;
        let placement = self.placement();
        let capacity_slots = placement.fitting_slots(
            config,
            memory.uncommitted(reserve, policy),
            numa::Usage::default(),
            nodes.iter().map(|node| node.uncommitted(policy)).collect(),
            HashMap::new(),
            (disk / disk_per_vm).min(self.fd_capacity.min(usize::from(MAX_SLOTS)) as u64),
        );
        let remaining_slots = if admission_open {
            let WarmCapacity {
                reusable,
                reclaimable,
                reserved_disk,
                active,
            } = warm_capacity(&machines, retained, can_adopt, &idle)?;
            let mut launch_ceiling = (free_disk.saturating_sub(reserved_disk) / disk_per_vm)
                .min(self.fd_capacity.saturating_sub(active.len()) as u64)
                .min(
                    self.network_pool
                        .available()
                        .saturating_add(reclaimable.len())
                        .min(usize::from(MAX_SLOTS)) as u64,
                );
            if let Some(profile) = warm_profile
                && let Some(limit) = config.max_per_node
            {
                let allocated = active
                    .iter()
                    .filter(|vm| vm.warm_profile.as_deref() == Some(profile))
                    .count();
                launch_ceiling =
                    launch_ceiling.min(u64::from(limit.get()).saturating_sub(allocated as u64));
            }
            let (usage, numa_usage) = create_commitments(
                &self.numa,
                active,
                config,
                wake_reservations(
                    machines.iter().map(|(_, vm, _)| vm.as_ref()),
                    self.wake_reserve_slots,
                ),
            );
            let memory = memory_after_eviction(
                memory,
                &mut nodes,
                reclaimable
                    .iter()
                    .map(|vm| host::resident_anonymous_memory(vm.record.id)),
            );
            placement.fitting_slots(config, memory, usage, nodes, numa_usage, launch_ceiling)
                + reusable
        } else {
            0
        };
        let total = committed.total;
        let cpu = self.logical_cpus * u64::from(policy.cpu);
        let memory_limit = memory.memory_limit(reserve, policy.memory);
        let remaining_memory = if memory.pressure {
            0
        } else {
            memory_limit
                .saturating_sub(total.memory)
                .min(memory.available.saturating_sub(reserve))
        };
        Ok(Some(pp_api::hosted::AdmissionCapacity {
            capacity: Resources {
                slots: capacity_slots,
                cpu_millis: cpu * 1000,
                memory_bytes: memory_limit * MIB,
                disk_bytes: disk * MIB,
            },
            headroom: Resources {
                slots: remaining_slots.min(capacity_slots),
                cpu_millis: cpu.saturating_sub(total.vcpus) * 1000,
                memory_bytes: remaining_memory * MIB,
                disk_bytes: remaining_disk * MIB,
            },
        }))
    }

    fn capacity_without_image(&self) -> Result<Option<pp_api::hosted::Resources>, VmmError> {
        let policy = self.limits.oversubscription;
        let memory = Memory::read(policy).map_err(driver_error)?;
        let (disk, _) =
            disk_budget_mib(&self.jails, self.limits.disk_reserve_mib).map_err(driver_error)?;
        Ok(Some(pp_api::hosted::Resources {
            slots: 0,
            cpu_millis: self.logical_cpus * u64::from(policy.cpu) * 1000,
            memory_bytes: memory.memory_limit(self.limits.memory_reserve_mib, policy.memory) * MIB,
            disk_bytes: disk * MIB,
        }))
    }

    fn diagnostics(&self) -> Result<NodeDiagnostics, VmmError> {
        let machines = self.machines()?;
        let policy = self.limits.oversubscription;
        let mut commitment = Commitment::default();
        let mut numa_usage = HashMap::<_, numa::Usage>::new();
        let instances = machines
            .iter()
            .map(|(&sandbox_id, machine)| {
                commitment.add(&machine.record.config, machine.record.swap_mib);
                self.numa.charge(
                    &mut numa_usage,
                    machine.record.numa_node,
                    &machine.record.config,
                    machine.record.swap_mib,
                    false,
                );
                Ok(InstanceDiagnostics {
                    sandbox_id,
                    instance_id: machine.record.id,
                    internal: machine.internal.load(Ordering::Acquire),
                    numa_node: machine.record.numa_node,
                    disk_credit_mib: machine
                        .saved_disk_rate_limit()
                        .map_err(driver_error)?
                        .map(|limit| limit.refillable_credit_mib),
                })
            })
            .collect::<Result<_, VmmError>>()?;
        let network_ownership = Some(crate::NetworkOwnership {
            active: machines
                .values()
                .map(|machine| machine.record.network.identity())
                .collect(),
            prepared: self.network_pool.prepared_networks(),
        });
        drop(machines);
        let memory = Memory::read(policy).map_err(driver_error)?;
        let capacity = memory.diagnostics(
            self.logical_cpus,
            self.limits.memory_reserve_mib,
            policy,
            commitment,
        );
        let numa_nodes = self
            .numa
            .sample(&memory)
            .map_err(driver_error)?
            .iter()
            .map(|sample| sample.diagnostics(policy, &numa_usage))
            .collect();
        let launch_credits = self
            .launch_credits
            .lock()
            .map_err(lock_error)?
            .diagnostics(Instant::now());
        Ok(NodeDiagnostics {
            instances,
            sandbox_record_issues: self.sandbox_record_issues(),
            launch_credits: Some(launch_credits),
            capacity: Some(capacity),
            numa_nodes,
            network_ownership,
        })
    }

    fn has_free_disk(&self, mib: u64) -> Result<bool, VmmError> {
        let free = available_disk_mib(&self.jails, self.limits.disk_reserve_mib, 0);
        Ok(free.map_err(driver_error)? >= mib)
    }

    fn final_disks(&self, discard: bool) -> Result<u32, VmmError> {
        crate::final_disks_in(&self.snapshots, discard).map_err(driver_error)
    }

    fn retirement_census(&self) -> Result<pp_api::elastic::Blockers, VmmError> {
        self.retirement_census()
    }

    fn sandbox_record_issues(&self) -> Vec<pp_api::SandboxRecordIssue> {
        self.sandbox_record_issues.clone()
    }

    fn untracked_jails(&self) -> Result<Vec<Uuid>, VmmError> {
        let mut jails = Vec::new();
        for entry in fs::read_dir(self.instances()).map_err(driver_error)? {
            let entry = entry.map_err(driver_error)?;
            if let Ok(id) = entry.file_name().to_string_lossy().parse::<Uuid>() {
                jails.push(id);
            }
        }
        let tracked: HashSet<_> = self
            .machines()?
            .values()
            .map(|machine| machine.record.id)
            .collect();
        jails.retain(|id| !tracked.contains(id));
        Ok(jails)
    }

    fn unused_pool_vms(&self) -> Result<Vec<Uuid>, VmmError> {
        // An adopted VM is registered under the ID of its sandbox instead.
        Ok(self
            .machines()?
            .iter()
            .filter(|(id, vm)| {
                **id == vm.record.id
                    && vm.record.owner == Some(MachineOwner::Internal)
                    && vm.removing.load(Ordering::Acquire)
                    && !vm.internal.load(Ordering::Acquire)
            })
            .map(|(id, _)| *id)
            .collect())
    }

    fn guest_concurrency_limit(&self, id: Uuid) -> Result<NonZeroUsize, VmmError> {
        let _lookup = ExecPhase::begin(id, "vmm", "guest_limit_machine_map_lock_wait");
        Ok(self.machine(id)?.guest_concurrency_limit())
    }

    fn guest(&self, id: Uuid, mut request: Request) -> Result<Reply, VmmError> {
        let exec = matches!(&request, Request::Exec { .. });
        let lookup = exec.then(|| ExecPhase::begin(id, "vmm", "guest_machine_map_lock_wait"));
        let machine = self.machine(id)?;
        drop(lookup);
        check_guest_protocol(machine.record.config.image.agent_protocol, &request)?;
        machine.block_for_on_wake();
        let _active = machine.claim_guest(exec.then_some(id))?;
        let timeout = guest_request_timeout(&mut request);
        let counters = machine.exec_counters(exec);
        let started = Instant::now();
        let reply = machine.guest(request, timeout, exec.then_some(GuestTiming::Exec(id)));
        machine.finish_guest(reply, started.elapsed(), counters)
    }

    fn guest_async(&self, id: Uuid, request: Request, deadline_us: u64) -> GuestFuture<'_> {
        Box::pin(async move {
            let lookup = matches!(&request, Request::Exec { .. })
                .then(|| ExecPhase::begin(id, "vmm", "guest_machine_map_lock_wait"));
            let machine = self.machine(id)?;
            drop(lookup);
            machine.guest_async(id, request, deadline_us).await
        })
    }
}

struct GuestActivity<'a>(&'a AtomicUsize);

impl Drop for GuestActivity<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Machine {
    async fn guest_async(
        &self,
        id: Uuid,
        mut request: Request,
        deadline_us: u64,
    ) -> Result<Reply, VmmError> {
        check_guest_protocol(self.record.config.image.agent_protocol, &request)?;
        let exec = matches!(&request, Request::Exec { .. });
        self.wait_for_on_wake(deadline_us).await;
        let _active = self.claim_guest(exec.then_some(id))?;
        let timeout = guest_request_timeout(&mut request);
        let counters = self.exec_counters(exec);
        let started = Instant::now();
        let reply = guest_async(
            &self.root().join("run/guest.sock"),
            self.uid(),
            request,
            timeout,
            deadline_us,
            exec.then_some(id),
        )
        .await?;
        let disconnected = reply.as_ref().is_err_and(|error| {
            matches!(
                error.kind(),
                io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::BrokenPipe
            )
        });
        let result = self.finish_guest(reply, started.elapsed(), counters);
        // Firecracker can close the vsock before its pidfd becomes readable.
        if disconnected
            && matches!(result, Err(VmmError::Driver(_)))
            && self.wait_for_guest_exit().await.map_err(driver_error)?
        {
            return Err(VmmError::NotFound(id));
        }
        result
    }

    async fn wait_for_guest_exit(&self) -> io::Result<bool> {
        let pidfd = self
            .process
            .lock()
            .map_err(lock_io_error)?
            .as_ref()
            .map(|process| process.pidfd.try_clone())
            .transpose()?;
        let Some(pidfd) = pidfd else {
            return Ok(self.exited.load(Ordering::Acquire));
        };
        // SAFETY: The cloned OwnedFd remains open and stable for the registration's lifetime,
        // even if the reaper drops the original pidfd.
        let pidfd = unsafe { AsyncFd::register_with_interest(pidfd, Interest::READABLE)? };
        match tokio::time::timeout(GUEST_DISCONNECT_EXIT_GRACE, pidfd.readable()).await {
            Ok(ready) => ready.map(|_| true),
            Err(_) => Ok(false),
        }
    }

    fn guest_concurrency_limit(&self) -> NonZeroUsize {
        guest_concurrency_limit(self.record.config.image.agent_protocol)
    }

    fn claim_guest(&self, exec: Option<Uuid>) -> Result<GuestActivity<'_>, VmmError> {
        let id = self.record.id;
        let process = exec.map(|id| ExecPhase::begin(id, "vmm", "guest_process_check"));
        if self.lease_expired.load(Ordering::Acquire)
            || self.exited.load(Ordering::Acquire)
            || self.process_exited().map_err(driver_error)?
        {
            return Err(VmmError::NotFound(id));
        }
        drop(process);
        if self.internal.load(Ordering::Acquire)
            || self.clone_pending.load(Ordering::Acquire)
            || self.removing.load(Ordering::Acquire)
        {
            return Err(VmmError::InvalidState {
                id,
                operation: "guest access during initialization",
            });
        }
        if self.require_unparked().is_err() {
            self.signal_sleep_demand();
            return Err(VmmError::SleepBusy);
        }
        self.guest_operations
            .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                (current < self.guest_concurrency_limit().get()).then(|| current + 1)
            })
            .map_err(|current| {
                if self.sleep_state().is_some() || current == sleep::BLOCK_GUESTS {
                    self.signal_sleep_demand();
                    VmmError::SleepBusy
                } else {
                    VmmError::GuestBusy
                }
            })?;
        Ok(GuestActivity(&self.guest_operations))
    }

    fn exec_counters(&self, exec: bool) -> Option<host::ExecCounters> {
        (exec && tracing::enabled!(target: "pp_exec_stats", tracing::Level::DEBUG))
            .then(|| host::ExecCounters::sample(self.record.id))
    }

    fn finish_guest(
        &self,
        reply: io::Result<Reply>,
        elapsed: Duration,
        counters: Option<host::ExecCounters>,
    ) -> Result<Reply, VmmError> {
        let exec_stats = counters.is_some();
        if let Some(counters) = counters {
            counters.log_delta(host::ExecCounters::sample(self.record.id), self.record.id);
        }
        let id = self.record.id;
        let mut reply = match reply {
            Err(_)
                if self.exited.load(Ordering::Acquire)
                    || self.process_exited().map_err(driver_error)? =>
            {
                return Err(VmmError::NotFound(id));
            }
            reply => reply.map_err(driver_error)?,
        };
        let Reply::Exec(response) = &mut reply else {
            return Ok(reply);
        };
        if let Some(guest_oom_kills) = response.result.guest_oom_kills {
            tracing::warn!(
                target: "pp_exec_stats", sandbox = %id, guest_oom_kills,
                exit_code = response.result.exit_code, source = "guest_reported", trusted = false,
                "guest OOM kills observed during sandbox exec"
            );
        }
        if response.timings.is_some()
            && let Some(timings) = bound_guest_exec(
                response,
                elapsed,
                self.disk_rate_limit()
                    .map_err(driver_error)?
                    .plausible_bytes(elapsed, drive_count(&self.record.config)),
                exec_stats,
            )
        {
            for (phase, elapsed) in [
                ("exec_received", timings.receive_us),
                ("exec_spawned", timings.spawn_us),
                ("exec_exited", timings.run_us),
            ] {
                tracing::info!(
                    target: "pp_exec", sandbox = %id, phase, elapsed_us = elapsed,
                    end_monotonic_us = crate::monotonic_micros(),
                    source = "guest_reported", trusted = false,
                    "sandbox exec phase"
                );
            }
            if let Some(read_bytes) = timings.read_bytes {
                tracing::info!(
                    target: "pp_exec", sandbox = %id, read_bytes,
                    source = "guest_reported", trusted = false,
                    "sandbox exec guest disk"
                );
            }
            tracing::debug!(
                target: "pp_exec_stats", sandbox = %id,
                write_bytes = ?timings.write_bytes, rx_bytes = ?timings.rx_bytes,
                tx_bytes = ?timings.tx_bytes, source = "guest_reported", trusted = false,
                "sandbox exec guest I/O"
            );
            if let Some(vm) = &timings.vm {
                tracing::debug!(
                    target: "pp_exec_stats", sandbox = %id,
                    major_faults = ?vm.major_faults,
                    scanned_direct = ?vm.scanned_direct, scanned_kswapd = ?vm.scanned_kswapd,
                    reclaimed_direct = ?vm.reclaimed_direct, reclaimed_kswapd = ?vm.reclaimed_kswapd,
                    source = "guest_reported", trusted = false,
                    "sandbox exec guest VM counters"
                );
            }
            response.timings = Some(timings);
        }
        Ok(reply)
    }
}

fn check_guest_protocol(agent_protocol: u32, request: &Request) -> Result<(), VmmError> {
    if matches!(request, Request::Write { .. } | Request::WriteAtomic { .. })
        && agent_protocol < pp_guest::ATOMIC_UPLOAD_PROTOCOL
    {
        return Err(VmmError::GuestUnavailable);
    }
    Ok(())
}

fn guest_concurrency_limit(agent_protocol: u32) -> NonZeroUsize {
    if agent_protocol >= pp_guest::CONCURRENT_GUEST_PROTOCOL {
        NonZeroUsize::new(pp_guest::MAX_CONCURRENT_GUEST_OPERATIONS).unwrap()
    } else {
        NonZeroUsize::MIN
    }
}

fn guest_request_timeout(request: &mut Request) -> Duration {
    match request {
        Request::Exec {
            timeout_ms,
            vm_stats,
            ..
        } => {
            // Guest agents that support vm_stats and expose oom_kill use
            // this flag to report OOM kills. Detailed logs remain opt-in.
            *vm_stats = true;
            Duration::from_millis(pp_guest::exec_timeout(*timeout_ms).into())
                + Duration::from_secs(5)
        }
        _ => Duration::from_secs(5),
    }
}

fn bound_guest_exec(
    response: &mut pp_guest::ExecReply,
    host: Duration,
    disk_byte_limit: u128,
    exec_stats: bool,
) -> Option<pp_guest::ExecTimings> {
    let mut timings = response.timings.take()?;
    let host_us = u64::try_from(host.as_micros()).ok()?;
    let reported = timings
        .receive_us
        .checked_add(timings.spawn_us)?
        .checked_add(timings.run_us)?;
    // Allow small clock and rounding differences, but keep the emitted total inside the host span.
    if reported > host_us.saturating_add(1_000) {
        return None;
    }
    let mut remaining = host_us;
    for phase in [
        &mut timings.receive_us,
        &mut timings.spawn_us,
        &mut timings.run_us,
    ] {
        *phase = (*phase).min(remaining);
        remaining -= *phase;
    }
    timings.read_bytes = timings
        .read_bytes
        .filter(|bytes| u128::from(*bytes) <= disk_byte_limit);
    let remaining = disk_byte_limit - u128::from(timings.read_bytes.unwrap_or(0));
    timings.write_bytes = timings
        .write_bytes
        .filter(|bytes| u128::from(*bytes) <= remaining);
    if !exec_stats {
        timings.vm = None;
    } else if let Some(vm) = &mut timings.vm {
        // Reject values outside a conservative per-exec range. These are guest
        // estimates and cannot be authenticated by the host.
        for counter in [
            &mut vm.major_faults,
            &mut vm.scanned_direct,
            &mut vm.scanned_kswapd,
            &mut vm.reclaimed_direct,
            &mut vm.reclaimed_kswapd,
        ] {
            *counter = counter.filter(|count| u32::try_from(*count).is_ok());
        }
    }
    Some(timings)
}

impl Firecracker {
    fn pause_checked(&self, id: Uuid, check: CreateCheck<'_>) -> Result<(), VmmError> {
        let machine = self.machine(id)?;
        let _lifecycle = machine.lifecycle.lock().map_err(lock_error)?;
        machine
            .api_checked("PATCH", "/vm", json!({"state":"Paused"}), check)
            .map_err(driver_error)?;
        // This pause is now owned by the caller, even if it was already
        // paused by a failed backup. Recovery must leave it paused.
        backup::clear_capture_pause(&machine.directory).map_err(driver_error)?;
        machine.backup_resume_failed.store(false, Ordering::Release);
        Ok(())
    }

    fn capture_snapshot(
        &self,
        id: Uuid,
        directory: &Path,
        check: CreateCheck<'_>,
    ) -> Result<Snapshot, VmmError> {
        let machine = self.machine(id)?;
        let _lifecycle = machine.lifecycle.lock().map_err(lock_error)?;
        if machine
            .state(check, Duration::from_secs(30))
            .map_err(driver_error)?
            != "Paused"
        {
            return Err(VmmError::InvalidState {
                id,
                operation: "snapshot",
            });
        }
        let _space = self.reserve_snapshot(&machine, check)?;
        let snapshot = Snapshot {
            id: Uuid::new_v4(),
            metadata: self.metadata.clone(),
        };
        let dir = directory.join(snapshot.id.to_string());
        fs::create_dir(&dir).map_err(driver_error)?;
        let limit = self
            .limits
            .disk_budget
            .save_limit(&machine.record.config.resources);
        let timeout = snapshot_timeout(machine.record.config.resources.memory_mb.get(), limit);
        let result = machine
            .make_snapshot(&dir, &self.verified_bases, timeout, check.for_sandbox(id))
            .and_then(|()| {
                check.check().map_err(io::Error::other)?;
                write_json(
                    &dir.join("snapshot.json"),
                    &SnapshotRecord {
                        snapshot: snapshot.clone(),
                        config: machine.record.config.clone(),
                        rootfs_sha256: machine.record.config.image.rootfs_sha256.clone(),
                        disk_rate_limit: machine.saved_disk_rate_limit()?,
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
        check: CreateCheck<'_>,
    ) -> Result<Arc<Machine>, VmmError> {
        let machine = self.allocate(id, config, Some(files), internal, None, check)?;
        let lifecycle = machine.lifecycle.lock().map_err(lock_error)?;
        let result = (|| -> io::Result<()> {
            self.spawn(&machine, check)?;
            let _restore = CreatePhase::begin(id, "snapshot_load");
            check.check().map_err(io::Error::other)?;
            machine.api_checked(
                "PUT",
                "/snapshot/load",
                json!({
                    "snapshot_path": "/vmstate",
                    "mem_backend": {"backend_type": "File", "backend_path": "/memory"},
                    "resume_vm": false,
                }),
                check,
            )?;
            machine.update_internet_rate_limit(self.logical_cpus, check)?;
            if let SnapshotFiles::Manual(_, Some(captured)) = files {
                let requested = captured.refillable_credit_mib;
                if requested > 0 && self.grant_disk_credits(requested, true)? < requested {
                    let limit = self
                        .disk_rate_limit(config, 0)
                        .for_snapshot_pacing(captured);
                    machine.update_disk_rate_limit(limit, false, check)?;
                }
            }
            Ok(())
        })();
        if let Err(error) = result {
            return Err(self.failed_create_locked(id, &machine, error));
        }
        drop(lifecycle);
        Ok(machine)
    }

    fn disk_rate_limit(&self, config: &MachineConfig, credits: u32) -> DiskRateLimit {
        self.limits.disk_budget.rate_limit(
            &config.resources,
            config.max_per_node,
            drive_count(config),
            credits,
        )
    }

    fn grant_disk_credits(&self, requested: u32, exact: bool) -> io::Result<u32> {
        let mut credits = self.launch_credits.lock().map_err(lock_io_error)?;
        Ok(credits.grant(requested, exact, Instant::now()))
    }

    fn launch_disk_rate_limit(
        &self,
        id: Uuid,
        config: &MachineConfig,
    ) -> io::Result<DiskRateLimit> {
        let requested = self.limits.disk_budget.requested_credits(&config.resources);
        let started = Instant::now();
        let granted = self.grant_disk_credits(requested, false)?;
        CreatePhase::record_debug(id, "launch_credits_lock_and_grant", started.elapsed());
        Ok(self.disk_rate_limit(config, granted))
    }
}

impl Machine {
    fn disk_rate_limit(&self) -> io::Result<DiskRateLimit> {
        Ok(self
            .saved_disk_rate_limit()?
            .unwrap_or(DiskRateLimit::LEGACY))
    }

    fn saved_disk_rate_limit(&self) -> io::Result<Option<DiskRateLimit>> {
        Ok(self
            .updated_disk_rate_limit
            .lock()
            .map_err(lock_io_error)?
            .or(self.record.disk_rate_limit))
    }

    fn record_disk_rate_limit(&self, limit: DiskRateLimit) -> io::Result<()> {
        *self.updated_disk_rate_limit.lock().map_err(lock_io_error)? = Some(limit);
        Ok(())
    }

    fn update_disk_rate_limit(
        &self,
        limit: DiskRateLimit,
        reset_ops: bool,
        check: CreateCheck<'_>,
    ) -> io::Result<()> {
        let shared_root = self.record.config.image.rootfs_sha256.is_some();
        let drives = [("rootfs", shared_root), ("upper", false)];
        for (id, read_only) in drives.into_iter().take(if shared_root { 2 } else { 1 }) {
            let mut limiter = serde_json::to_value(limit.for_device(read_only))?;
            if !reset_ops {
                limiter
                    .as_object_mut()
                    .expect("disk limiter is an object")
                    .remove("ops");
            }
            self.api_checked(
                "PATCH",
                &format!("/drives/{id}"),
                json!({"drive_id": id, "rate_limiter": limiter}),
                check,
            )?;
        }
        self.record_disk_rate_limit(limit)
    }

    fn update_internet_rate_limit(
        &self,
        logical_cpus: u64,
        check: CreateCheck<'_>,
    ) -> io::Result<()> {
        if self.record.config.egress.mode == pp_profile::EgressMode::Internet {
            self.api_checked(
                "PATCH",
                Network::API_PATH,
                internet_rate_limit(logical_cpus),
                check,
            )?;
        }
        Ok(())
    }

    fn needs_warm_shutdown(&self, id: Uuid) -> bool {
        id == self.record.id
            && (self.warm_profile.is_some() || self.recovered_internal)
            && (self.internal.load(Ordering::Acquire) || self.removing.load(Ordering::Acquire))
    }

    fn remove_if_idle_warm_on_shutdown(
        &self,
        id: Uuid,
        remove: impl FnOnce() -> Result<(), VmmError>,
    ) -> Result<(), VmmError> {
        let _lifecycle = self.lifecycle.lock().map_err(lock_error)?;
        if self.needs_warm_shutdown(id) {
            remove()?;
        }
        Ok(())
    }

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

    fn assign_sandbox(&self, id: Uuid) -> io::Result<()> {
        let mut record = self.record.clone();
        record.owner = Some(MachineOwner::Sandbox(id));
        if record.warm_profile.is_some() {
            record.clone_initialized = Some(false);
        }
        // Warm adoption keeps its original jail ID. Save the logical ID before
        // publishing ownership so storage remains identifiable if vm.json is lost.
        if id != record.id {
            write_json(&self.directory.join(record_recovery::OWNER), &id)?;
        }
        write_json(&self.directory.join("vm.json"), &record)
    }

    fn persist_clone_initialized(&self) -> io::Result<()> {
        let path = self.directory.join("vm.json");
        let mut record: MachineRecord = read_json(&path)?;
        record.clone_initialized = Some(true);
        write_json(&path, &record)
    }

    fn remove_directory(&self) -> io::Result<()> {
        delete_jail_directory(&self.directory)
    }

    fn alive(&self) -> io::Result<bool> {
        Ok(self
            .process
            .lock()
            .map_err(lock_io_error)?
            .as_ref()
            .map(Process::wait_exit_now)
            .transpose()?
            .is_some_and(|exited| !exited))
    }

    fn process_exited(&self) -> io::Result<bool> {
        self.process
            .lock()
            .map_err(lock_io_error)?
            .as_ref()
            .map_or(Ok(false), Process::wait_exit_now)
    }

    fn terminate(&self) -> io::Result<()> {
        self.terminate_process()?;
        host::remove_cgroup(self.record.id)
    }

    fn terminate_process(&self) -> io::Result<()> {
        self.forget_sleep_base();
        let mut process = self.process.lock().map_err(lock_io_error)?;
        if let Some(child) = process.as_mut() {
            child.terminate()?;
            *process = None;
        }
        Ok(())
    }

    fn stage(
        &self,
        snapshot: Option<SnapshotFiles<'_>>,
        bases: &rootfs::VerifiedBases,
        launch_assets: &launch_assets::LaunchAssets,
        check: CreateCheck<'_>,
    ) -> io::Result<bool> {
        check.check().map_err(io::Error::other)?;
        let root = self.root();
        fs::create_dir_all(root.join("run"))?;
        let run = File::open(root.join("run"))?;
        run.set_permissions(fs::Permissions::from_mode(0o700))?;
        fchown(&run, Some(self.uid()), Some(self.uid()))?;
        let cloned = if let Some(SnapshotFiles::PortableDisk(path, _)) = snapshot {
            rootfs::stage_portable(root, &self.record.config, path, self.uid(), bases, check)?;
            true
        } else {
            rootfs::stage(
                root,
                &self.record.config,
                snapshot.map(SnapshotFiles::directory),
                self.uid(),
                bases,
                launch_assets,
                check,
            )?
        };
        stage_kernel(
            Path::new(&self.record.config.image.kernel_ref),
            &root.join(KERNEL),
            launch_assets,
            check,
        )?;
        if let Some(files @ (SnapshotFiles::Manual(..) | SnapshotFiles::Template(..))) = snapshot {
            for name in [MEMORY, VM_STATE] {
                check.check().map_err(io::Error::other)?;
                let source = files.directory().join(name);
                let destination = root.join(name);
                match files {
                    SnapshotFiles::Manual(..) => {
                        copy_file(&source, &destination, "--reflink=auto", check)?;
                        fs::set_permissions(&destination, fs::Permissions::from_mode(0o444))?;
                    }
                    // Private mappings share clean pages from the root-owned inode.
                    SnapshotFiles::Template(..) => fs::hard_link(source, destination)?,
                    SnapshotFiles::PortableDisk(..) => unreachable!("portable disks cold boot"),
                }
            }
        }
        check.check().map_err(io::Error::other)?;
        Ok(cloned)
    }

    #[cfg(test)]
    fn api(
        &self,
        method: &str,
        path: &str,
        body: serde_json::Value,
    ) -> io::Result<serde_json::Value> {
        self.api_checked(method, path, body, CreateCheck::default())
    }

    fn api_checked(
        &self,
        method: &str,
        path: &str,
        body: serde_json::Value,
        check: CreateCheck<'_>,
    ) -> io::Result<serde_json::Value> {
        if method != "GET" && matches_power_api(path) {
            self.require_unparked()?;
        }
        self.raw_api(method, path, body, check)
    }

    fn raw_api(
        &self,
        method: &str,
        path: &str,
        body: serde_json::Value,
        check: CreateCheck<'_>,
    ) -> io::Result<serde_json::Value> {
        self.raw_api_with_timeout(method, path, body, check, Duration::from_secs(30))
    }

    fn raw_api_with_timeout(
        &self,
        method: &str,
        path: &str,
        body: serde_json::Value,
        check: CreateCheck<'_>,
        timeout: Duration,
    ) -> io::Result<serde_json::Value> {
        api(
            &self.root().join("api.sock"),
            self.uid(),
            method,
            path,
            body,
            check,
            timeout,
        )
    }

    // The caller holds the lifecycle lock. A VM whose interrupted save is being
    // finished still counts as sleeping here, but its journal must allow this.
    fn resume_locked(&self) -> Result<(), VmmError> {
        let check = CreateCheck::default();
        sleep::require_awake_jail(&self.directory).map_err(driver_error)?;
        self.raw_api("PATCH", "/vm", json!({"state":"Resumed"}), check)
            .map_err(driver_error)?;
        if let Err(error) = self
            .wait_guest(None, check)
            .and_then(|()| self.sync_clock(check))
        {
            if let Err(rollback) = self.raw_api("PATCH", "/vm", json!({"state":"Paused"}), check) {
                return Err(VmmError::Driver(format!(
                    "{error}; pause rollback failed: {rollback}"
                )));
            }
            return Err(driver_error(error));
        }
        self.reattached_paused.store(false, Ordering::Release);
        backup::clear_capture_pause(&self.directory).map_err(driver_error)?;
        self.backup_resume_failed.store(false, Ordering::Release);
        Ok(())
    }

    fn state(&self, check: CreateCheck<'_>, timeout: Duration) -> io::Result<String> {
        socket::vm_state(api(
            &self.root().join("api.sock"),
            self.uid(),
            "GET",
            "/",
            serde_json::Value::Null,
            check,
            timeout,
        )?)
    }

    fn wait_api(&self, check: CreateCheck<'_>) -> io::Result<()> {
        retry(
            check.io_timeout(Duration::from_secs(3))?,
            Duration::from_millis(2),
            |remaining| {
                if !self.alive()? {
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "Firecracker exited before its API became ready",
                    ));
                }
                self.state(check, remaining).map(drop)
            },
        )
    }

    fn cold_boot(
        &self,
        notify_ready: bool,
        logical_cpus: u64,
        check: CreateCheck<'_>,
    ) -> io::Result<()> {
        self.configure_cold_boot(notify_ready, logical_cpus, check)?;
        self.api_checked(
            "PUT",
            "/actions",
            json!({"action_type": "InstanceStart"}),
            check,
        )?;
        self.mark_anonymous_sleep_memory();
        Ok(())
    }

    fn configure_cold_boot(
        &self,
        notify_ready: bool,
        logical_cpus: u64,
        check: CreateCheck<'_>,
    ) -> io::Result<()> {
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
        if config.egress.mode == pp_profile::EgressMode::Internet {
            boot_args.push("PP_INTERNET_DNS=1".into());
        }
        if notify_ready {
            boot_args.push("PP_NOTIFY_READY=1".into());
        }
        if self.awaiting_clone_init() {
            boot_args.push("PP_CLONE_TEMPLATE=1".into());
        }
        if digest.is_some() {
            boot_args.push("PP_SHARED_ROOTFS=1".into());
        }
        self.api_checked(
            "PUT",
            "/boot-source",
            json!({
                "kernel_image_path": "/vmlinux", "boot_args": boot_args.join(" "),
            }),
            check,
        )?;
        self.api_checked(
            "PUT",
            "/machine-config",
            json!({
                "vcpu_count": config.resources.vcpu, "mem_size_mib": config.resources.memory_mb,
            }),
            check,
        )?;
        #[cfg(test)]
        if sleep::ADD_BALLOON.with(std::cell::Cell::get) {
            let balloon = json!({"amount_mib": 0, "deflate_on_oom": true});
            self.api_checked("PUT", "/balloon", balloon, check)?;
        }
        if let Some(digest) = digest {
            self.attach_drive("rootfs", &rootfs::base_name(digest)?, true, true, check)?;
            self.attach_drive("upper", rootfs::UPPER, false, false, check)?;
        } else {
            self.attach_drive("rootfs", rootfs::LEGACY_ROOT, true, false, check)?;
        }
        let mut interface = if config.egress.mode == pp_profile::EgressMode::Internet {
            internet_rate_limit(logical_cpus)
        } else {
            json!({"iface_id": "eth0"})
        };
        interface["host_dev_name"] = json!(self.record.network.tap());
        interface["guest_mac"] = json!(network::GUEST_MAC);
        self.api_checked("PUT", Network::API_PATH, interface, check)?;
        self.api_checked(
            "PUT",
            "/vsock",
            json!({"guest_cid": 3, "uds_path": "/run/guest.sock"}),
            check,
        )?;
        Ok(())
    }

    fn attach_drive(
        &self,
        id: &str,
        file: &str,
        is_root_device: bool,
        is_read_only: bool,
        check: CreateCheck<'_>,
    ) -> io::Result<()> {
        let path = format!("/drives/{id}");
        let prefer_async = std::env::var("PP_NODE_DISK_IO_ENGINE").as_deref() == Ok("Async");
        let io_engine = host::configure_drive(
            id,
            file,
            is_root_device,
            is_read_only,
            self.disk_rate_limit()?,
            prefer_async,
            |body| self.api_checked("PUT", &path, body, check).map(drop),
        )?;
        tracing::debug!(
            target: "pp_exec_stats", sandbox = %self.record.id, drive = id, io_engine,
            "sandbox drive attached"
        );
        Ok(())
    }

    fn guest(
        &self,
        request: Request,
        timeout: Duration,
        timing: Option<GuestTiming<'_>>,
    ) -> io::Result<Reply> {
        guest(
            &self.root().join("run/guest.sock"),
            self.uid(),
            request,
            timeout,
            timing,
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

    fn awaiting_clone_init(&self) -> bool {
        self.internal.load(Ordering::Acquire) || self.clone_pending.load(Ordering::Acquire)
    }

    fn finish_boot(&self, ready: Option<GuestReady>, check: CreateCheck<'_>) -> io::Result<()> {
        let ready = self.wait_guest(ready, check).and_then(|()| {
            if self.awaiting_clone_init() {
                return Ok(());
            }
            self.sync_clock(check)
        });
        if let Err(expired) = check.check() {
            // Stop the VMM before the node joins the launch and reclaims the jail and network.
            self.terminate_process()?;
            return Err(io::Error::other(expired));
        }
        ready
    }

    fn wait_guest(&self, ready: Option<GuestReady>, check: CreateCheck<'_>) -> io::Result<()> {
        let timeout = check.io_timeout(self.readiness_timeout())?;
        if let Some(ready) = ready {
            let pidfd = self
                .process
                .lock()
                .map_err(lock_io_error)?
                .as_ref()
                .ok_or_else(|| io::Error::from(io::ErrorKind::BrokenPipe))?
                .pidfd
                .try_clone()?;
            return ready.wait(&pidfd, self.uid(), check.io_timeout(timeout)?);
        }
        retry(timeout, Duration::from_millis(20), |remaining| {
            if !self.alive()? {
                return Err(io::Error::from(io::ErrorKind::BrokenPipe));
            }
            match self.guest(
                Request::Health,
                check.io_timeout(remaining.min(Duration::from_millis(250)))?,
                None,
            )? {
                Reply::Ok => Ok(()),
                _ => Err(io::Error::other("guest did not report ready")),
            }
        })
    }

    fn sync_clock(&self, check: CreateCheck<'_>) -> io::Result<()> {
        let unix_ns = unix_time_ns()?;
        match self.guest(
            Request::SetClock { unix_ns },
            check.io_timeout(Duration::from_secs(1))?,
            None,
        )? {
            Reply::Ok => Ok(()),
            _ => Err(io::Error::other("guest clock synchronization failed")),
        }
    }

    fn make_snapshot(
        &self,
        dir: &Path,
        bases: &rootfs::VerifiedBases,
        timeout: Duration,
        check: CreateCheck<'_>,
    ) -> io::Result<()> {
        self.require_unparked()?;
        let root = self.root();
        let create = |name| {
            let target = root.join(name);
            unlink(&target)?;
            let file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&target)?;
            fchown(&file, Some(self.uid()), Some(self.uid()))?;
            Ok::<_, io::Error>(file)
        };
        let files = [create("snapshot-memory")?, create("snapshot-state")?];
        let started = Instant::now();
        let save = || {
            self.raw_api_with_timeout("PUT", "/snapshot/create", json!({
                "snapshot_type": "Full", "snapshot_path": "/snapshot-state", "mem_file_path": "/snapshot-memory",
                // Firecracker would hand all memory to the disk in one piece.
                "sync_snapshot_files": false,
            }), check, timeout)?;
            for file in &files {
                write_out::write_out(file, || {
                    check.check().map_err(io::Error::other)?;
                    if started.elapsed() > timeout {
                        return Err(io::ErrorKind::TimedOut.into());
                    }
                    Ok(())
                })?;
            }
            Ok(())
        };
        let result = (|| -> io::Result<()> {
            save().map_err(|error: io::Error| match error.kind() {
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => {
                    let mib = self.record.config.resources.memory_mb;
                    io::Error::other(format!(
                        "{SLOW_SNAPSHOT} {mib} MiB of memory took longer than {} seconds",
                        timeout.as_secs()
                    ))
                }
                _ => error,
            })?;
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
                bases,
                check,
            )
        })();
        if result.is_err() {
            let _ = unlink(&root.join("snapshot-memory"));
            let _ = unlink(&root.join("snapshot-state"));
        }
        result
    }
}

const SLOW_SNAPSHOT: &str = "the disk is too slow: saving";
const MAX_SNAPSHOT_TIME: Duration = Duration::from_secs(300);

// Firecracker writes all memory. Allow twice the time that takes at the disk's limit,
// because sandboxes use the disk too.
fn snapshot_timeout(memory_mib: u32, write_mib_per_sec: std::num::NonZeroU32) -> Duration {
    let write = u64::from(memory_mib).div_ceil(u64::from(write_mib_per_sec.get()));
    Duration::from_secs(10 + 2 * write).clamp(Duration::from_secs(30), MAX_SNAPSHOT_TIME)
}

// The part of an error that tells the owner what to change.
fn plain_snapshot_error(error: &VmmError) -> Option<String> {
    let text = error.to_string();
    let start = text.find(SLOW_SNAPSHOT)?;
    Some(format!(
        "Sandboxes of this type start without a prepared template, because {}. A faster disk or less memory helps.",
        &text[start..]
    ))
}

#[test]
fn a_template_gets_the_time_its_memory_needs() {
    let seconds = |memory, limit| {
        snapshot_timeout(memory, std::num::NonZeroU32::new(limit).unwrap()).as_secs()
    };
    assert_eq!(seconds(512, 125), 30);
    // 4 GiB takes 33 seconds at 125 MiB/s.
    assert_eq!(seconds(4096, 125), 76);
    assert_eq!(seconds(4096, 800), 30);
    assert_eq!(seconds(65_536, 125), 300);
    let slow = VmmError::Driver(format!(
        "{SLOW_SNAPSHOT} 65536 MiB of memory took longer than 300 seconds"
    ));
    let text = plain_snapshot_error(&slow).unwrap();
    assert!(text.contains("65536 MiB of memory took longer than 300 seconds. A faster disk"));
    assert_eq!(
        plain_snapshot_error(&VmmError::Driver("/private/path".into())),
        None
    );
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
    exit_events: Option<Arc<reaper::ExitEvents>>,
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
                exit_events: None,
            }),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                Err(error)
            }
        }
    }

    fn reattach_pidfd(pidfd: OwnedFd) -> io::Result<Self> {
        Ok(Self {
            pidfd,
            child: None,
            exit_events: None,
        })
    }

    fn wait_exit_now(&self) -> io::Result<bool> {
        self.wait_exit(0)
    }

    fn wait_exit(&self, milliseconds: i32) -> io::Result<bool> {
        Self::wait_for_pidfd(&self.pidfd, milliseconds)
    }

    fn wait_for_pidfd(pidfd: &OwnedFd, milliseconds: i32) -> io::Result<bool> {
        let mut descriptor = libc::pollfd {
            fd: pidfd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        loop {
            match unsafe { libc::poll(&mut descriptor, 1, milliseconds) } {
                0 => return Ok(false),
                result if result > 0 => {
                    if descriptor.revents & (libc::POLLIN | libc::POLLHUP) != 0 {
                        return Ok(true);
                    }
                    return Err(io::Error::other("unexpected pidfd poll event"));
                }
                _ => {
                    let error = io::Error::last_os_error();
                    if error.kind() != io::ErrorKind::Interrupted {
                        return Err(error);
                    }
                }
            }
        }
    }

    fn watch(&mut self, events: Arc<reaper::ExitEvents>) -> io::Result<()> {
        events.watch(&self.pidfd)?;
        self.exit_events = Some(events);
        Ok(())
    }

    fn unwatch(&mut self) {
        if let Some(events) = self.exit_events.take() {
            events.unwatch(&self.pidfd);
        }
    }

    fn terminate(&mut self) -> io::Result<()> {
        if !self.wait_exit_now()? {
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
        self.unwatch();
        Ok(())
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.unwatch();
    }
}

fn check_spot_drain() -> Result<(), VmmError> {
    if Path::new("/run/paperplanes-spot-draining")
        .try_exists()
        .map_err(driver_error)?
    {
        return Err(VmmError::HostCapacity {
            resource: SPOT_INTERRUPTION,
            limit: 0,
            current: 0,
        });
    }
    Ok(())
}

fn lock_for_create<'a, T>(
    mutex: &'a Mutex<T>,
    check: CreateCheck<'_>,
) -> io::Result<MutexGuard<'a, T>> {
    if check.expires_at_us.is_none() {
        return mutex.lock().map_err(lock_io_error);
    }
    loop {
        let delay = check.io_timeout(Duration::from_millis(10))?;
        match mutex.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(TryLockError::WouldBlock) => thread::sleep(delay),
            Err(TryLockError::Poisoned(error)) => return Err(lock_io_error(error)),
        }
    }
}

fn retry<T>(
    timeout: Duration,
    interval: Duration,
    mut check: impl FnMut(Duration) -> io::Result<T>,
) -> io::Result<T> {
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
                    .min(interval),
            ),
        }
    }
}

fn prepare_guest_image(assets: &Path, guest: &Guest) -> Result<PreparedImage, VmmError> {
    if [&guest.image_ref, &guest.kernel_ref].iter().any(|name| {
        name.is_empty()
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
    }) {
        return Err(VmmError::Driver(
            "Firecracker image and kernel references must be local asset names".into(),
        ));
    }
    let (image, rootfs) = resolve_asset(assets, &guest.image_ref, "ext4").map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            VmmError::ImageNotInstalled(guest.image_ref.clone())
        } else {
            launch_asset_error(error)
        }
    })?;
    let (kernel, _) =
        resolve_asset(assets, &guest.kernel_ref, "vmlinux").map_err(launch_asset_error)?;
    let sidecar = image.with_extension("pp-guest");
    let agent_protocol = match open_launch_file(&sidecar) {
        Ok(file) => {
            let mut version = String::new();
            file.take(65)
                .read_to_string(&mut version)
                .map_err(launch_asset_error)?;
            if version.len() > 64 {
                return Err(launch_asset_error("guest protocol version is too long"));
            }
            version.trim().parse().map_err(launch_asset_error)?
        }
        Err(error)
            if error.kind() == io::ErrorKind::NotFound
                && fs::symlink_metadata(&sidecar)
                    .is_err_and(|error| error.kind() == io::ErrorKind::NotFound) =>
        {
            if is_bundled_rootfs(&rootfs).map_err(launch_asset_error)? {
                return Err(launch_asset_error(error));
            }
            0
        }
        Err(error) => return Err(launch_asset_error(error)),
    };
    Ok(PreparedImage {
        image_ref: image.to_string_lossy().into_owned(),
        kernel_ref: kernel.to_string_lossy().into_owned(),
        kernel_args: guest.kernel_args.clone(),
        agent_protocol,
        rootfs_sha256: None,
    })
}

fn is_bundled_rootfs(file: &File) -> io::Result<bool> {
    // The bundled ext4 image has the fixed UUID set by images/build-rootfs.sh.
    // Custom images that have never used the guest protocol can omit the sidecar.
    const BUNDLED_UUID: [u8; 16] = [
        0x00, 0xd9, 0x9c, 0x6c, 0x80, 0xfe, 0x49, 0x4a, 0xaf, 0x21, 0x37, 0xb3, 0x9d, 0xbb, 0x68,
        0x70,
    ];
    let mut superblock = [0; 0x78];
    match file.read_exact_at(&mut superblock, 1024) {
        Ok(()) => Ok(superblock[0x38..0x3a] == [0x53, 0xef] && superblock[0x68..] == BUNDLED_UUID),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
        Err(error) => Err(error),
    }
}

fn resolve_asset(directory: &Path, name: &str, extension: &str) -> io::Result<(PathBuf, File)> {
    let path = directory.join(format!("{name}.{extension}"));
    let file = open_launch_file(&path)?;
    Ok((path, file))
}

fn open_launch_file(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("launch asset must be a regular file"));
    }
    Ok(file)
}

fn launch_asset_error(error: impl std::fmt::Display) -> VmmError {
    tracing::debug!(%error, "could not read a sandbox launch file");
    VmmError::ImageUnusable
}

fn stage_kernel(
    from: &Path,
    to: &Path,
    assets: &launch_assets::LaunchAssets,
    check: CreateCheck<'_>,
) -> io::Result<()> {
    let source = assets.asset(from, check)?;
    match rootfs::link_base(&source, to) {
        Ok(()) => {
            tracing::debug!(target: "pp_create", asset = "kernel", staging = "hardlink");
            return Ok(());
        }
        // An upgrade can unlink a cached inode while an in-flight create still has it open.
        Err(error)
            if matches!(
                error.raw_os_error(),
                Some(
                    libc::EXDEV
                        | libc::EMLINK
                        | libc::EOPNOTSUPP
                        | libc::EPERM
                        | libc::ENOSYS
                        | libc::ENOENT
                )
            ) => {}
        Err(error) => return Err(error),
    }
    let target = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(to)?;
    let staging = if host::reflink(&source, &target)? {
        "reflink"
    } else {
        copy_file(
            &launch_assets::file_path(&source),
            to,
            "--reflink=never",
            check,
        )?;
        "copy"
    };
    target.set_permissions(fs::Permissions::from_mode(0o444))?;
    tracing::debug!(target: "pp_create", asset = "kernel", staging);
    Ok(())
}

fn copy_file(from: &Path, to: &Path, reflink: &str, check: CreateCheck<'_>) -> io::Result<()> {
    run_storage_command(
        Command::new("cp")
            .args([reflink, "--sparse=always", "--"])
            .arg(from)
            .arg(to),
        check,
    )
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

fn drive_count(config: &MachineConfig) -> u64 {
    if config.image.rootfs_sha256.is_some() {
        2
    } else {
        1
    }
}

struct WarmCapacity<'a> {
    reusable: u64,
    reclaimable: Vec<&'a Machine>,
    reserved_disk: u64,
    active: Vec<&'a Machine>,
}

fn warm_capacity<'a>(
    machines: &'a [(Uuid, Arc<Machine>, u64)],
    retained: u64,
    can_adopt: bool,
    idle: &HashMap<Uuid, warm::IdleCloneDisposition>,
) -> Result<WarmCapacity<'a>, VmmError> {
    let mut reusable = 0;
    let mut reclaimable = Vec::new();
    let mut reserved_disk = retained;
    let mut active = Vec::with_capacity(machines.len());
    for (id, machine, disk) in machines {
        // Reusing a prepared VM keeps its existing commitments.
        let disposition = idle.get(id);
        let adopt = can_adopt
            && disposition == Some(&warm::IdleCloneDisposition::Compatible)
            && machine.can_adopt()?;
        if adopt {
            reusable += 1;
        }
        if !adopt && machine.evictable(*id) {
            reclaimable.push(machine.as_ref());
        } else {
            active.push(machine.as_ref());
            reserved_disk += disk;
        }
    }
    Ok(WarmCapacity {
        reusable,
        reclaimable,
        reserved_disk,
        active,
    })
}

fn memory_after_eviction(
    mut memory: Memory,
    nodes: &mut [numa::Sample<'_>],
    measured: impl IntoIterator<Item = HashMap<u32, u64>>,
) -> Memory {
    let mut reclaimable = HashMap::<u32, u64>::new();
    for sample in measured {
        for (node, bytes) in sample {
            let current = reclaimable.entry(node).or_default();
            *current = current.saturating_add(bytes);
        }
    }
    let bytes = reclaimable
        .values()
        .copied()
        .fold(0u64, u64::saturating_add);
    memory.reclaim(bytes / MIB);
    for node in nodes {
        node.reclaim(&reclaimable);
    }
    memory
}

struct Placement<'a> {
    topology: &'a numa::Topology,
    cpus: u64,
    reserve: u64,
    policy: Oversubscription,
}

impl Placement<'_> {
    fn select<'a, Samples: AsRef<[numa::Sample<'a>]>>(
        &self,
        memory: &Memory,
        usage: &numa::Usage,
        numa_usage: &HashMap<u32, numa::Usage>,
        config: &MachineConfig,
        sample: impl FnOnce() -> io::Result<Samples>,
    ) -> Result<Option<u32>, VmmError> {
        memory.check(
            self.cpus,
            self.reserve,
            self.policy,
            &usage.total,
            &usage.profile,
            config,
        )?;
        let nodes = sample().map_err(driver_error)?;
        numa::choose(nodes.as_ref(), numa_usage, self.policy, config)
    }

    fn fitting_slots(
        &self,
        config: &MachineConfig,
        mut memory: Memory,
        mut usage: numa::Usage,
        mut nodes: Vec<numa::Sample<'_>>,
        mut numa_usage: HashMap<u32, numa::Usage>,
        ceiling: u64,
    ) -> u64 {
        let policy = self.policy;
        let charge = memory_mib(&config.resources);
        for slots in 0..ceiling {
            let Ok(node) = self.select(&memory, &usage, &numa_usage, config, || Ok(&nodes)) else {
                return slots;
            };
            let swap = memory.swap_mib(policy, config);
            usage.total.add(config, swap);
            usage.profile.add(config, swap);
            self.topology
                .charge(&mut numa_usage, node, config, swap, true);
            memory.project(charge, swap);
            for sample in &mut nodes {
                sample.charge(node, charge, swap);
            }
        }
        ceiling
    }
}

fn clear_jailer_devices(root: &File) -> io::Result<()> {
    // The jailer recreates its devices on every launch. Unlink only its
    // fixed device names after the previous process and cgroup are gone.
    let dev = match open_child_directory(root, c"dev") {
        Ok(dev) => dev,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for name in [c"kvm", c"urandom", c"userfaultfd", c"nitro_enclaves"] {
        unlink_at(&dev, name)?;
    }
    match open_child_directory(&dev, c"net") {
        Ok(net) => unlink_at(&net, c"tun"),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn matches_power_api(path: &str) -> bool {
    path == "/actions" || path == "/vm" || path.starts_with("/snapshot/")
}

fn active_sandboxes(machines: &HashMap<Uuid, Arc<Machine>>) -> u64 {
    machines
        .iter()
        .filter(|(id, vm)| {
            !vm.releases_compute() && (!vm.internal.load(Ordering::Acquire) || **id != vm.record.id)
        })
        .count() as u64
}

fn wake_reservations<'a>(
    machines: impl IntoIterator<Item = &'a Machine>,
    count: u32,
) -> Vec<&'a Machine> {
    let mut sleepers: Vec<_> = machines
        .into_iter()
        .filter(|vm| vm.releases_compute())
        .collect();
    sleepers.sort_unstable_by_key(|vm| {
        let resources = &vm.record.config.resources;
        std::cmp::Reverse((resources.memory_mb, resources.vcpu, vm.record.id))
    });
    sleepers.truncate(count as usize);
    sleepers
}

fn check_warm_slots<'a>(
    machines: impl Iterator<Item = &'a Machine>,
    config: &MachineConfig,
    profile: Option<&str>,
) -> Result<(), VmmError> {
    if let Some(profile) = profile
        && let Some(limit) = config.max_per_node
    {
        let current = machines
            .filter(|vm| !vm.releases_compute() && vm.warm_profile.as_deref() == Some(profile))
            .count() as u32;
        if current >= limit.get() {
            return Err(VmmError::HostCapacity {
                resource: WARM_PROFILE_SLOTS,
                limit: limit.get(),
                current,
            });
        }
    }
    Ok(())
}

fn create_commitments<'a>(
    topology: &numa::Topology,
    machines: impl IntoIterator<Item = &'a Machine>,
    config: &MachineConfig,
    reserve: Vec<&Machine>,
) -> (numa::Usage, HashMap<u32, numa::Usage>) {
    let (mut usage, mut by_node) = commitments(topology, machines, config);
    for vm in reserve {
        let record = &vm.record;
        usage.total.add(&record.config, record.swap_mib);
        topology.charge(
            &mut by_node,
            record.numa_node,
            &record.config,
            record.swap_mib,
            false,
        );
    }
    (usage, by_node)
}

fn commitments<'a>(
    topology: &numa::Topology,
    machines: impl IntoIterator<Item = &'a Machine>,
    config: &MachineConfig,
) -> (numa::Usage, HashMap<u32, numa::Usage>) {
    let mut usage = numa::Usage::default();
    let mut numa_usage = HashMap::new();
    for machine in machines {
        if machine.releases_compute() {
            continue;
        }
        let record = &machine.record;
        let existing = &record.config;
        let same_profile = matches_profile(config, existing);
        usage.total.add(existing, record.swap_mib);
        if same_profile {
            usage.profile.add(existing, record.swap_mib);
        }
        topology.charge(
            &mut numa_usage,
            record.numa_node,
            existing,
            record.swap_mib,
            same_profile,
        );
    }
    (usage, numa_usage)
}

fn disk_commitment_mib(
    machines: &HashMap<Uuid, Arc<Machine>>,
    snapshots: &AtomicU64,
    retained: &AtomicU64,
) -> u64 {
    snapshots.load(Ordering::Acquire)
        + retained.load(Ordering::Acquire)
        + machines
            .values()
            .map(|machine| {
                machine.reserved_disk_mib.load(Ordering::Acquire)
                    + machine.sleep_image_mib.load(Ordering::Acquire)
            })
            .sum::<u64>()
}

fn matches_profile(requested: &MachineConfig, existing: &MachineConfig) -> bool {
    requested.placement.as_ref().is_some_and(|requested| {
        // Records from earlier runtimes can leave the profile unidentified.
        // Until those VMs leave the node, charge them to every profile ceiling.
        existing
            .placement
            .as_ref()
            .is_none_or(|current| current.profile_id == requested.profile_id)
    })
}

fn snapshot_disk_mib(config: &MachineConfig) -> u64 {
    disk_mib(&config.resources) + u64::from(config.resources.memory_mb.get())
}

fn disk_mib(resources: &Resources) -> u64 {
    u64::from(resources.disk_mb.get()) + pp_profile::HOSTED_DISK_OVERHEAD_MIB
}

fn network_profile_limit(
    profile: &Profile,
    memory: &Memory,
    reserve: u64,
    policy: Oversubscription,
    cpus: u64,
    disk_slots: u64,
) -> u64 {
    let admission = &profile.admission;
    let policy = policy.with_ceilings(
        admission.cpu_oversubscription,
        admission.memory_oversubscription,
    );
    let charge = memory_mib(&profile.resources);
    let swappable =
        memory.backed_guest_mib(policy.memory, u64::from(profile.resources.memory_mb.get()));
    let usable = memory.total.saturating_sub(reserve);
    let memory_limit = if swappable > 0 {
        memory.memory_limit(reserve, policy.memory)
    } else {
        usable.min(memory.available.saturating_sub(reserve))
    };
    u64::from(admission.max_per_node.get())
        .min((cpus * u64::from(policy.cpu)) / u64::from(profile.resources.vcpu.get()))
        .min(memory_limit / charge)
        .min(usable / (charge - swappable))
        .min(disk_slots)
}

fn cleanup_snapshot_staging(snapshots: &Path) -> io::Result<()> {
    for entry in fs::read_dir(snapshots)? {
        let entry = entry?;
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with(backup::STAGING_PREFIX)
            && let Err(error) = fs::remove_file(entry.path())
        {
            tracing::warn!(%error, "could not clean up stale backup staging file");
        }
        if entry.file_name().to_string_lossy().parse::<Uuid>().is_ok()
            && !entry.path().join("snapshot.json").try_exists()?
        {
            fs::remove_dir_all(entry.path())?;
        }
    }
    Ok(())
}

fn host_cpu_model() -> io::Result<String> {
    fs::read_to_string("/proc/cpuinfo")?
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(key, _)| key.trim() == "model name")
        .map(|(_, value)| value.trim().to_owned())
        .ok_or_else(|| io::Error::other("cannot determine host CPU model"))
}

fn validate_machine_record(dir: &Path, id: Uuid, record: &MachineRecord) -> io::Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(metadata)
            if metadata.is_dir() && metadata.uid() == 0 && metadata.mode() & 0o022 == 0 => {}
        Ok(_) => return Err(io::Error::other(format!("invalid VM jail for {id}"))),
        Err(error) => return Err(error),
    }
    if record.id != id
        || record.root != dir.join("root")
        || record.slot >= MAX_SLOTS
        || record.uid != UID_BASE + u32::from(record.slot)
        || !record.network.matches_slot(record.slot)
    {
        return Err(io::Error::other(format!("invalid VM record for {id}")));
    }
    Ok(())
}

fn probe_survivor(record: &MachineRecord, cgroups: &Path) -> io::Result<FirecrackerPeer> {
    probe_peer(record, cgroups, Duration::from_secs(2), false)
}

// The process proves its identity even while a save keeps it from answering.
fn probe_saving_survivor(record: &MachineRecord, cgroups: &Path) -> io::Result<FirecrackerPeer> {
    // A guest loses its memory if this fails, so a passing problem gets time.
    retry(Duration::from_secs(1), Duration::from_millis(100), |_| {
        sleep::injected_probe_failure()?;
        probe_peer(record, cgroups, sleep::SAVING_PROBE, true)
    })
}

fn probe_peer(
    record: &MachineRecord,
    cgroups: &Path,
    timeout: Duration,
    may_be_busy: bool,
) -> io::Result<FirecrackerPeer> {
    let socket = record.root.join("api.sock");
    let peer = probe_firecracker_peer(&socket, record.uid, timeout, may_be_busy)?;
    let procs = fs::read_to_string(cgroups.join(record.id.to_string()).join("cgroup.procs"))?;
    let pids = procs
        .lines()
        .map(str::parse::<u32>)
        .collect::<Result<Vec<_>, _>>()
        .map_err(io::Error::other)?;
    let comm = fs::read_to_string(format!("/proc/{}/comm", peer.pid))?;
    if !pids.contains(&peer.pid) || comm.trim() != "firecracker" {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unexpected Firecracker peer identity",
        ));
    }
    Ok(peer)
}

fn cgroup_populated(path: &Path) -> io::Result<bool> {
    let events = fs::read_to_string(path.join("cgroup.events"))?;
    match events.lines().find(|line| line.starts_with("populated ")) {
        Some("populated 0") => Ok(false),
        Some("populated 1") => Ok(true),
        _ => Err(io::Error::other("invalid cgroup population state")),
    }
}

fn survivor_populated(cgroups: &Path, id: Uuid) -> io::Result<bool> {
    let path = cgroups.join(id.to_string());
    Ok(path.try_exists()? && cgroup_populated(&path)?)
}

fn adopted_disk_mib(record: &MachineRecord) -> io::Result<u64> {
    if record.reserved_disk_mib > 0 {
        return Ok(record.reserved_disk_mib);
    }
    let disk_budget = disk_mib(&record.config.resources);
    if record.config.image.rootfs_sha256.is_some() {
        return Ok(disk_budget);
    }
    Ok(disk_budget)
}

fn internet_rate_limit(logical_cpus: u64) -> serde_json::Value {
    // A 100 ms bucket smooths bursts. Per host CPU, allow 100 Mbit/s and
    // 12,500 frames/s per direction (800 Mbit/s and 100,000 frames/s on 8 CPUs).
    let limiter = json!({
        "bandwidth": {"size": logical_cpus * 1_250_000, "refill_time": 100},
        "ops": {"size": logical_cpus * 1_250, "refill_time": 100},
    });
    json!({"iface_id": "eth0", "rx_rate_limiter": limiter, "tx_rate_limiter": limiter})
}

#[test]
fn internet_interface_limits_scale_in_both_directions() {
    let starter = internet_rate_limit(8);
    assert_eq!(starter["rx_rate_limiter"], starter["tx_rate_limiter"]);
    assert_eq!(
        starter["rx_rate_limiter"]["bandwidth"],
        json!({"size": 10_000_000, "refill_time": 100})
    );
    assert_eq!(
        starter["rx_rate_limiter"]["ops"],
        json!({"size": 10_000, "refill_time": 100})
    );
    assert_eq!(
        internet_rate_limit(32)["tx_rate_limiter"]["bandwidth"]["size"],
        40_000_000
    );
}

fn recover_networks(
    host_network: &HostNetwork,
    instances: &Path,
    survivors: &AttachedInstances,
    departed: &[Uuid],
    rebooted: bool,
    logical_cpus: u64,
) -> io::Result<()> {
    if rebooted || survivors.is_empty() {
        // Startup has proved that no VM can use the old firewall. Remove
        // stale links before replacing it, including a partial table left
        // behind by an interrupted startup.
        host_network.remove_orphans()?;
        host_network.install()?;
        host_network.verify_survivor_networks(&[], &[], false)?;
        return Ok(());
    }
    // Fence the whole cohort before reading shared state or attempting
    // repairs. A per-sandbox error must not leave a later link open.
    let mut failure = None;
    let waking: HashSet<_> = survivors
        .iter()
        .filter_map(|(_, record, peer)| {
            match sleep::reattaches_wake(&instances.join(record.id.to_string())) {
                Ok(true) => {
                    if let Err(error) = fence_surviving_link(host_network, record, peer) {
                        failure.get_or_insert(error);
                    }
                    Some(record.id)
                }
                Ok(false) => None,
                Err(error) => {
                    failure.get_or_insert(error);
                    Some(record.id)
                }
            }
        })
        .collect();
    let mut internet = Vec::new();
    for (_, record, peer) in survivors {
        if recovery_egress(record).mode != pp_profile::EgressMode::Internet {
            continue;
        }
        if record.owner == Some(MachineOwner::Internal) {
            // An older runtime could open egress while booting a temporary
            // template. Idle clones already start closed and can be adopted.
            if record.warm_profile.is_none()
                && let Err(error) = fence_surviving_link(host_network, record, peer)
            {
                failure.get_or_insert(error);
            }
            continue;
        }
        if record.clone_initialized != Some(false)
            && record.network.internet_guard_matches(host_network)
        {
            internet.push((record, peer, false));
        } else {
            match fence_surviving_link(host_network, record, peer) {
                Ok(true) => internet.push((record, peer, true)),
                Ok(false) => {}
                Err(error) => {
                    failure.get_or_insert(error);
                }
            }
        }
    }
    let orphans = match (|| {
        if !host_network.has_firewall()? {
            return Err(io::Error::other(
                "missing shared firewall for surviving VMs",
            ));
        }
        let mut departed_networks = Vec::new();
        for id in departed {
            let jail = instances.join(id.to_string());
            match read_json::<MachineRecord>(&jail.join("vm.json")) {
                Ok(record) => {
                    validate_machine_record(&jail, *id, &record)?;
                    departed_networks.push(record.network);
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        let networks: Vec<_> = survivors
            .iter()
            .map(|(_, record, _)| &record.network)
            .collect();
        for (_, record, peer) in survivors {
            record
                .network
                .restore_namespace(&peer.network_namespace()?)?;
            if waking.contains(&record.id) {
                record
                    .network
                    .clear_interrupted_restore_probe(host_network)?;
            }
            if recovery_egress(record).mode == pp_profile::EgressMode::Internet {
                record.network.check_namespace_firewall(host_network)?;
            }
        }
        // All populated VM cgroups were verified. Unclaimed prepared network
        // stacks can survive a crash, but no surviving VM can own one of them.
        host_network.verify_survivor_networks(&networks, &departed_networks, true)
    })() {
        Ok(orphans) => orphans,
        Err(error) => {
            // A per-sandbox forward guard cannot replace the shared input
            // and forwarding restrictions. Disconnect even previously
            // confirmed links while the shared firewall cannot be trusted.
            for (_, record, peer) in survivors {
                if let Err(fence_error) = fence_surviving_link(host_network, record, peer) {
                    tracing::warn!(sandbox = %record.id, %fence_error, "could not fence sandbox after shared network recovery failed");
                    failure.get_or_insert(fence_error);
                }
            }
            return Err(failure.unwrap_or(error));
        }
    };
    let off_policies = network::OffPolicyCache::default();
    for (_, record, peer) in survivors {
        let mut egress = recovery_egress(record);
        if egress.mode == pp_profile::EgressMode::Internet {
            continue;
        }
        if record.owner != Some(MachineOwner::Internal)
            && record.warm_profile.is_some()
            && record.clone_initialized.is_none()
            && !record
                .network
                .closed_policy_matches(host_network, egress, &off_policies)
        {
            // Older Off clones had no completion marker. Their finalized
            // live rules are evidence of initialization; missing rules aren't.
            egress = &CLOSED_WARM_EGRESS;
        }
        let idle_clone =
            record.owner == Some(MachineOwner::Internal) && record.warm_profile.is_some();
        if let Err(error) = record.network.recover_closed_policy(
            host_network,
            egress,
            idle_clone,
            !waking.contains(&record.id),
            &off_policies,
            || fence_surviving_link(host_network, record, peer),
        ) {
            tracing::warn!(sandbox = %record.id, %error, "could not recover closed sandbox firewall");
            failure.get_or_insert(error);
        }
    }
    for (record, peer, repair) in internet {
        let recovered = (|| {
            if record.clone_initialized == Some(false) {
                return Ok(());
            }
            if record.warm_profile.is_some() && record.clone_initialized.is_none() {
                if !record.network.legacy_clone_egress_open(host_network) {
                    fence_surviving_link(host_network, record, peer)?;
                    return Ok(());
                }
                let mut verified = record.clone();
                verified.clone_initialized = Some(true);
                write_json(
                    &instances.join(record.id.to_string()).join("vm.json"),
                    &verified,
                )?;
            }
            // Namespace bind mounts may only become visible after shared
            // recovery. A confirmed host guard can protect the link until then.
            let repair = if !repair && !record.network.internet_namespace_matches(host_network) {
                if !fence_surviving_link(host_network, record, peer)? {
                    return Ok(());
                }
                true
            } else {
                repair
            };
            record.network.recover_internet_guard(
                host_network,
                &record.config.egress,
                repair,
                !waking.contains(&record.id),
                || {
                    // A Firecracker that saves cannot answer. This limit is
                    // set when the save has ended, before the guest runs.
                    if sleep::save_interrupted(&instances.join(record.id.to_string()))? {
                        return Ok(());
                    }
                    api(
                        &record.root.join("api.sock"),
                        record.uid,
                        "PATCH",
                        Network::API_PATH,
                        internet_rate_limit(logical_cpus),
                        CreateCheck::default(),
                        Duration::from_secs(5),
                    )
                    .map(drop)
                },
            )
        })();
        if let Err(error) = recovered {
            match fence_surviving_link(host_network, record, peer) {
                Err(fence_error) => {
                    failure.get_or_insert(fence_error);
                }
                // A waking sandbox rebuilds its policy before its link opens.
                Ok(_) if network::internet_admission_error(&error).is_some() => {
                    tracing::warn!(sandbox = %record.id, %error, "sandbox internet remains fenced due to host internet capacity");
                }
                Ok(_) => {
                    tracing::warn!(sandbox = %record.id, %error, "could not recover sandbox internet");
                    failure.get_or_insert(error);
                }
            }
        }
    }
    let cleanup = orphans.remove(host_network);
    failure.map_or(cleanup, Err)
}

fn fence_surviving_link(
    host: &HostNetwork,
    record: &MachineRecord,
    peer: &FirecrackerPeer,
) -> io::Result<bool> {
    record.network.fence_host_link(host, || {
        leases::signal_exit(&peer.pidfd)?;
        if !Process::wait_for_pidfd(&peer.pidfd, 3000)? {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Firecracker did not exit",
            ));
        }
        Ok(())
    })
}

// Inventory can fail before it has a trustworthy record or API peer for
// every live VM. Use host-side link identity on that error path.
fn fence_inventory_error<T>(
    inventory: io::Result<T>,
    fence: impl FnOnce() -> io::Result<()>,
) -> io::Result<T> {
    inventory.map_err(|error| match fence() {
        Ok(()) => error,
        Err(fence) => io::Error::other(format!("{error}; managed network fencing failed: {fence}")),
    })
}

type AttachedInstances = Vec<(Uuid, MachineRecord, FirecrackerPeer)>;

fn startup_inventory(
    instances: &Path,
    cgroups: &Path,
    cohort: Option<&[Survivor]>,
    rebooted: bool,
    excluded_jails: &HashSet<Uuid>,
) -> io::Result<(AttachedInstances, Vec<Uuid>)> {
    let expected: HashMap<_, _> = cohort
        .into_iter()
        .flatten()
        .map(|entry| (entry.instance_id, entry.sandbox_id))
        .collect();
    let mut ids: std::collections::BTreeSet<_> = expected.keys().copied().collect();
    ids.extend(vm_entries(instances)?.into_iter().map(|(id, _)| id));
    for entry in fs::read_dir(cgroups)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let name = entry.file_name();
        if let Some(id) = name.to_str().and_then(|name| name.parse::<Uuid>().ok())
            && !id.is_nil()
            && name == id.to_string().as_str()
        {
            ids.insert(id);
        } else if cgroup_populated(&entry.path())? {
            return Err(io::Error::other(format!(
                "unrecognized populated VM cgroup {}",
                entry.path().display()
            )));
        }
    }
    let mut slots = HashSet::new();
    let mut logical = HashSet::new();
    let mut survivors = Vec::new();
    let mut departed = Vec::new();
    for physical in ids {
        if excluded_jails.contains(&physical) {
            if expected.contains_key(&physical) {
                return Err(io::Error::other(format!(
                    "upgrade survivor {physical} has a missing or unreadable record"
                )));
            }
            continue;
        }
        let jail = instances.join(physical.to_string());
        let populated = survivor_populated(cgroups, physical)?;
        if sleep::keeps_jail(&jail)? && !(populated && sleep::returns_at_startup(&jail)?) {
            if expected.contains_key(&physical) || populated {
                return Err(io::Error::other(format!(
                    "parked VM {physical} conflicts with live inventory"
                )));
            }
            continue;
        }
        if !populated {
            departed.push(physical);
            continue;
        }
        if rebooted {
            return Err(io::Error::other(format!(
                "VM {physical} is live despite a changed host boot ID"
            )));
        }
        let path = jail.join("vm.json");
        let mut record: MachineRecord = read_json(&path).map_err(|error| {
            io::Error::other(format!(
                "could not read the live VM record for {physical}: {error}"
            ))
        })?;
        validate_machine_record(&jail, physical, &record)?;
        if let Some(sandbox) = retained::hosted_lease_sandbox(&jail)? {
            if record
                .owner
                .is_some_and(|owner| owner != MachineOwner::Sandbox(sandbox))
            {
                return Err(io::Error::other(format!(
                    "hosted lease owner does not match VM {physical}"
                )));
            }
            // The node lock excludes the previous lease owner. Give its
            // watchdog time to fence compute. If it died too, finish fencing.
            let deadline = Instant::now() + Duration::from_secs(2);
            while survivor_populated(cgroups, physical)? {
                if Instant::now() >= deadline {
                    host::remove_cgroup_at(&cgroups.join(physical.to_string()))?;
                    tracing::warn!(
                        sandbox = %sandbox, instance = %physical, "fenced abandoned hosted compute"
                    );
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
            departed.push(physical);
            continue;
        }
        let probed = if sleep::save_interrupted(&jail)? {
            probe_saving_survivor(&record, cgroups)
        } else {
            probe_survivor(&record, cgroups)
        };
        let peer = match probed {
            Ok(peer) => peer,
            Err(_) if !survivor_populated(cgroups, physical)? => {
                if !sleep::keeps_jail(&jail)? {
                    departed.push(physical);
                }
                continue;
            }
            Err(error) => {
                return Err(io::Error::other(format!(
                    "could not verify live VM {physical}: {error}"
                )));
            }
        };
        let expected_sandbox = expected.get(&physical).copied();
        let id = match (record.owner, expected_sandbox) {
            (Some(MachineOwner::Internal), None) => physical,
            (Some(MachineOwner::Sandbox(id)), expected)
                if !id.is_nil() && (cohort.is_none() || expected == Some(id)) =>
            {
                id
            }
            (None, Some(id)) => {
                // A validated installer handoff can supply the logical identity
                // for an older record. Persist it before the handoff is retired.
                record.owner = Some(MachineOwner::Sandbox(id));
                write_json(&path, &record)?;
                id
            }
            _ => {
                return Err(io::Error::other(format!(
                    "unverified sandbox ownership for live VM {physical}"
                )));
            }
        };
        if !slots.insert(record.slot) || !logical.insert(id) {
            return Err(io::Error::other(
                "duplicate live VM slot or sandbox identity",
            ));
        }
        survivors.push((id, record, peer));
    }
    Ok((survivors, departed))
}

fn vm_entries(directory: &Path) -> io::Result<Vec<(Uuid, PathBuf)>> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if let Ok(id) = entry.file_name().to_string_lossy().parse::<Uuid>() {
            entries.push((id, entry.path()));
        }
    }
    Ok(entries)
}

fn cleanup_parallel<T: Sync>(
    entries: &[T],
    remove: impl Fn(&T) -> io::Result<()> + Sync,
) -> io::Result<()> {
    if entries.len() <= 1 {
        return entries.iter().try_for_each(remove);
    }
    thread::scope(|scope| {
        let chunk = entries.len().div_ceil(STARTUP_CLEANUP_WORKERS);
        let workers: Vec<_> = entries
            .chunks(chunk)
            .map(|batch| {
                let remove = &remove;
                scope.spawn(move || {
                    let mut result = Ok(());
                    for entry in batch {
                        result = remove(entry).and(result);
                    }
                    result
                })
            })
            .collect();
        let mut result = Ok(());
        for worker in workers {
            result = worker
                .join()
                .unwrap_or_else(|_| Err(io::Error::other("node cleanup worker panicked")))
                .and(result);
        }
        result
    })
}

fn remove_jail(dir: &Path, id: Uuid, host_network: Option<&HostNetwork>) -> io::Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(metadata)
            if metadata.is_dir() && metadata.uid() == 0 && metadata.mode() & 0o022 == 0 => {}
        Ok(_) => return Err(io::Error::other(format!("invalid VM jail for {id}"))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return delete_jail_directory(dir),
        Err(error) => return Err(error),
    }
    match read_json::<MachineRecord>(&dir.join("vm.json")) {
        Ok(record)
            if record.id == id
                && record.root == dir.join("root")
                && record.slot < MAX_SLOTS
                && record.uid == UID_BASE + u32::from(record.slot)
                && record.network.matches_slot(record.slot) =>
        {
            if let Some(host_network) = host_network {
                record.network.remove(host_network)?;
            }
        }
        Err(error)
            if error.kind() == io::ErrorKind::NotFound
                && record_recovery::disk_charge(dir) == Some(0) => {}
        _ => return Err(io::Error::other(format!("invalid VM record for {id}"))),
    }
    delete_jail_directory(dir)
}

fn delete_jail_directory(dir: &Path) -> io::Result<()> {
    let tombstone = dir.with_extension("deleting");
    let parent = File::open(dir.parent().expect("VM directory has a parent"))?;
    // The jails of template VMs are deleted here too.
    #[cfg(test)]
    let hosted = retained::hosted_lease_sandbox(dir).is_ok_and(|id| id.is_some());
    #[cfg(test)]
    if hosted {
        sleep::checkpoint_test_fault("delete_stopped");
    }
    match fs::rename(dir, &tombstone) {
        Ok(()) => {
            parent.sync_all()?;
            #[cfg(test)]
            if hosted {
                sleep::checkpoint_test_fault("delete_renamed");
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    match fs::remove_dir_all(tombstone) {
        Ok(()) => parent.sync_all(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn cleanup_deleted_jails(instances: &Path) -> io::Result<()> {
    for entry in fs::read_dir(instances)? {
        let entry = entry?;
        let name = entry.file_name();
        if let Some(id) = name
            .to_str()
            .and_then(|name| name.strip_suffix(".deleting"))
            && id.parse::<Uuid>().is_ok()
            && let Err(error) = fs::remove_dir_all(entry.path())
        {
            tracing::warn!(path = %entry.path().display(), %error, "could not remove deleted VM jail");
        }
    }
    File::open(instances)?.sync_all()
}

fn driver_error(error: io::Error) -> VmmError {
    network::internet_admission_error(&error).unwrap_or_else(|| VmmError::Driver(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_keeps_a_snapshot_that_it_cannot_check() {
        let snapshots = tempfile::tempdir().unwrap();
        let [kept, unfinished] =
            [(); 2].map(|()| snapshots.path().join(Uuid::new_v4().to_string()));
        fs::create_dir(&kept).unwrap();
        // A lookup that fails says nothing about whether the file is there.
        std::os::unix::fs::symlink("snapshot.json", kept.join("snapshot.json")).unwrap();
        assert!(cleanup_snapshot_staging(snapshots.path()).is_err());
        assert!(kept.exists());
        fs::remove_dir_all(&kept).unwrap();
        fs::create_dir(&unfinished).unwrap();
        cleanup_snapshot_staging(snapshots.path()).unwrap();
        assert!(!unfinished.exists());
    }

    #[test]
    fn missing_profile_image_mapping_distinguishes_other_asset_errors() {
        let assets = tempfile::tempdir().unwrap();
        let assets = assets.path();
        let mut guest = Guest {
            image_ref: "browser-rootfs".into(),
            kernel_ref: "linux-x86_64".into(),
            kernel_args: Vec::new(),
        };
        let rootfs = assets.join("browser-rootfs.ext4");
        fs::write(&rootfs, []).unwrap();
        assert!(matches!(
            prepare_guest_image(assets, &guest),
            Err(VmmError::ImageUnusable)
        ));

        guest.image_ref = "../browser-rootfs".into();
        assert!(matches!(
            prepare_guest_image(assets, &guest),
            Err(VmmError::Driver(message))
                if message == "Firecracker image and kernel references must be local asset names"
        ));

        guest.image_ref = "loop".into();
        std::os::unix::fs::symlink("loop.ext4", assets.join("loop.ext4")).unwrap();
        assert_eq!(
            resolve_asset(assets, &guest.image_ref, "ext4")
                .unwrap_err()
                .raw_os_error(),
            Some(libc::ELOOP),
        );
        assert!(matches!(
            prepare_guest_image(assets, &guest),
            Err(VmmError::ImageUnusable)
        ));

        fs::remove_file(rootfs).unwrap();
        fs::write(assets.join("linux-x86_64.vmlinux"), []).unwrap();
        guest.image_ref = "browser-rootfs".into();
        let error = prepare_guest_image(assets, &guest).unwrap_err();
        assert!(matches!(&error, VmmError::ImageNotInstalled(name) if name == "browser-rootfs"));
        assert_eq!(
            error.to_string(),
            "guest image 'browser-rootfs' is not installed",
        );
        guest.kernel_ref = "../vmlinux".into();
        assert!(matches!(
            prepare_guest_image(assets, &guest),
            Err(VmmError::Driver(_))
        ));
    }

    #[test]
    fn bundled_image_requires_a_readable_protocol_sidecar() {
        let assets = tempfile::tempdir().unwrap();
        let assets = assets.path();
        let guest = Guest {
            image_ref: "agent-rootfs".into(),
            kernel_ref: "linux-x86_64".into(),
            kernel_args: Vec::new(),
        };
        let image = assets.join("agent-rootfs.ext4");
        let sidecar = assets.join("agent-rootfs.pp-guest");
        fs::write(assets.join("linux-x86_64.vmlinux"), []).unwrap();
        fs::write(&image, []).unwrap();
        assert_eq!(
            prepare_guest_image(assets, &guest).unwrap().agent_protocol,
            0
        );

        // The ext4 UUID set by images/build-rootfs.sh.
        let file = File::create(&image).unwrap();
        file.write_all_at(&[0x53, 0xef], 1024 + 0x38).unwrap();
        let uuid = include_str!("../../../images/build-rootfs.sh")
            .lines()
            .find_map(|line| line.strip_prefix("uuid="))
            .unwrap()
            .parse::<Uuid>()
            .unwrap();
        file.write_all_at(uuid.as_bytes(), 1024 + 0x68).unwrap();
        assert!(matches!(
            prepare_guest_image(assets, &guest),
            Err(VmmError::ImageUnusable)
        ));
        fs::write(&sidecar, b"broken").unwrap();
        assert!(matches!(
            prepare_guest_image(assets, &guest),
            Err(VmmError::ImageUnusable)
        ));
        fs::remove_file(&sidecar).unwrap();
        std::os::unix::fs::symlink("absent", &sidecar).unwrap();
        assert!(matches!(
            prepare_guest_image(assets, &guest),
            Err(VmmError::ImageUnusable)
        ));
        fs::remove_file(&sidecar).unwrap();
        fs::write(&sidecar, b"7\n").unwrap();
        assert_eq!(
            prepare_guest_image(assets, &guest).unwrap().agent_protocol,
            7
        );
    }

    use pp_guest::ExecTimings;

    #[test]
    fn interrupted_delete_is_outside_live_inventory_and_is_finished() {
        let root = tempfile::tempdir().unwrap();
        let jail = root.path().join(Uuid::new_v4().to_string());
        let tombstone = jail.with_extension("deleting");
        fs::create_dir(&tombstone).unwrap();
        fs::write(tombstone.join("sleep.json"), b"partially removed jail").unwrap();
        assert!(vm_entries(root.path()).unwrap().is_empty());
        cleanup_deleted_jails(root.path()).unwrap();
        assert!(!tombstone.exists());
    }

    #[test]
    fn stale_cleanup_overlaps_and_joins_all_workers_before_returning_an_error() {
        let entered = AtomicUsize::new(0);
        let finished = AtomicUsize::new(0);
        let result = cleanup_parallel(&[0, 1], |entry| {
            entered.fetch_add(1, Ordering::AcqRel);
            let deadline = Instant::now() + Duration::from_secs(3);
            while entered.load(Ordering::Acquire) < 2 {
                assert!(Instant::now() < deadline, "cleanup was serialized");
                thread::sleep(Duration::from_millis(5));
            }
            finished.fetch_add(1, Ordering::AcqRel);
            if *entry == 0 {
                return Err(io::Error::other("stale resource still busy"));
            }
            Ok(())
        });
        assert_eq!(result.unwrap_err().to_string(), "stale resource still busy");
        assert_eq!(finished.load(Ordering::Acquire), 2);
    }

    #[test]
    fn staging_deadline_expires_while_another_create_owns_the_cache() {
        let cache = Mutex::new(());
        let busy = cache.lock().unwrap();
        let cancelled = AtomicBool::new(false);
        let check = CreateCheck::new(&cancelled, crate::create_clock_us() + 25_000);
        assert!(
            lock_for_create(&cache, check)
                .unwrap_err()
                .to_string()
                .contains("deadline expired")
        );
        drop(busy);
        assert!(lock_for_create(&cache, CreateCheck::default()).is_ok());
    }

    #[test]
    fn record_interrupted_before_rename_keeps_the_last_complete_value() {
        struct Interrupted;
        impl Serialize for Interrupted {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                use serde::ser::{Error, SerializeSeq};
                let mut fields = serializer.serialize_seq(None)?;
                fields.serialize_element(&"incomplete")?;
                Err(S::Error::custom("interrupted write"))
            }
        }

        let directory = tempfile::tempdir().unwrap();
        let record = directory.path().join("vm.json");
        assert!(write_json(&record, &Interrupted).is_err());
        assert!(!record.exists());
        assert!(directory.path().join("vm.tmp").exists());

        write_json(&record, &"prior record").unwrap();
        assert!(write_json(&record, &Interrupted).is_err());
        assert_eq!(read_json::<String>(&record).unwrap(), "prior record");
        write_json(&record, &"replacement").unwrap();
        assert_eq!(read_json::<String>(&record).unwrap(), "replacement");
        assert!(!directory.path().join("vm.tmp").exists());
    }

    #[test]
    fn on_disk_records_without_placement_count_against_a_profile_ceiling() {
        let directory = tempfile::tempdir().unwrap();
        let profile = pp_profile::built_in_profiles().unwrap().remove(0);
        let id = Uuid::new_v4();
        let mut record = MachineRecord {
            swap_mib: 0,
            numa_node: None,
            id,
            slot: 0,
            uid: UID_BASE,
            root: directory.path().to_owned(),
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
            owner: None,
            clone_initialized: None,
            warm_profile: None,
        };
        let mut serialized = serde_json::to_value(&record).unwrap();
        serialized.as_object_mut().unwrap().remove("swap_mib");
        let path = directory.path().join("vm.json");
        write_json(&path, &serialized).unwrap();
        let legacy: MachineRecord = read_json(&path).unwrap();
        assert_eq!(legacy.swap_mib, 0);
        assert_eq!(legacy.numa_node, None);
        assert!(legacy.config.placement.is_none());
        record.numa_node = Some(3);
        write_json(&path, &record).unwrap();
        assert_eq!(
            read_json::<MachineRecord>(&path).unwrap().numa_node,
            Some(3)
        );
        let mut placement = crate::Placement::from(&profile);
        placement.cpu_oversubscription = Some(1);
        record.config.placement = Some(placement);
        assert!(matches_profile(&record.config, &legacy.config));
        let mut commitment = Commitment::default();
        commitment.add(&legacy.config, legacy.swap_mib);
        let memory = Memory {
            total: 16_384,
            available: 16_384,
            swap: 0,
            swap_free: 0,
            pressure: false,
        };
        assert!(matches!(
            memory.check(
                1,
                0,
                Oversubscription { cpu: 2, memory: 1 },
                &commitment,
                &commitment,
                &record.config
            ),
            Err(VmmError::HostCapacity {
                resource: "profile vCPU",
                limit: 1,
                current: 1
            })
        ));
    }

    #[test]
    fn network_pool_size_covers_a_hundred_creates_when_host_capacity_allows() {
        let mut profile = pp_profile::built_in_profiles().unwrap().remove(0);
        profile.resources.vcpu = 2_u16.try_into().unwrap();
        profile.resources.memory_mb = 2048_u32.try_into().unwrap();
        profile.resources.disk_mb = 4096_u32.try_into().unwrap();
        profile.admission.max_per_node = 100_u32.try_into().unwrap();
        let mut memory = Memory {
            total: 380_000,
            available: 380_000,
            swap: 0,
            swap_free: 0,
            pressure: false,
        };
        let policy = Oversubscription { cpu: 4, memory: 1 };
        assert_eq!(
            network_profile_limit(&profile, &memory, 0, policy, 96, 155),
            100
        );
        assert_eq!(
            network_profile_limit(&profile, &memory, 0, Oversubscription::default(), 96, 155),
            48
        );
        assert_eq!(
            network_profile_limit(&profile, &memory, 0, policy, 96, 31),
            31
        );
        memory.available = 67 * 2816;
        assert_eq!(
            network_profile_limit(&profile, &memory, 0, policy, 96, 155),
            67
        );
    }

    #[test]
    fn a_second_admit_keeps_a_request_that_already_started() {
        let directory = tempfile::tempdir().unwrap();
        let process = Process::new(Command::new("sleep").arg("30").spawn().unwrap()).unwrap();
        let machine = test_machine_with_process(directory.path(), process);
        machine
            .guest_operations
            .store(sleep::BLOCK_GUESTS, Ordering::Release);
        machine.admit_guests();
        let request = machine.claim_guest(None).unwrap();
        machine.admit_guests();
        assert_eq!(machine.guest_operations.load(Ordering::Acquire), 1);
        drop(request);
        assert!(machine.claim_guest(None).is_ok());
        machine.terminate_process().unwrap();
    }

    #[test]
    fn create_capacity_keeps_resources_for_a_parked_wake() {
        let directory = tempfile::tempdir().unwrap();
        let process = Process::new(Command::new("true").spawn().unwrap()).unwrap();
        let sleeper = test_machine_with_process(directory.path(), process);
        sleeper.sleep_phase.store(2, Ordering::Release);
        let config = &sleeper.record.config;
        let (usage, _) = create_commitments(
            &numa::Topology::default(),
            [&sleeper],
            config,
            wake_reservations([&sleeper], 1),
        );
        assert_eq!(usage.total.memory, memory_mib(&config.resources));
        assert_eq!(usage.profile.memory, 0);
    }

    pub(super) fn test_machine_with_process(directory: &Path, process: Process) -> Machine {
        let profile = pp_profile::built_in_profiles().unwrap().remove(0);
        let id = Uuid::new_v4();
        Machine {
            directory: directory.to_owned(),
            record: MachineRecord {
                swap_mib: 0,
                numa_node: None,
                id,
                slot: 0,
                uid: unsafe { libc::geteuid() },
                root: directory.join("root"),
                network: Network::new(id, 0),
                config: MachineConfig {
                    placement: None,
                    image: crate::FakeVmm::default()
                        .prepare_image(&profile.guest)
                        .unwrap(),
                    resources: profile.resources,
                    max_per_node: None,
                    egress: profile.egress,
                    readiness: profile.readiness,
                },
                disk_rate_limit: None,
                reserved_disk_mib: 0,
                owner: None,
                clone_initialized: None,
                warm_profile: None,
            },
            process: Mutex::new(Some(process)),
            lifecycle: Mutex::new(()),
            sleep_lease_updates: Mutex::new(()),
            guest_operations: AtomicUsize::new(0),
            sleep_phase: std::sync::atomic::AtomicU8::new(0),
            sleep_demand: std::sync::atomic::AtomicU8::new(0),
            wake_ready: AtomicBool::new(false),
            finishing_save: AtomicBool::new(false),
            idle_sleep_cancelled: Mutex::new(0),
            reserved_disk_mib: AtomicU64::new(0),
            sleep_image_mib: AtomicU64::new(0),
            away: Mutex::new(None),
            verified_sleep_image: Mutex::new(None),
            anonymous_sleep_memory: AtomicBool::new(false),
            sleep_base: Mutex::new(None),
            sleep_saves_all_memory: AtomicBool::new(false),
            slow_repeat_sleep: Mutex::new(None),
            sleep_unreadable: Mutex::new(None),
            retain_disk: AtomicBool::new(false),
            hosted: AtomicBool::new(false),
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
            warm_profile: None,
            idle_warm: AtomicBool::new(false),
            recovered_internal: false,
            recovered_internal_paused: false,
            updated_disk_rate_limit: Mutex::new(None),
            on_wake: Default::default(),
            sleep_drops_memory: AtomicBool::new(false),
        }
    }

    pub(super) fn agent_config() -> MachineConfig {
        let profile = pp_profile::built_in_profiles()
            .unwrap()
            .into_iter()
            .find(|profile| profile.id == "agent")
            .unwrap();
        MachineConfig {
            placement: Some((&profile).into()),
            image: crate::FakeVmm::default()
                .prepare_image(&profile.guest)
                .unwrap(),
            resources: profile.resources,
            max_per_node: Some(profile.admission.max_per_node),
            egress: profile.egress,
            readiness: profile.readiness,
        }
    }

    #[test]
    fn full_host_is_rejected_before_a_failing_numa_read() {
        let topology = numa::Topology::default();
        let placement = Placement {
            topology: &topology,
            cpus: 8,
            reserve: 2_048,
            policy: Oversubscription::default(),
        };
        let memory = Memory {
            total: 15_700,
            available: 15_700,
            swap: 0,
            swap_free: 0,
            pressure: false,
        };
        let config = agent_config();
        let usage = numa::Usage {
            total: Commitment {
                vcpus: 8,
                ..Commitment::default()
            },
            ..numa::Usage::default()
        };
        let sampled = std::cell::Cell::new(false);
        let sample = || -> io::Result<Vec<numa::Sample<'_>>> {
            sampled.set(true);
            Err(io::Error::other("NUMA statistics unavailable"))
        };
        assert!(matches!(
            placement.select(&memory, &usage, &HashMap::new(), &config, sample),
            Err(VmmError::HostCapacity {
                resource: "vCPU",
                current: 8,
                ..
            })
        ));
        assert!(!sampled.get());
        assert!(matches!(
            placement.select(
                &memory,
                &numa::Usage::default(),
                &HashMap::new(),
                &config,
                sample
            ),
            Err(VmmError::Driver(_))
        ));
        assert!(sampled.get());
    }

    #[test]
    fn total_slots_use_the_swap_backed_commitment_budget() {
        let topology = numa::Topology::default();
        let policy = Oversubscription { cpu: 1, memory: 2 };
        let placement = Placement {
            topology: &topology,
            cpus: 8,
            reserve: 2_048,
            policy,
        };
        let memory = Memory {
            total: 8_192,
            available: 512,
            swap: 8_192,
            swap_free: 0,
            pressure: true,
        };
        let config = agent_config();
        assert_eq!(memory_mib(&config.resources), 1_728);
        let fit = |memory| {
            placement.fitting_slots(
                &config,
                memory,
                numa::Usage::default(),
                Vec::new(),
                HashMap::new(),
                8,
            )
        };
        assert_eq!(
            memory.memory_limit(placement.reserve, policy.memory),
            12_288
        );
        assert_eq!(fit(memory.uncommitted(placement.reserve, policy)), 7);
        assert_eq!(fit(memory), 0);
    }

    #[test]
    fn guided_density_uses_usable_memory_and_the_full_vm_charge() {
        let topology = numa::Topology::default();
        let config = agent_config();
        assert_eq!(memory_mib(&config.resources), 1_728);
        for (cpus, total, expected) in [(8, 15_700, 7), (16, 31_549, 16)] {
            let placement = Placement {
                topology: &topology,
                cpus,
                reserve: 2_048,
                policy: Oversubscription::default(),
            };
            let memory = Memory {
                total,
                available: total,
                swap: 0,
                swap_free: 0,
                pressure: false,
            };
            assert_eq!(
                placement.fitting_slots(
                    &config,
                    memory,
                    numa::Usage::default(),
                    Vec::new(),
                    HashMap::new(),
                    16,
                ),
                expected
            );
        }
    }

    #[test]
    fn physical_headroom_credits_only_resident_anon_from_evicted_clones() {
        let profile = pp_profile::built_in_profiles()
            .unwrap()
            .into_iter()
            .find(|profile| profile.id == "agent")
            .unwrap();
        let config = MachineConfig {
            placement: None,
            image: crate::FakeVmm::default()
                .prepare_image(&profile.guest)
                .unwrap(),
            resources: profile.resources,
            max_per_node: None,
            egress: profile.egress,
            readiness: profile.readiness,
        };
        let topology = numa::Topology::default();
        let placement = Placement {
            topology: &topology,
            cpus: 8,
            reserve: 2_048,
            policy: Oversubscription::default(),
        };
        let memory = Memory {
            total: 15_700,
            available: 3600,
            swap: 0,
            swap_free: 0,
            pressure: false,
        };
        let fit = |memory| {
            placement.fitting_slots(
                &config,
                memory,
                numa::Usage::default(),
                Vec::new(),
                HashMap::new(),
                1,
            )
        };
        assert_eq!(fit(memory), 0);
        for (reclaimed, slots) in [(0, 0), (175, 0), (176, 1)] {
            let stat = format!(
                "anon N0={}\nfile N0={}\nshmem N0={}\n",
                reclaimed * MIB,
                1024 * MIB,
                512 * MIB
            );
            let projected = memory_after_eviction(memory, &mut [], [host::anonymous_memory(&stat)]);
            assert_eq!(projected.available, 3600 + reclaimed);
            assert_eq!(fit(projected), slots);
        }
    }

    #[test]
    fn warm_clone_charges_cpu_memory_and_disk_alongside_retained_disk() {
        let directory = tempfile::tempdir().unwrap();
        let child = Command::new("sleep").arg("10").spawn().unwrap();
        let mut process = Process::new(child).unwrap();
        process.terminate().unwrap();
        let machine = test_machine_with_process(directory.path(), process);
        machine.internal.store(true, Ordering::Release);
        machine.reserved_disk_mib.store(4100, Ordering::Release);

        let config = machine.record.config.clone();
        let machines = HashMap::from([(machine.record.id, Arc::new(machine))]);
        let (usage, _) = commitments(
            &numa::Topology::default(),
            machines.values().map(Arc::as_ref),
            &config,
        );
        let total = usage.total;
        assert_eq!(total.vcpus, u64::from(config.resources.vcpu.get()));
        assert!(total.memory > u64::from(config.resources.memory_mb.get()));
        assert_eq!(total.memory, memory_mib(&config.resources));

        let retained = AtomicU64::new(4096);
        let snapshots = AtomicU64::new(500);
        assert_eq!(disk_commitment_mib(&machines, &snapshots, &retained), 8696);
        assert_eq!(
            disk_commitment_mib(&HashMap::new(), &snapshots, &retained),
            4596
        );
    }

    #[test]
    #[ignore = "requires a dedicated reflink-enabled XFS loop volume"]
    fn guided_catalog_disk_admission_on_xfs() {
        use std::io::{Seek, Write};

        // The fixture scales the 4,100 MiB promise and catalog volume by 100.
        // Round the 1,024 MiB runtime reserve up to the next MiB after scaling.
        const PROMISE: u64 = 41;
        const RESERVE: u64 = 11;
        let volume = PathBuf::from(std::env::var_os("PP_GUIDED_TEST_VOLUME").unwrap());
        let count = std::env::var("PP_GUIDED_TEST_COUNT")
            .unwrap()
            .parse::<usize>()
            .unwrap();
        let old_volume = std::env::var_os("PP_GUIDED_TEST_OLD_VOLUME").is_some();
        let work = tempfile::tempdir_in(&volume).unwrap();
        let open = |name: &str| {
            OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(work.path().join(name))
                .unwrap()
        };
        let mut template = open("template");
        let block = vec![0x5a; MIB as usize];
        template.set_len(PROMISE * MIB).unwrap();
        template.write_all(&block).unwrap();
        template.sync_all().unwrap();

        let mut machines = HashMap::new();
        let snapshot = AtomicU64::new(0);
        let retained = AtomicU64::new(0);
        let admit = |machines: &HashMap<Uuid, Arc<Machine>>| {
            let reserved = disk_commitment_mib(machines, &snapshot, &retained);
            let disk = available_disk_mib(work.path(), RESERVE, reserved).unwrap();
            check_capacity("disk", disk, reserved, PROMISE)
        };

        let mut admissions = Vec::new();
        let mut clones = Vec::new();
        for index in 0..count {
            let started = Instant::now();
            let admission = admit(&machines);
            admissions.push(started.elapsed());
            if admission.is_err() {
                assert!(
                    old_volume,
                    "admission rejected sandbox {} of {count}",
                    index + 1
                );
                println!("old volume admitted {index}/{count} with earlier disks filled");
                return;
            }
            let mut drive = open(&format!("drive-{index}"));
            assert!(host::reflink(&template, &drive).unwrap());
            clones.push(started.elapsed());
            drive.rewind().unwrap();
            for _ in 0..PROMISE {
                drive.write_all(&block).unwrap();
            }
            drive.sync_all().unwrap();
            assert_eq!(drive.metadata().unwrap().len(), PROMISE * MIB);
            assert!(drive.metadata().unwrap().blocks() * 512 >= PROMISE * MIB);
            let child = Command::new("sleep").arg("10").spawn().unwrap();
            let mut process = Process::new(child).unwrap();
            process.terminate().unwrap();
            let machine = test_machine_with_process(work.path(), process);
            machine.reserved_disk_mib.store(PROMISE, Ordering::Release);
            machines.insert(machine.record.id, Arc::new(machine));
        }
        assert!(
            !old_volume,
            "old volume unexpectedly admitted its full catalog count"
        );
        let remaining = available_disk_mib(work.path(), 0, 0).unwrap();
        assert!(
            remaining >= RESERVE,
            "{remaining} MiB left after filling all drives"
        );

        // Isolate admission cost at a full 96-machine inventory from VM boot and disk writes.
        let mut at_capacity: Vec<_> = (0..10_000)
            .map(|_| {
                let started = Instant::now();
                let _ = std::hint::black_box(admit(&machines));
                started.elapsed()
            })
            .collect();
        at_capacity.sort_unstable();
        clones.sort_unstable();
        println!(
            "admitted and filled {count}/{count}; free={remaining} MiB; final create disk check={:?}; \
             admission + reflink p50={:?}, max={:?}; full-inventory disk check p50={:?}, p95={:?}, max={:?}",
            admissions[count - 1],
            clones[count / 2],
            clones[count - 1],
            at_capacity[5000],
            at_capacity[9500],
            at_capacity[9999]
        );
    }

    #[test]
    fn a_guest_blocked_in_readiness_is_killed_within_the_deadline_grace() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("root");
        fs::create_dir_all(root.join("run")).unwrap();
        let ready = GuestReady::bind(&root, unsafe { libc::geteuid() }).unwrap();
        let process = Process::new(Command::new("sleep").arg("10").spawn().unwrap()).unwrap();
        let pidfd = process.pidfd.try_clone().unwrap();
        let machine = test_machine_with_process(directory.path(), process);
        let cancelled = AtomicBool::new(false);
        let deadline_us = crate::create_clock_us() + 200_000;
        let error = machine
            .finish_boot(Some(ready), CreateCheck::new(&cancelled, deadline_us))
            .unwrap_err();
        assert!(error.to_string().contains("deadline expired"));
        assert!(crate::create_clock_us() - deadline_us < 2_000_000);
        let mut child = libc::pollfd {
            fd: pidfd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(unsafe { libc::poll(&mut child, 1, 0) }, 1);
        assert!(!machine.alive().unwrap());
    }

    #[tokio::test]
    async fn exec_disconnect_is_classified_by_the_process_exit() {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

        for vm_exits in [true, false] {
            let directory = tempfile::tempdir().unwrap();
            let run = directory.path().join("root/run");
            fs::create_dir_all(&run).unwrap();
            let listener = tokio::net::UnixListener::bind(run.join("guest.sock")).unwrap();
            let process = Process::new(Command::new("sleep").arg("10").spawn().unwrap()).unwrap();
            let machine = test_machine_with_process(directory.path(), process);
            let id = machine.record.id;
            let exec = machine.guest_async(
                id,
                Request::exec(pp_api::ExecRequest {
                    argv: vec!["true".into()],
                    timeout_ms: None,
                }),
                crate::create_clock_us() + 2_000_000,
            );
            let guest = async {
                let (socket, _) = listener.accept().await.unwrap();
                let mut socket = BufReader::new(socket);
                let mut connect = String::new();
                socket.read_line(&mut connect).await.unwrap();
                assert!(connect.starts_with("CONNECT "));
                socket.get_mut().write_all(b"OK 123\n").await.unwrap();
                let length = socket.read_u32().await.unwrap() as usize;
                let mut frame = vec![0; length];
                socket.read_exact(&mut frame).await.unwrap();
                assert!(matches!(
                    serde_json::from_slice::<Request>(&frame),
                    Ok(Request::Exec { .. })
                ));
                drop(socket);
                if vm_exits {
                    // The socket closes first, as it can during Firecracker shutdown.
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    machine
                        .process
                        .lock()
                        .unwrap()
                        .as_mut()
                        .unwrap()
                        .child
                        .as_mut()
                        .unwrap()
                        .kill()
                        .unwrap();
                }
            };

            let (result, ()) =
                tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(exec, guest) })
                    .await
                    .unwrap();
            machine.terminate_process().unwrap();
            if vm_exits {
                assert!(matches!(result, Err(VmmError::NotFound(missing)) if missing == id));
            } else {
                assert!(
                    matches!(result, Err(VmmError::Driver(error)) if error == "unexpected end of file")
                );
            }
        }
    }

    #[test]
    fn only_concurrency_aware_images_get_multiple_guest_operations() {
        assert_eq!(guest_concurrency_limit(0).get(), 1);
        assert_eq!(guest_concurrency_limit(pp_guest::CLONE_PROTOCOL).get(), 1);
        assert_eq!(
            guest_concurrency_limit(pp_guest::CONCURRENT_GUEST_PROTOCOL).get(),
            pp_guest::MAX_CONCURRENT_GUEST_OPERATIONS,
        );
    }

    #[test]
    fn older_images_cannot_receive_v0_uploads() {
        let older = pp_guest::CONCURRENT_GUEST_PROTOCOL;
        let path = "/tmp/file".to_owned();
        let requests = [
            Request::WriteAtomic {
                path: path.clone(),
                data: pp_guest::FileData::encode(b"upload"),
            },
            Request::Write {
                path: path.clone(),
                data: pp_guest::FileData::encode(b"upload"),
            },
        ];
        for request in requests {
            assert!(matches!(
                check_guest_protocol(older, &request),
                Err(VmmError::GuestUnavailable),
            ));
            assert!(check_guest_protocol(pp_guest::ATOMIC_UPLOAD_PROTOCOL, &request).is_ok());
        }
        assert!(check_guest_protocol(older, &Request::Read { path }).is_ok());
    }

    #[test]
    fn guest_oom_is_requested_and_reported_without_debug_diagnostics() {
        let mut request = Request::Exec {
            argv: vec!["sh".into()],
            timeout_ms: Some(10_000),
            vm_stats: false,
        };
        assert_eq!(guest_request_timeout(&mut request), Duration::from_secs(15));
        assert!(matches!(request, Request::Exec { vm_stats: true, .. }));

        let mut reply = pp_guest::ExecReply {
            result: pp_api::ExecResult {
                exit_code: 1,
                stdout: String::new(),
                stderr: "Killed".into(),
                guest_oom_kills: Some(1),
                timed_out: None,
            },
            timings: Some(ExecTimings {
                receive_us: 100,
                spawn_us: 200,
                run_us: 1_000,
                read_bytes: None,
                write_bytes: None,
                rx_bytes: None,
                tx_bytes: None,
                vm: Some(Box::new(pp_guest::ExecVmCounters::default())),
            }),
        };
        let bounded = bound_guest_exec(&mut reply, Duration::from_millis(2), 0, false).unwrap();
        assert!(bounded.vm.is_none());
        assert_eq!(reply.result.guest_oom_kills, Some(1));
        assert_eq!(reply.result.exit_code, 1);
    }

    #[test]
    fn untrusted_exec_telemetry_stays_inside_the_host_measurement() {
        let host = Duration::from_micros(2_000);
        let plausible = |run_us, read_bytes| pp_guest::ExecReply {
            result: pp_api::ExecResult {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
                guest_oom_kills: None,
                timed_out: None,
            },
            timings: Some(ExecTimings {
                receive_us: 100,
                spawn_us: 200,
                run_us,
                read_bytes: Some(read_bytes),
                write_bytes: Some(512),
                rx_bytes: None,
                tx_bytes: None,
                vm: Some(Box::new(pp_guest::ExecVmCounters {
                    major_faults: Some(u64::MAX),
                    scanned_direct: Some(20),
                    ..pp_guest::ExecVmCounters::default()
                })),
            }),
        };
        let limit = DiskRateLimit::LEGACY.plausible_bytes(host, 1);
        let clamped = bound_guest_exec(&mut plausible(1_900, 1_000), host, limit, true).unwrap();
        assert_eq!(
            (clamped.receive_us, clamped.spawn_us, clamped.run_us),
            (100, 200, 1_700)
        );
        assert_eq!(clamped.read_bytes, Some(1_000));
        let vm = clamped.vm.unwrap();
        assert_eq!(vm.major_faults, None);
        assert_eq!(vm.scanned_direct, Some(20));
        let over_limit =
            bound_guest_exec(&mut plausible(1_000, u64::MAX), host, limit, false).unwrap();
        assert_eq!(over_limit.read_bytes, None);
        assert!(over_limit.vm.is_none());
        assert!(bound_guest_exec(&mut plausible(5_000, 0), host, limit, true).is_none());
        assert!(bound_guest_exec(&mut plausible(u64::MAX, 0), host, limit, true).is_none());
    }
}
