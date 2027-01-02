//! Virtual machine driver interface shared by the runtime roles.

mod fake;
#[cfg(target_os = "linux")]
pub mod firecracker;

pub use fake::FakeVmm;

use pp_api::{RecoveryCheck, WarmPoolStatus, hosted::ImageCheck};
use pp_profile::{Guest, Resources};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    num::{NonZeroU32, NonZeroU64, NonZeroUsize},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use thiserror::Error;
use uuid::Uuid;

pub const SNAPSHOT_FORMAT_VERSION: &str = "v0";

/// A synchronous create phase correlated across the runtime and node by sandbox ID.
#[must_use]
pub struct CreatePhase {
    sandbox: Uuid,
    phase: &'static str,
    start: Instant,
    quiet: bool,
    _span: tracing::span::EnteredSpan,
}

impl CreatePhase {
    pub fn begin(sandbox: Uuid, phase: &'static str) -> Self {
        let span = tracing::debug_span!(target: "pp_create", "create_phase", %sandbox, phase);
        Self {
            sandbox,
            phase,
            start: Instant::now(),
            quiet: false,
            _span: span.entered(),
        }
    }

    /// Ends the phase of background work that is tried again all the time.
    pub fn end_quietly(mut self) {
        self.quiet = true;
    }

    pub fn record(sandbox: Uuid, phase: &'static str, elapsed: Duration) {
        tracing::info!(
            target: "pp_create",
            %sandbox,
            phase,
            elapsed_us = elapsed.as_micros() as u64,
            end_monotonic_us = monotonic_micros(),
            "sandbox create phase"
        );
    }

    pub fn record_debug(sandbox: impl Into<Option<Uuid>>, phase: &'static str, elapsed: Duration) {
        let sandbox = sandbox.into();
        tracing::debug!(
            target: "pp_create",
            sandbox = sandbox.as_ref().map(tracing::field::display),
            phase,
            elapsed_us = elapsed.as_micros() as u64,
            end_monotonic_us = monotonic_micros(),
            "sandbox create phase"
        );
    }
}

impl Drop for CreatePhase {
    fn drop(&mut self) {
        let elapsed = self.start.elapsed();
        if self.quiet {
            Self::record_debug(self.sandbox, self.phase, elapsed);
        } else {
            Self::record(self.sandbox, self.phase, elapsed);
        }
    }
}

pub fn record_exec_phase(sandbox: Uuid, phase: &'static str, elapsed: Duration) {
    tracing::info!(
        target: "pp_exec",
        %sandbox,
        phase,
        elapsed_us = elapsed.as_micros() as u64,
        end_monotonic_us = monotonic_micros(),
        "sandbox exec phase"
    );
}

/// A debug exec phase that can also time waits across async suspension points.
#[must_use]
pub struct ExecPhase {
    sandbox: Uuid,
    layer: &'static str,
    phase: &'static str,
    started: Option<Instant>,
}

impl ExecPhase {
    pub fn begin(sandbox: Uuid, layer: &'static str, phase: &'static str) -> Self {
        Self {
            sandbox,
            layer,
            phase,
            started: tracing::enabled!(target: "pp_exec", tracing::Level::DEBUG).then(Instant::now),
        }
    }
}

impl Drop for ExecPhase {
    fn drop(&mut self) {
        if let Some(started) = self.started {
            tracing::debug!(
                target: "pp_exec",
                sandbox = %self.sandbox,
                layer = self.layer,
                phase = self.phase,
                elapsed_us = started.elapsed().as_micros() as u64,
                end_monotonic_us = monotonic_micros(),
                "sandbox exec phase"
            );
        }
    }
}

#[cfg(target_os = "linux")]
fn monotonic_micros() -> Option<u64> {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // CLOCK_MONOTONIC is shared by both Linux runtime services on the host.
    let status = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut time) };
    (status == 0).then(|| time.tv_sec as u64 * 1_000_000 + time.tv_nsec as u64 / 1_000)
}

#[cfg(not(target_os = "linux"))]
fn monotonic_micros() -> Option<u64> {
    None
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Capabilities {
    pub pause: bool,
    pub snapshots: bool,
    pub vmm_version: String,
    pub cpu_model: String,
}

#[derive(Debug, Default, Deserialize, Serialize)]
pub struct NodeDiagnostics {
    pub instances: Vec<InstanceDiagnostics>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sandbox_record_issues: Vec<pp_api::SandboxRecordIssue>,
    pub launch_credits: Option<LaunchCreditDiagnostics>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capacity: Option<CapacityDiagnostics>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub numa_nodes: Vec<NumaNodeDiagnostics>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_ownership: Option<NetworkOwnership>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct NetworkOwnership {
    pub active: Vec<NetworkIdentity>,
    pub prepared: Vec<NetworkIdentity>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct NetworkIdentity {
    pub namespace: String,
    pub host_dev: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct CapacityDiagnostics {
    pub host_logical_cpus: u64,
    pub cpu_oversubscription: u8,
    pub committed_vcpus: u64,
    pub vcpu_limit: u64,
    pub host_memory_mib: u64,
    pub available_memory_mib: u64,
    pub memory_reserve_mib: u64,
    pub memory_oversubscription: u8,
    pub committed_memory_mib: u64,
    pub memory_limit_mib: u64,
    pub disk_swap_mib: u64,
    pub free_disk_swap_mib: u64,
    pub memory_full_pressure: bool,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct InstanceDiagnostics {
    pub sandbox_id: Uuid,
    pub instance_id: Uuid,
    pub internal: bool,
    pub disk_credit_mib: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub numa_node: Option<u32>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct NumaNodeDiagnostics {
    pub node: u32,
    pub logical_cpus: u64,
    pub committed_vcpus: u64,
    pub vcpu_limit: u64,
    pub memory_mib: u64,
    pub available_memory_mib: u64,
    pub memory_reserve_mib: u64,
    pub committed_memory_mib: u64,
    pub memory_limit_mib: u64,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct LaunchCreditDiagnostics {
    pub available_mib: u64,
    pub capacity_mib: u64,
    pub granted_mib: u64,
    pub refill_mib_per_second: f64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PreparedImage {
    pub image_ref: String,
    pub kernel_ref: String,
    pub kernel_args: Vec<String>,
    #[serde(default)]
    pub agent_protocol: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rootfs_sha256: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct MachineConfig {
    pub image: PreparedImage,
    pub resources: Resources,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_per_node: Option<NonZeroU32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placement: Option<Placement>,
    pub egress: pp_profile::Egress,
    pub readiness: Vec<pp_profile::ReadinessCheck>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Placement {
    pub profile_id: String,
    pub cpu_oversubscription: Option<u8>,
    pub memory_oversubscription: Option<u8>,
}

impl From<&pp_profile::Profile> for Placement {
    fn from(profile: &pp_profile::Profile) -> Self {
        Self {
            profile_id: profile.id.clone(),
            cpu_oversubscription: profile.admission.cpu_oversubscription,
            memory_oversubscription: profile.admission.memory_oversubscription,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Snapshot {
    pub id: Uuid,
    pub metadata: SnapshotMetadata,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SnapshotMetadata {
    pub format_version: String,
    pub vmm: String,
    pub vmm_version: String,
    pub cpu_model: String,
}

/// Data needed to cold-boot a verified writable disk on another node.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DiskLayout {
    pub bytes: u64,
    pub base_sha256: Option<String>,
}

pub struct BackupDisk {
    pub file: tempfile::NamedTempFile,
    #[cfg(target_os = "linux")]
    reservation: Option<firecracker::SnapshotSpace>,
}

impl BackupDisk {
    /// Wrap a staged file for a VMM that manages its own backup space accounting.
    pub fn from_staged_file(file: tempfile::NamedTempFile) -> Self {
        Self {
            file,
            #[cfg(target_os = "linux")]
            reservation: None,
        }
    }
}

#[derive(Debug, Error)]
pub enum VmmError {
    #[error("sleep and wake are disabled on this node or unsupported by this guest")]
    SleepUnavailable,
    #[error(
        "saving up to {mib} MiB would pause this sandbox for more than 120 seconds; sleep needs a faster disk or less memory"
    )]
    SleepTooSlow { mib: u64 },
    #[error("sandbox has active guest work")]
    SleepBusy,
    #[error("the sandbox is awake, so it was not released")]
    PlacementAwake,
    #[error("checkpoint storage did not respond in time; retry sleep")]
    SleepStorageBusy,
    #[error("the node did not confirm whether disk capture finished")]
    CaptureUnconfirmed,
    /// Nothing was saved or changed, and the sandbox runs on. An order to sleep gets this
    /// only for a reason with an `in_use_message`.
    #[error("sleep refused: {0:?}")]
    IdleSleepRefused(pp_api::power::IdleSleepRefusal),
    #[error("snapshot is unavailable or incompatible; explicit memory loss is required")]
    WakeMemoryLossRequired,
    #[error("sandbox could not start from disk, next try in {} seconds", left.as_secs())]
    DiskStartResting { left: std::time::Duration },
    #[error("{}", match .0 {
        ReturnFailure::StorageUnavailable => "the backup storage did not answer; the sandbox is still asleep and nothing is lost",
        ReturnFailure::Claimed => "another server already woke this sandbox",
        ReturnFailure::Damaged => "the sandbox cannot start, because a part of its disk is missing or damaged in the backup storage",
    })]
    SleepReturn(ReturnFailure),
    #[error("the sandbox needs placement confirmation after a host reboot")]
    BootConfirmationRequired,
    #[error("sleep checkpoint format or guest protocol is incompatible with this runtime")]
    SleepCheckpointIncompatible,

    #[error(transparent)]
    InvalidVcpu(#[from] pp_profile::InvalidVcpu),
    #[error("guest image '{0}' is not installed")]
    ImageNotInstalled(String),
    #[error("the server cannot use its sandbox image")]
    ImageUnusable,
    #[error("VM {0} not found")]
    NotFound(Uuid),
    #[error("VM {0} already exists")]
    AlreadyExists(Uuid),
    #[error("VM {id} cannot {operation} in its current state")]
    InvalidState { id: Uuid, operation: &'static str },
    #[error("snapshot {0} not found")]
    SnapshotNotFound(Uuid),
    #[error("snapshot {0} is incompatible with this driver")]
    IncompatibleSnapshot(Uuid),
    #[error("guest operations are unavailable")]
    GuestUnavailable,
    #[error("sandbox already has an active guest operation")]
    GuestBusy,
    #[error("guest operation queue is full")]
    GuestQueueFull,
    #[error("guest operation worker wait expired")]
    GuestQueueTimeout,
    /// There is room, but background work did not give it up in time. Nothing was created.
    #[error("the server is still making room for the sandbox")]
    RoomBusy,
    #[error("host {resource} capacity reached")]
    HostCapacity {
        resource: &'static str,
        limit: u32,
        current: u32,
    },
    #[error("{0}")]
    Driver(String),
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub struct IdleSleepAttempt {
    // Monotonic host clock, shared by the API and node processes.
    pub number: u64,
    pub lease_cutoff_ms: Option<u64>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct VmLease {
    pub revision: u64,
    pub expires_at_ms: u64,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub struct PlacementLease {
    pub generation: u64,
    pub boot_id: Uuid,
    pub lease: VmLease,
    pub maximum_expires_at_ms: u64,
}

/// What the owner knows about a sandbox that it keeps on this machine after a reboot.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct KeptPlacement {
    pub generation: u64,
    /// The latest end that its lease may ever get.
    #[serde(default)]
    pub lease_maximum_ms: Option<u64>,
    /// Runs after its next start, unless its last sleep saved a command.
    #[serde(default)]
    pub on_wake: Option<pp_profile::OnWake>,
}

/// A copy that can never run on this machine again.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct GivenUp {
    /// A copy that was deleted, or stopped after a reboot, has none.
    pub released: Option<Release>,
}

/// A signed order gave a copy to another server.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Release {
    pub host_id: String,
    pub disk: pp_api::placement::LastDisk,
    /// The sleep that `disk` is about. A sandbox that woke since then is not released.
    pub parked_at_ms: Option<u64>,
    /// The server saw it running and did not check its disk. The node can then only say
    /// no. If the sandbox stopped since, the same order comes again and checks the disk.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub running: bool,
}

#[derive(Debug)]
pub enum PlacementPreparation {
    New,
    Ready(u64),
    Stopped,
    Failed(PlacementFailure),
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PlacementFailure {
    Backup(pp_api::BackupError),
    DiskSizeMismatch,
    ImageUnusable,
    ReadinessFailed,
    DeadlineExceeded,
    /// The key that signed the order was revoked, or the sandbox was deleted.
    Withdrawn,
    NewerSnapshot(Uuid),
    UnreadableSnapshot(Uuid),
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
pub enum LeaseStatus {
    Live,
    Retired {
        lease: Option<VmLease>,
        expired: bool,
    },
    Quarantined {
        expired: bool,
    },
    Missing,
}

/// What must match before a server may load saved memory.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SleepNeeds {
    pub firecracker_version: String,
    pub firecracker_sha256: String,
    pub snapshot_format: String,
    pub checkpoint_format: u32,
    pub guest_kernel_sha256: String,
    pub guest_protocol: u32,
    pub cpu_model: String,
    pub cpu_signature: String,
    pub host_kernel: String,
}

/// A copy of a sleep that this server has begun to make elsewhere.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SleepCopyNote {
    pub copy: Uuid,
    /// The name of this server at that time.
    pub host_id: String,
    pub generation: NonZeroU64,
    pub parked_at_ms: u64,
    /// The copy is complete.
    pub recorded: bool,
    /// Set once this server gives up its own files for the copy. Only with this number may
    /// the sandbox come back from it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim: Option<Uuid>,
}

/// A sleep that counts only in the backup storage.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SleepAway {
    pub copy: Uuid,
    /// The name of this server when it made the copy.
    pub host_id: String,
    pub generation: NonZeroU64,
    pub record_sha256: String,
    /// Saved before the storage is asked, so that this server knows its own claim again
    /// after a lost answer or a crash.
    pub claim: Uuid,
    pub stage: AwayStage,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AwayStage {
    /// The storage may already have said that it has the only copy. The files here are
    /// still whole.
    Leaving,
    /// It has.
    Away,
    /// The files here are removed, and their room is free again.
    Removed,
}

/// Why a sandbox could not come back from the backup storage.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReturnFailure {
    /// Nothing is lost. The same wake can be tried again.
    StorageUnavailable,
    /// Another server woke the sandbox from this copy.
    Claimed,
    /// A part of the disk, or the description of the copy, is missing or damaged.
    Damaged,
}

/// Room and files for a sleep that comes back. Dropping it removes what is not finished.
pub trait SleepReturn: Send {
    fn away(&self) -> &SleepAway;
    fn layout(&self) -> &DiskLayout;
    /// Size of the saved memory, if this server could still use it.
    fn memory_bytes(&self) -> Option<u64>;
    /// Whether the sandbox still waits for this, and was not deleted or expired.
    fn goes_on(&self) -> bool;
    /// New files, all zero.
    fn files(&self) -> Result<ArrivingFiles, VmmError>;
    /// The sleep never finished leaving, so the files that are here count again.
    fn keep_local(&self) -> Result<(), VmmError>;
    /// Every byte was checked. Without `state` the sandbox starts from its disk.
    fn finish(&self, state: Option<&[u8]>) -> Result<(), VmmError>;
}

pub struct ArrivingFiles {
    pub disk: std::fs::File,
    pub memory: Option<std::fs::File>,
}

/// One sleep of a sandbox, to copy it elsewhere. The sandbox can wake at any time.
pub struct SleepImage {
    pub boot: u64,
    pub disk: BackupDisk,
    pub layout: DiskLayout,
    pub captured_at_ms: u64,
    /// Missing when the sandbox sleeps without its memory.
    pub memory: Option<SleepMemory>,
    pub sleep: Box<dyn SleepSource>,
}

pub struct SleepMemory {
    /// Size of the whole memory file.
    pub bytes: u64,
    pub needs: SleepNeeds,
}

/// Receives saved memory in order. An error ends the reading.
pub trait SleepReader {
    /// Before each read from the disk.
    fn pace(&mut self, bytes: usize) -> Result<(), VmmError>;
    /// A piece that is not all zero.
    fn piece(&mut self, index: u64, data: &[u8]) -> Result<(), VmmError>;
}

pub trait SleepSource: Send {
    /// Whether the sandbox still sleeps this sleep, and nobody is waking or deleting it.
    fn goes_on(&self) -> bool;
    /// Fails unless everything it read is what the sandbox fell asleep with.
    fn read_memory(&self, piece: usize, reader: &mut dyn SleepReader) -> Result<(), VmmError>;
    fn read_state(&self) -> Result<Vec<u8>, VmmError>;
    fn notes(&self) -> Result<Vec<SleepCopyNote>, VmmError>;
    /// Fails if the sandbox is being woken or deleted.
    fn save_notes(&self, notes: &[SleepCopyNote]) -> Result<(), VmmError>;
}

/// Resolve the current host boot from the kernel's boot ID.
pub fn machine_boot_id() -> std::io::Result<Uuid> {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?
            .trim()
            .parse()
            .map_err(std::io::Error::other)
    }
    #[cfg(not(target_os = "linux"))]
    Err(std::io::ErrorKind::Unsupported.into())
}

pub fn unix_millis() -> Result<u64, VmmError> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|duration| duration.as_millis().try_into().ok())
        .ok_or_else(|| VmmError::Driver("system time is outside the supported range".into()))
}

pub fn recovery_failure_threshold(variable: &str) -> NonZeroU32 {
    const DEFAULT: NonZeroU32 = NonZeroU32::new(3).unwrap();
    match std::env::var(variable) {
        Err(std::env::VarError::NotPresent) => DEFAULT,
        value => value
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or_else(|| {
                tracing::warn!(
                    variable,
                    default = DEFAULT.get(),
                    "invalid recovery failure threshold"
                );
                DEFAULT
            }),
    }
}

pub type GuestFuture<'a> = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<pp_guest::Reply, VmmError>> + Send + 'a>,
>;

pub struct PowerInventory {
    pub awake: Vec<Uuid>,
    pub sleeping: BTreeMap<Uuid, pp_api::power::SleepState>,
    /// Those of `sleeping` whose files here do not count any more, or are gone.
    pub away: BTreeMap<Uuid, AwayStage>,
}

/// Per-sandbox memory commitment, including the monitor and drive cache.
pub fn hosted_memory_mib(resources: &pp_profile::Resources) -> u64 {
    let guest = u64::from(resources.memory_mb.get());
    let monitor = 128 + guest.div_ceil(16);
    let drive_cache = guest.div_ceil(4).clamp(512, 4096);
    guest + monitor + drive_cache
}

/// Names of the disks that are kept for a last backup, beside the snapshots.
pub const FINAL_DISK_PREFIX: &str = "final-";

/// See `Vmm::final_disks`.
pub fn final_disks_in(snapshots: &std::path::Path, discard: bool) -> std::io::Result<u32> {
    let mut count = 0;
    for entry in std::fs::read_dir(snapshots)? {
        let entry = entry?;
        if !entry
            .file_name()
            .to_string_lossy()
            .starts_with(FINAL_DISK_PREFIX)
        {
            continue;
        }
        if discard {
            std::fs::remove_file(entry.path())?;
        }
        count += 1;
    }
    if discard {
        std::fs::File::open(snapshots)?.sync_all()?;
    }
    Ok(count)
}

pub trait Vmm: Send + Sync {
    fn capabilities(&self) -> Capabilities;
    fn prepare_image(&self, guest: &Guest) -> Result<PreparedImage, VmmError>;
    /// Whether a create can use its image at once. After its start, a node first has
    /// to read the whole image.
    fn image_check(&self, _config: &MachineConfig) -> ImageCheck {
        ImageCheck::Ready
    }
    fn create(&self, id: Uuid, config: &MachineConfig) -> Result<(), VmmError>;
    fn create_checked(
        &self,
        id: Uuid,
        config: &MachineConfig,
        check: CreateCheck<'_>,
    ) -> Result<(), VmmError> {
        check.check()?;
        self.create(id, config)
    }
    fn start(&self, id: Uuid) -> Result<(), VmmError>;
    fn start_checked(&self, id: Uuid, check: CreateCheck<'_>) -> Result<(), VmmError> {
        check.check()?;
        self.start(id)
    }
    fn start_warm(
        &self,
        _id: Uuid,
        _profile: &str,
        _warmup: &[Vec<String>],
        _config: &MachineConfig,
        _check: CreateCheck<'_>,
    ) -> Result<(), VmmError> {
        Err(VmmError::Driver(
            "warm starts are unavailable on this node".into(),
        ))
    }
    fn pause(&self, id: Uuid) -> Result<(), VmmError>;
    fn resume(&self, id: Uuid) -> Result<(), VmmError>;
    fn sleep(&self, _id: Uuid, _policy: pp_profile::SleepPolicy) -> Result<(), VmmError> {
        Err(VmmError::SleepUnavailable)
    }
    /// Sets the command that the next sleep saves for the wake after it.
    fn set_on_wake(&self, _id: Uuid, _command: Option<pp_profile::OnWake>) -> Result<(), VmmError> {
        Ok(())
    }
    /// Sets whether the next sleep saves the memory, or keeps only the disk.
    fn set_keep_memory(&self, _id: Uuid, keep: bool) -> Result<(), VmmError> {
        if keep {
            Ok(())
        } else {
            Err(VmmError::SleepUnavailable)
        }
    }
    fn begin_idle_sleep(&self) -> bool {
        false
    }
    fn idle_sleep(
        &self,
        _id: Uuid,
        _policy: pp_profile::SleepPolicy,
        _attempt: IdleSleepAttempt,
    ) -> Result<(), VmmError> {
        Err(VmmError::SleepUnavailable)
    }
    fn cancel_idle_sleep(&self, _id: Uuid, _attempt: u64) -> Result<(), VmmError> {
        Err(VmmError::SleepUnavailable)
    }
    fn wait_idle_sleep(&self, id: Uuid, attempt: u64, deleting: bool) -> Result<(), VmmError> {
        let _ = deleting;
        self.cancel_idle_sleep(id, attempt)
    }
    fn wake(&self, _id: Uuid, _allow_memory_loss: bool) -> Result<bool, VmmError> {
        Err(VmmError::SleepUnavailable)
    }
    fn wake_managed(&self, id: Uuid, allow_memory_loss: bool) -> Result<bool, VmmError> {
        self.wake(id, allow_memory_loss)
    }
    fn sandbox_activity(&self, _id: Uuid) -> Result<pp_api::power::SandboxActivity, VmmError> {
        Err(VmmError::SleepUnavailable)
    }
    fn sleep_available(&self) -> bool {
        false
    }
    fn sandbox_power(&self, _id: Uuid) -> Result<pp_api::power::SandboxPower, VmmError> {
        Err(VmmError::SleepUnavailable)
    }
    fn wake_reserve_slots(&self) -> Option<u32> {
        None
    }

    fn power_inventory(&self) -> Result<PowerInventory, VmmError> {
        Ok(PowerInventory {
            awake: self.inventory()?,
            sleeping: BTreeMap::new(),
            away: BTreeMap::new(),
        })
    }
    /// Takes a snapshot while the VM is paused.
    fn snapshot(&self, id: Uuid) -> Result<Snapshot, VmmError>;
    /// Restores a snapshot as a paused VM.
    fn restore(&self, id: Uuid, snapshot: &Snapshot) -> Result<(), VmmError>;
    fn capture_disk(&self, _id: Uuid) -> Result<(BackupDisk, DiskLayout, u64), VmmError> {
        Err(VmmError::Driver(
            "portable disk capture is unavailable".into(),
        ))
    }
    /// Opens the sleep that began at `parked_at_ms`, if this server could wake the
    /// sandbox from it now.
    fn sleep_image(&self, _id: Uuid, _parked_at_ms: u64) -> Result<SleepImage, VmmError> {
        Err(VmmError::SleepUnavailable)
    }
    /// Copies of sleeps that are over, because the sandbox ran again.
    fn ended_sleep_copies(&self) -> Result<Vec<(Uuid, Vec<SleepCopyNote>)>, VmmError> {
        Ok(Vec::new())
    }
    fn forget_sleep_copies(&self, _id: Uuid, _notes: &[SleepCopyNote]) -> Result<(), VmmError> {
        Ok(())
    }
    /// From here on, the files of this sleep do not count. Comes before the storage is told.
    fn leave_sleep(
        &self,
        _id: Uuid,
        _parked_at_ms: u64,
        _away: &SleepAway,
    ) -> Result<(), VmmError> {
        Err(VmmError::SleepUnavailable)
    }
    /// The storage confirmed that it has the only copy.
    fn confirm_sleep_left(&self, _id: Uuid, _copy: Uuid) -> Result<(), VmmError> {
        Err(VmmError::SleepUnavailable)
    }
    /// Removes the files of a sleep that is away and gives back their room.
    fn remove_left_files(&self, _id: Uuid, _copy: Uuid) -> Result<(), VmmError> {
        Err(VmmError::SleepUnavailable)
    }
    fn sleep_away(&self, _id: Uuid) -> Result<Option<SleepAway>, VmmError> {
        Ok(None)
    }
    /// Reserves room for a sleep that is away.
    fn open_sleep_return(&self, _id: Uuid) -> Result<Option<Box<dyn SleepReturn>>, VmmError> {
        Ok(None)
    }
    fn has_failed_backup_resume(&self) -> bool {
        false
    }
    fn placement_boot_id(&self) -> Option<Uuid> {
        None
    }

    fn check_placement_guest(&self, id: Uuid, generation: u64) -> Result<(), VmmError> {
        if generation != 1 {
            return Err(VmmError::NotFound(id));
        }
        Ok(())
    }

    fn fence_placement(&self, _id: Uuid, _generation: u64) -> Result<(), VmmError> {
        Err(VmmError::GuestUnavailable)
    }

    fn prepare_placement(
        &self,
        _id: Uuid,
        _order: PlacementLease,
        _retained: bool,
    ) -> Result<PlacementPreparation, VmmError> {
        Err(VmmError::Driver("hosted placement is unavailable".into()))
    }

    fn stage_retained_placement(&self, _id: Uuid) -> Result<(BackupDisk, DiskLayout), VmmError> {
        Err(VmmError::Driver("retained placement is unavailable".into()))
    }

    fn boot_placement_disk(
        &self,
        _id: Uuid,
        _config: &MachineConfig,
        _disk: BackupDisk,
        _layout: &DiskLayout,
        _order: PlacementLease,
        _check: CreateCheck<'_>,
    ) -> Result<(), VmmError> {
        Err(VmmError::Driver("hosted placement is unavailable".into()))
    }

    fn retry_placement(&self, _id: Uuid, _generation: u64) -> Result<(), VmmError> {
        Err(VmmError::GuestUnavailable)
    }

    fn pending_placement_prunes(&self) -> Result<Vec<(Uuid, u64)>, VmmError> {
        Ok(Vec::new())
    }

    fn prune_placement_journal(&self, _id: Uuid) -> Result<(), VmmError> {
        Ok(())
    }

    fn placement_deleted(
        &self,
        _id: Uuid,
        _generation: Option<u64>,
        _after_us: u64,
    ) -> Result<bool, VmmError> {
        Ok(false)
    }

    fn fail_placement(
        &self,
        id: Uuid,
        _generation: u64,
        _failure: PlacementFailure,
    ) -> Result<(), VmmError> {
        self.finish_placement(id, false).map(drop)
    }

    /// Ends a start that nobody asks for any more, so that it can never run later. Says if
    /// its sandbox runs after all, or why the start had failed before. It can only run if
    /// the boot of `placement_boot_id` started it.
    fn settle_placement(
        &self,
        id: Uuid,
        _generation: u64,
    ) -> Result<PlacementPreparation, VmmError> {
        self.finish_placement(id, false)
            .map(|_| PlacementPreparation::Stopped)
    }

    fn finish_placement(&self, _id: Uuid, _ready: bool) -> Result<u64, VmmError> {
        Err(VmmError::Driver("hosted placement is unavailable".into()))
    }

    fn check_placement_capture(&self, _id: Uuid, _generation: u64) -> Result<(), VmmError> {
        Ok(())
    }

    /// Fences and stops every local copy at or below `generation`. A sandbox that is
    /// awake, waking up or falling asleep runs on untouched: `PlacementAwake`.
    /// The `release` is saved together with the fence.
    fn retire_placement_through(
        &self,
        id: Uuid,
        generation: u64,
        _release: Option<&Release>,
    ) -> Result<bool, VmmError> {
        self.fence_placement(id, generation)?;
        self.supersede_placement(id)?;
        Ok(true)
    }

    /// Whether `generation` was given up here, so that it can never run here again.
    fn placement_given_up(&self, _id: Uuid, _generation: u64) -> Result<Option<GivenUp>, VmmError> {
        Ok(None)
    }

    /// Keep a hosted sandbox that slept through a host reboot, or that was awake
    /// before it. Any saved memory is dropped and the next wake starts from disk.
    /// `false` means nothing sleeps here that could be kept.
    fn keep_sleeping_placement(&self, _id: Uuid, _kept: KeptPlacement) -> Result<bool, VmmError> {
        Ok(false)
    }

    fn supersede_placement(&self, _id: Uuid) -> Result<(), VmmError> {
        Err(VmmError::Driver("hosted placement is unavailable".into()))
    }

    fn stage_backup_disk(&self, _bytes: u64) -> Result<BackupDisk, VmmError> {
        Err(VmmError::Driver(
            "portable disk restore is unavailable".into(),
        ))
    }
    fn create_from_disk(
        &self,
        _id: Uuid,
        _config: &MachineConfig,
        _disk: BackupDisk,
        _layout: &DiskLayout,
        _check: CreateCheck<'_>,
    ) -> Result<(), VmmError> {
        Err(VmmError::Driver(
            "portable disk restore is unavailable".into(),
        ))
    }
    fn stop(&self, id: Uuid) -> Result<(), VmmError>;
    fn destroy(&self, id: Uuid) -> Result<(), VmmError>;
    fn install_hosted_lease(
        &self,
        _id: Uuid,
        _seconds: u32,
        _maximum_seconds: u32,
    ) -> Result<u64, VmmError> {
        Err(VmmError::Driver(
            "hosted leases are unavailable on this node".into(),
        ))
    }
    fn set_hosted_lease(&self, _id: Uuid, _lease: VmLease) -> Result<bool, VmmError> {
        Err(VmmError::Driver(
            "hosted leases are unavailable on this node".into(),
        ))
    }
    fn hosted_lease_status(&self, _id: Uuid) -> Result<LeaseStatus, VmmError> {
        Err(VmmError::Driver(
            "hosted leases are unavailable on this node".into(),
        ))
    }
    fn confirm_hosted_disk_missing(&self, _id: Uuid) -> Result<bool, VmmError> {
        Ok(false)
    }
    fn retire(&self, _id: Uuid) -> Result<(), VmmError> {
        Err(VmmError::Driver(
            "hosted disk retirement is unavailable on this node".into(),
        ))
    }
    fn release_hosted_disk(&self, id: Uuid) -> Result<bool, VmmError> {
        Ok(matches!(
            self.hosted_lease_status(id)?,
            LeaseStatus::Missing
        ))
    }
    fn delete(&self, id: Uuid) -> Result<(), VmmError> {
        match self.stop(id) {
            Ok(()) | Err(VmmError::NotFound(_)) => {}
            Err(error) => return Err(error),
        }
        match self.destroy(id) {
            Ok(()) | Err(VmmError::NotFound(_)) => Ok(()),
            Err(error) => Err(error),
        }
    }
    fn inventory(&self) -> Result<Vec<Uuid>, VmmError>;
    /// Guests found paused at reattach that have yet to resume.
    fn reattached_paused(&self) -> Result<Vec<Uuid>, VmmError> {
        Ok(Vec::new())
    }
    fn warm_pool_health(&self) -> BTreeMap<String, RecoveryCheck<WarmPoolStatus>> {
        BTreeMap::new()
    }
    fn admission_capacity(
        &self,
        _config: &MachineConfig,
        _warm_profile: Option<&str>,
    ) -> Result<Option<pp_api::hosted::AdmissionCapacity>, VmmError> {
        Ok(None)
    }
    /// Host resource totals when the profile's image cannot be prepared.
    fn capacity_without_image(&self) -> Result<Option<pp_api::hosted::Resources>, VmmError> {
        Ok(None)
    }
    fn diagnostics(&self) -> Result<NodeDiagnostics, VmmError> {
        Ok(NodeDiagnostics::default())
    }
    fn sandbox_record_issues(&self) -> Vec<pp_api::SandboxRecordIssue> {
        Vec::new()
    }
    fn untracked_jails(&self) -> Result<Vec<Uuid>, VmmError> {
        Ok(Vec::new())
    }
    /// Pool and template VMs whose cleanup failed. No sandbox ever used them, so
    /// they have no catalog record and removing them again is safe.
    fn unused_pool_vms(&self) -> Result<Vec<Uuid>, VmmError> {
        Ok(Vec::new())
    }
    /// Whether the volume with the sandboxes has its usual reserve free, and `mib` more.
    fn has_free_disk(&self, _mib: u64) -> Result<bool, VmmError> {
        Ok(true)
    }
    /// Counts the disks that are kept for the last backup of a deleted sandbox, and
    /// removes them if `discard` is set.
    fn final_disks(&self, _discard: bool) -> Result<u32, VmmError> {
        Ok(0)
    }
    /// Everything on this node that could hold customer data. A driver that
    /// cannot check its storage must fail instead of reporting nothing.
    fn retirement_census(&self) -> Result<pp_api::elastic::Blockers, VmmError> {
        Err(VmmError::Driver(
            "storage inventory is unavailable on this node".into(),
        ))
    }
    /// Maximum active operations supported by this sandbox's guest image.
    fn guest_concurrency_limit(&self, _id: Uuid) -> Result<NonZeroUsize, VmmError> {
        Ok(NonZeroUsize::MIN)
    }

    fn guest_async(
        &self,
        id: Uuid,
        request: pp_guest::Request,
        deadline_us: u64,
    ) -> GuestFuture<'_> {
        Box::pin(async move {
            if create_clock_us() >= deadline_us {
                return Err(VmmError::GuestQueueTimeout);
            }
            self.guest(id, request)
        })
    }

    fn guest(&self, _id: Uuid, _request: pp_guest::Request) -> Result<pp_guest::Reply, VmmError> {
        Err(VmmError::GuestUnavailable)
    }
}

/// Launch authorization shared by the API and node on the same host.
#[derive(Clone, Copy, Default)]
pub struct CreateCheck<'a> {
    cancelled: Option<&'a AtomicBool>,
    expires_at_us: Option<u64>,
    #[cfg(target_os = "linux")]
    sandbox: Option<Uuid>,
}

impl<'a> CreateCheck<'a> {
    pub fn new(cancelled: &'a AtomicBool, expires_at_us: u64) -> Self {
        Self {
            cancelled: Some(cancelled),
            expires_at_us: Some(expires_at_us),
            #[cfg(target_os = "linux")]
            sandbox: None,
        }
    }

    #[cfg(target_os = "linux")]
    fn cancellable(cancelled: &'a AtomicBool) -> Self {
        Self {
            cancelled: Some(cancelled),
            ..Self::default()
        }
    }

    #[cfg(target_os = "linux")]
    fn for_sandbox(self, id: Uuid) -> Self {
        Self {
            sandbox: Some(id),
            ..self
        }
    }

    pub fn is_cancelled(self) -> bool {
        self.cancelled
            .is_some_and(|flag| flag.load(Ordering::Acquire))
    }

    pub fn check(self) -> Result<(), VmmError> {
        self.limit(Duration::MAX).map(drop)
    }

    pub fn limit(self, timeout: Duration) -> Result<Duration, VmmError> {
        if self.is_cancelled() {
            return Err(VmmError::Driver("sandbox create was cancelled".into()));
        }
        let Some(deadline) = self.expires_at_us else {
            return Ok(timeout);
        };
        let remaining = deadline.saturating_sub(create_clock_us());
        if remaining == 0 {
            return Err(VmmError::Driver("sandbox create deadline expired".into()));
        }
        Ok(timeout.min(Duration::from_micros(remaining)))
    }

    #[cfg(target_os = "linux")]
    fn io_timeout(self, own_timeout: Duration) -> std::io::Result<Duration> {
        self.limit(own_timeout).map_err(std::io::Error::other)
    }
}

#[cfg(target_os = "linux")]
pub fn create_clock_us() -> u64 {
    monotonic_micros().expect("Linux monotonic clock is available")
}

#[cfg(not(target_os = "linux"))]
pub fn create_clock_us() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("development node clock is after the Unix epoch")
        .as_micros() as u64
}

pub(crate) const RETAINED_CUTOVER_FILE: &str = "/etc/paperplanes/retained-cutover.json";

/// The installed executor creates this hold while the API and node are stopped.
/// Both services check it until the executor durably commits or restores the old runtime.
pub fn retained_cutover_held() -> bool {
    fn held(path: impl AsRef<std::path::Path>) -> bool {
        !matches!(
            std::fs::symlink_metadata(path),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound
        )
    }

    held(RETAINED_CUTOVER_FILE)
        || std::env::var_os("PP_ADDITIONAL_RETAINED_CUTOVER_HOLD").is_some_and(held)
}
