//! Cross-node recovery of sandbox disks and catalog metadata.

mod accepted;
mod census;
mod checks;
mod copied;
mod extents;
mod fence;
mod final_backup;
mod incremental;
mod s3;
mod sleep_copy;
mod sleep_return;
mod sleep_upload;

use checks::{Checked, Publication};
use copied::Captured;
pub use fence::{clear_backup_registration, clear_local_backup_registration};
use incremental::{Base, Bases};
use pp_api::{
    BackupCoordination, BackupError, BackupHealth, BackupSettings, BackupStatus, FinalBackups,
    RecoveryCheck, RecoveryErrorClass, Sandbox, StateSnapshot, StateSnapshots,
};
use pp_profile::Guest;
use pp_vmm::{CreateCheck, DiskLayout, Vmm, VmmError};
use s3::{
    Encryption, S3,
    placement::{CommittedSnapshot, PublicationReceipt},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
pub(crate) use sleep_upload::{CopySleep, SleepCopied};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    env,
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    num::{NonZeroU16, NonZeroU32, NonZeroU64},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use tokio::{
    runtime::Handle,
    sync::{Semaphore, SemaphorePermit},
    task::JoinSet,
};
use uuid::Uuid;

const MIB: u64 = 1024 * 1024;
const CHUNK: u64 = 4 * MIB;
const IO_BLOCK: usize = 256 * 1024;
const RESTORE_DOWNLOADS: usize = 4;
/// The pause before a chunk is read again doubles from the first to the last.
const RESTORE_MAX_RETRY_MS: u64 = 30_000;

fn restore_retry(previous_ms: u64, random: u64) -> (u64, Duration) {
    let base_ms = (previous_ms * 2).clamp(1_000, RESTORE_MAX_RETRY_MS);
    let spread_ms = base_ms / 4;
    let minimum_ms = base_ms.min(RESTORE_MAX_RETRY_MS - spread_ms);
    (
        base_ms,
        Duration::from_millis(minimum_ms + random % (spread_ms + 1)),
    )
}
const MAX_DISK_BYTES: u64 = 64 * 1024 * MIB;
const MANIFEST_LIMIT: usize = 4 * MIB as usize;
const MAX_TRANSFER: Duration = Duration::from_secs(7200);
/// How long a placement waits for its turn. Most of its time has to stay for the download.
const MAX_TURN_WAIT: Duration = Duration::from_secs(60);
const COORDINATION_POLL_INTERVAL: Duration = Duration::from_secs(60);
const DEFAULT_COORDINATION_STALE_SECONDS: NonZeroU32 = NonZeroU32::new(6 * 60 * 60).unwrap();
const DEFAULT_FULL_VERIFY: Duration = Duration::from_secs(3600);
pub(crate) const RESTORE_WINDOW: Duration = Duration::from_secs(1800);

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Policy {
    pub schedule_seconds: Option<NonZeroU32>,
    pub on_pause: bool,
    pub on_stop: bool,
    #[serde(default)]
    pub hosted: bool,
    #[serde(default)]
    pub retention_days: Option<NonZeroU16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination_revision: Option<u64>,
    /// Copy sleeping hosted sandboxes to the backup storage, with their memory.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sleep_copies: bool,
    /// Let the backup storage hold the only copy that counts.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sleep_release: bool,
}

impl Policy {
    /// Retention is always set, so it does not say that the owner wants backups.
    pub(crate) fn backs_up_sleepers(&self) -> bool {
        self.retention_days.is_some() && self.captures_enabled()
    }

    /// Whether backups are made without someone asking for them.
    pub(crate) fn captures_enabled(&self) -> bool {
        self.schedule_seconds.is_some() || self.on_pause || self.on_stop
    }
}

struct Config {
    bucket: String,
    account: Option<String>,
    host_id: String,
    prefix: String,
    region: String,
    endpoint: Option<String>,
    encryption: Encryption,
    policy: Policy,
    rate: NonZeroU32,
    restore_rate: NonZeroU32,
    full_verify: Duration,
    coordination_stale_seconds: NonZeroU32,
}

impl Config {
    fn from_env() -> Result<Option<Self>, BackupError> {
        let invalid = BackupError::Unavailable;
        let bucket = match env::var("PP_BACKUP_BUCKET") {
            Ok(bucket) => bucket,
            Err(env::VarError::NotPresent) => return Ok(None),
            Err(_) => return Err(invalid),
        };
        if !(3..=63).contains(&bucket.len())
            || !bucket
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'.'))
        {
            return Err(invalid);
        }
        let account = match env::var("PP_BACKUP_HOSTED_ACCOUNT") {
            Ok(account) if crate::runtime::hosted::identifier(&account) => Some(account),
            Err(env::VarError::NotPresent) => None,
            _ => return Err(invalid),
        };
        let host_id = match env::var("PP_BACKUP_HOST_ID") {
            Ok(host) if crate::runtime::hosted::identifier(&host) => host,
            Err(env::VarError::NotPresent) => default_backup_host(),
            _ => return Err(invalid),
        };
        let prefix = env::var("PP_BACKUP_PREFIX").unwrap_or_else(|_| "paperplanes".into());
        let prefix = prefix.trim_matches('/');
        if prefix.is_empty()
            || prefix.len() > 512
            || prefix.split('/').any(|part| {
                part.is_empty()
                    || part == "."
                    || part == ".."
                    || !part
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            })
        {
            return Err(invalid);
        }
        let region = env::var("PP_BACKUP_REGION")
            .or_else(|_| env::var("AWS_REGION"))
            .unwrap_or_else(|_| "us-east-1".into());
        if region.is_empty()
            || !region
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(invalid);
        }
        let endpoint = env::var("PP_BACKUP_ENDPOINT").ok();
        if let Some(endpoint) = &endpoint {
            let uri: axum::http::Uri = endpoint.parse().map_err(|_| invalid)?;
            if !matches!(uri.scheme_str(), Some("http" | "https"))
                || uri
                    .authority()
                    .is_none_or(|authority| authority.as_str().contains('@'))
                || uri.query().is_some()
            {
                return Err(invalid);
            }
        }
        let encryption = match (
            env::var("PP_BACKUP_SSE").as_deref().unwrap_or("aes256"),
            env::var("PP_BACKUP_KMS_KEY").ok(),
        ) {
            ("aes256", Some(key)) if !key.is_empty() => Encryption::Kms(key),
            ("aes256", None) => Encryption::Aes256,
            ("bucket", None) => Encryption::Bucket,
            _ => return Err(invalid),
        };
        let number = |name, default| match env::var(name) {
            Ok(value) => value.parse::<u32>().map_err(|_| invalid),
            Err(env::VarError::NotPresent) => Ok(default),
            Err(_) => Err(invalid),
        };
        let boolean = |name, default| match env::var(name).as_deref() {
            Ok("1" | "true") => Ok(true),
            Ok("0" | "false") => Ok(false),
            Err(env::VarError::NotPresent) => Ok(default),
            _ => Err(invalid),
        };
        Ok(Some(Self {
            bucket,
            account: account.clone(),
            host_id,
            prefix: prefix.into(),
            region,
            endpoint,
            encryption,
            policy: Policy {
                schedule_seconds: NonZeroU32::new(number("PP_BACKUP_INTERVAL_SECONDS", 300)?),
                on_pause: boolean("PP_BACKUP_ON_PAUSE", true)?,
                on_stop: boolean("PP_BACKUP_ON_STOP", true)?,
                hosted: account.is_some(),
                destination_revision: None,
                sleep_copies: boolean("PP_BACKUP_SLEEP_COPIES", false)? && account.is_some(),
                sleep_release: boolean("PP_BACKUP_SLEEP_RELEASE", false)?
                    && boolean("PP_BACKUP_SLEEP_COPIES", false)?
                    && account.is_some(),
                retention_days: Some(
                    NonZeroU16::new(
                        number("PP_BACKUP_RETENTION_DAYS", 7)?
                            .try_into()
                            .map_err(|_| invalid)?,
                    )
                    .ok_or(invalid)?,
                ),
            },
            rate: NonZeroU32::new(number("PP_BACKUP_MIB_PER_SECOND", 16)?).ok_or(invalid)?,
            restore_rate: NonZeroU32::new(number("PP_BACKUP_RESTORE_MIB_PER_SECOND", 64)?)
                .ok_or(invalid)?,
            full_verify: Duration::from_secs(u64::from(number(
                "PP_BACKUP_FULL_VERIFY_SECONDS",
                DEFAULT_FULL_VERIFY.as_secs() as u32,
            )?)),
            coordination_stale_seconds: NonZeroU32::new(number(
                "PP_BACKUP_COORDINATION_STALE_SECONDS",
                DEFAULT_COORDINATION_STALE_SECONDS.get(),
            )?)
            .ok_or(invalid)?,
        }))
    }
}

fn default_backup_host() -> String {
    // A new process ID remains distinguishable on systems without a machine ID.
    std::fs::read_to_string("/etc/machine-id")
        .ok()
        .map(|id| id.trim().to_owned())
        .filter(|id| crate::runtime::hosted::identifier(id))
        .unwrap_or_else(|| Uuid::new_v4().to_string())
}

const INITIAL_GENERATION: NonZeroU64 = NonZeroU64::MIN;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Placement {
    pub sandbox_id: Uuid,
    pub generation: NonZeroU64,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub(crate) enum Request {
    SelfTest {
        account: String,
    },
    Capture {
        sandbox: Sandbox,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sandbox_type: Option<SnapshotType>,
        guest: Guest,
        report_busy: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        distinguish_capture_busy: bool,
        #[serde(default)]
        account: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        placement: Option<CapturePlacement>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        reuse_unchanged: bool,
        /// Remember this backup across a restart until it has ended.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        remember: bool,
        /// The sandbox is being deleted. Keep the copy of its disk until it is stored.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        last: bool,
    },
    StandaloneChecked {
        sandbox_id: Uuid,
        paused_at_ms: u64,
    },
    CopySleep(Box<CopySleep>),
    /// Tells the storage which copies are not needed, because the sandbox ran again.
    SettleSleepCopies,
    /// Which server this is for the control plane. It says so again and again, because the
    /// node does not keep it.
    Enrolled {
        account: String,
        host_id: String,
    },
    /// Shows the last backups of deleted sandboxes that are not stored yet, or lost.
    FinalBackups {
        /// Only theirs. Without this, all that this server has.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        owner: Option<Owner>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        give_up: Option<GiveUp>,
    },
    MarkDeleted {
        account: String,
        placement: Placement,
    },
    MarkExpired {
        account: String,
        placement: Placement,
        expired_at_ms: u64,
    },
    Get {
        id: Uuid,
        #[serde(default)]
        hosted: Option<HostedSource>,
    },
    List {
        cursor: Option<String>,
        #[serde(default)]
        hosted: Option<HostedSource>,
    },
}

/// Last backups that nobody wants to wait for any longer.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GiveUp {
    /// Also what nobody can read any more. Only for somebody on the server itself.
    All,
    Sandboxes(Vec<Uuid>),
}

/// Whose last backup it is. A server without accounts has neither.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Owner {
    pub account: Option<String>,
    pub host: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct CapturePlacement {
    pub generation: NonZeroU64,
    pub host_id: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SnapshotType {
    pub id: String,
    pub revision: String,
}

impl SnapshotType {
    fn public_source(&self, mut sandbox: Sandbox) -> Sandbox {
        sandbox.profile_id.clone_from(&self.id);
        sandbox.template_id.clone_from(&self.id);
        sandbox
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RestoreRevision {
    pub saved_revision: String,
    pub current: SnapshotType,
    pub enrolled_revision: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct HostedSource {
    pub account_id: String,
    pub sandbox_id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_type: Option<SnapshotType>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision_switch: Option<RestoreRevision>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub(crate) enum Reply {
    SelfTest(BackupSelfTest),
    Snapshot(StateSnapshot),
    List(StateSnapshots),
    Checked(bool),
    SleepCopy(SleepCopied),
    FinalBackups(FinalBackups),
    Deleted,
    CaptureBusy,
    Error(BackupError),
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(crate) enum BackupSelfTest {
    Passed,
    Failed { reason: BackupSelfTestFailure },
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum BackupSelfTestFailure {
    NotConfigured,
    Busy,
    StorageUnreachable,
    AccessDenied,
    LocalIo,
    RestoreMismatch,
    Timeout,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u32,
    id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    account_id: Option<String>,
    source: Sandbox,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sandbox_type: Option<SnapshotType>,
    guest: Guest,
    captured_at_ms: u64,
    disk: DiskLayout,
    chunks: Vec<Chunk>,
    uploaded_bytes: u64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Chunk {
    index: u64,
    sha256: String,
}

/// What a backup is made from.
enum Disk<'a> {
    File(&'a mut File),
    /// Every block is in the storage already, because a sleeping sandbox left this server.
    Copied(&'a [Chunk]),
}

impl Manifest {
    fn validate(&self, id: Uuid) -> Result<(), BackupError> {
        if self.version != 1
            || self.id != id
            || self.disk.bytes == 0
            || self.disk.bytes > MAX_DISK_BYTES
            || !self.disk.bytes.is_multiple_of(MIB)
            || self
                .disk
                .base_sha256
                .as_deref()
                .is_some_and(|digest| !valid_digest(digest))
            || self.chunks.iter().any(|chunk| {
                chunk.index >= self.disk.bytes.div_ceil(CHUNK) || !valid_digest(&chunk.sha256)
            })
            || self
                .chunks
                .windows(2)
                .any(|pair| pair[0].index >= pair[1].index)
        {
            return Err(BackupError::Corrupt);
        }
        Ok(())
    }

    /// `generation` is the one that made the backup. The manifest does not contain it.
    fn summary(&self, generation: NonZeroU64) -> StateSnapshot {
        let source = match &self.sandbox_type {
            Some(sandbox_type) => sandbox_type.public_source(self.source.clone()),
            None => self.source.clone(),
        };
        StateSnapshot {
            id: self.id,
            status: BackupStatus::Complete,
            source,
            captured_at_ms: self.captured_at_ms,
            checked_at_ms: None,
            uploaded_bytes: Some(self.uploaded_bytes),
            restore_bytes: Some(self.restore_bytes()),
            generation: self.account_id.as_ref().map(|_| generation.get()),
            error: None,
        }
    }

    /// The length of all blocks. Only the last one of the disk can be shorter.
    fn restore_bytes(&self) -> u64 {
        self.chunks
            .iter()
            .map(|chunk| (self.disk.bytes - chunk.index * CHUNK).min(CHUNK))
            .sum()
    }
}

fn generation(placement: Option<&CapturePlacement>) -> NonZeroU64 {
    placement.map_or(INITIAL_GENERATION, |placement| placement.generation)
}

fn valid_digest(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn checksum(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}

#[derive(Default)]
struct Recovery {
    operations: RecoveryCheck<pp_api::BackupHealthStatus>,
    coordination: Option<Result<BackupCoordination, BackupError>>,
    coordination_failures: u32,
    /// Sleeping sandboxes that the storage did not take or give back, and how often in a row.
    sleep_failures: HashMap<Uuid, u32>,
    busy: Option<(Instant, Instant)>,
}

struct CaptureOptions {
    sandbox_type: Option<SnapshotType>,
    reuse_unchanged: bool,
    remember: bool,
    last: bool,
}

#[derive(Default)]
struct DiskAccess {
    capture: Option<Uuid>,
    upload: Option<(Uuid, NonZeroU64)>,
    deleting: HashMap<Uuid, DeleteQueue>,
}

#[derive(Default)]
struct DeleteQueue {
    count: usize,
    active: bool,
}

struct UploadGuard {
    service: Arc<BackupService>,
    _permit: tokio::sync::OwnedSemaphorePermit,
}

impl Drop for UploadGuard {
    fn drop(&mut self) {
        self.service
            .disk_access
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .upload = None;
        self.service.upload_finished.notify_all();
    }
}

struct DiskAccessGuard<'a> {
    service: &'a BackupService,
    deleting: Option<Uuid>,
}

impl Drop for DiskAccessGuard<'_> {
    fn drop(&mut self) {
        let mut access = self
            .service
            .disk_access
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(id) = self.deleting {
            let queue = access.deleting.get_mut(&id).expect("registered delete");
            queue.count -= 1;
            queue.active = false;
            if queue.count == 0 {
                access.deleting.remove(&id);
            }
            self.service.delete_finished.notify_all();
        } else {
            access.capture = None;
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct PlacementRestore {
    pub generation: NonZeroU64,
    pub lease: pp_vmm::PlacementLease,
}

pub struct BackupService {
    store: Option<S3>,
    policy: Policy,
    rate: u64,
    restore_rate: u64,
    full_verify: Duration,
    transfer: Arc<Semaphore>,
    /// Apart from `transfer`, so that a backup or restore never finds the slot taken by
    /// a copy of a sleeping sandbox. The copy waits for them instead.
    sleep_copy: Arc<Semaphore>,
    /// Since when this process knows that the process of a transfer has exited.
    dead_transfers: Mutex<HashMap<Uuid, Instant>>,
    /// The name of this server at the control plane, once the runtime has said it.
    enrolled_host: Mutex<Option<String>>,
    /// By sandbox, a copy that its release found to be incomplete.
    broken_copies: Mutex<HashMap<Uuid, Uuid>>,
    /// Sandboxes on their way back from the backup storage.
    sleep_returns: Mutex<HashMap<Uuid, sleep_return::Progress>>,
    sleep_return_slots: Arc<Semaphore>,
    disk_access: Mutex<DiskAccess>,
    delete_finished: Condvar,
    upload_finished: Condvar,
    bases: Mutex<Bases>,
    reads: Semaphore,
    self_test: Semaphore,
    checks_dir: Option<PathBuf>,
    missing_publications: Mutex<HashMap<Uuid, Instant>>,
    #[cfg(test)]
    unchanged_disk_reads: std::sync::atomic::AtomicUsize,
    jobs: Mutex<VecDeque<StateSnapshot>>,
    recovery: Mutex<Recovery>,
    coordination_stale_seconds: NonZeroU32,
    stopping: AtomicBool,
    finals: Mutex<final_backup::Finals>,
    /// Held for writing while it is decided how a last backup ended, so that there is only
    /// one answer and no record comes back.
    final_files: RwLock<()>,
    #[cfg(test)]
    before_loss: Mutex<Option<final_backup::BeforeLoss>>,
    /// Held by the thread that uploads final backups.
    final_worker: Mutex<()>,
    final_upload: Mutex<()>,
    /// The storage accepts old requests, so there is nothing to ask before this.
    next_proof: Mutex<Option<Instant>>,
}

/// Backups were turned off while last backups waited. Only their disks can be counted then,
/// and nobody knows whose they are.
pub(crate) fn final_disks_without_backups(
    vmm: &dyn Vmm,
    owner: Option<&Owner>,
    give_up: Option<&GiveUp>,
) -> Reply {
    if owner.is_some() || matches!(give_up, Some(GiveUp::Sandboxes(_))) {
        return Reply::Error(BackupError::Disabled);
    }
    let discard = give_up.is_some();
    match vmm.final_disks(discard) {
        Ok(count) => {
            if discard && count > 0 {
                tracing::error!(
                    count,
                    "final backups given up, and backups are off, so health cannot show it"
                );
            }
            let (waiting, given_up) = if discard { (0, count) } else { (count, 0) };
            Reply::FinalBackups(FinalBackups {
                waiting,
                given_up,
                sandbox_ids: Vec::new(),
                lost_sandbox_ids: Vec::new(),
            })
        }
        Err(error) => {
            tracing::error!(%error, "could not read the disks of final backups");
            Reply::Error(BackupError::Capture)
        }
    }
}

impl BackupService {
    #[cfg(test)]
    pub(crate) fn with_test_store(address: std::net::SocketAddr) -> Self {
        Self::new(
            Some(s3::tests::test_store(address)),
            Policy::default(),
            MIB,
            MIB,
            Duration::ZERO,
            DEFAULT_COORDINATION_STALE_SECONDS,
        )
    }

    pub async fn load(
        state_dir: &Path,
        host_rate: u64,
        host_restore_rate: u64,
    ) -> Option<Arc<Self>> {
        let (store, policy, rate, restore_rate, full_verify, stale_seconds) =
            match Config::from_env() {
                Ok(None) => return None,
                Err(_) => {
                    tracing::warn!("invalid state backup configuration");
                    (
                        None,
                        Policy::default(),
                        0,
                        0,
                        DEFAULT_FULL_VERIFY,
                        DEFAULT_COORDINATION_STALE_SECONDS,
                    )
                }
                Ok(Some(config)) => {
                    let rate = (u64::from(config.rate.get()) * MIB).min(host_rate);
                    let restore_rate =
                        (u64::from(config.restore_rate.get()) * MIB).min(host_restore_rate);
                    let mut policy = config.policy;
                    // The API can invalidate retry delays without learning the bucket name.
                    let mut destination = Sha256::new();
                    for part in [
                        config.bucket.as_str(),
                        config.region.as_str(),
                        config.endpoint.as_deref().unwrap_or_default(),
                        config.prefix.as_str(),
                        config.account.as_deref().unwrap_or_default(),
                    ] {
                        destination.update((part.len() as u64).to_be_bytes());
                        destination.update(part.as_bytes());
                    }
                    policy.destination_revision = Some(u64::from_be_bytes(
                        destination.finalize()[..8]
                            .try_into()
                            .expect("eight digest bytes"),
                    ));
                    let stale_seconds = config.coordination_stale_seconds;
                    let full_verify = config.full_verify;
                    (
                        Some(S3::new(config).await),
                        policy,
                        rate,
                        restore_rate,
                        full_verify,
                        stale_seconds,
                    )
                }
            };
        let service = Self::new(
            store,
            policy,
            rate,
            restore_rate,
            full_verify,
            stale_seconds,
        );
        Some(service.start(state_dir))
    }

    /// Goes on with what an earlier process left, and repeats it every minute.
    fn start(mut self, state_dir: &Path) -> Arc<Self> {
        self.checks_dir = Some(state_dir.join("backup-checks"));
        if let Err(error) = self.find_final_backups() {
            tracing::error!(%error, "could not look for final backups that are not stored yet");
        }
        let service = Arc::new(self);
        if service.store.is_none() {
            service.record(
                Err(BackupError::Unavailable),
                RecoveryErrorClass::Configuration,
            );
        } else {
            let service = Arc::downgrade(&service);
            tokio::spawn(async move {
                let mut ticks = tokio::time::interval(COORDINATION_POLL_INTERVAL);
                ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    ticks.tick().await;
                    let Some(service) = service.upgrade() else {
                        break;
                    };
                    if service.stopping.load(Ordering::Acquire) {
                        break;
                    }
                    let cleanup = Arc::clone(&service);
                    let _ = tokio::task::spawn_blocking(move || cleanup.bases().expire()).await;
                    service.poll_coordination().await;
                    // Apart from this loop, because an upload can take hours.
                    let finals = Arc::clone(&service);
                    tokio::task::spawn_blocking(move || finals.upload_finals());
                }
            });
        }
        service
    }

    fn new(
        store: Option<S3>,
        policy: Policy,
        rate: u64,
        restore_rate: u64,
        full_verify: Duration,
        coordination_stale_seconds: NonZeroU32,
    ) -> Self {
        Self {
            store,
            policy,
            rate,
            restore_rate,
            full_verify,
            transfer: Arc::new(Semaphore::new(1)),
            sleep_copy: Arc::new(Semaphore::new(1)),
            dead_transfers: Mutex::default(),
            enrolled_host: Mutex::default(),
            broken_copies: Mutex::default(),
            sleep_returns: Mutex::default(),
            sleep_return_slots: Arc::new(Semaphore::new(sleep_return::AT_ONCE)),
            disk_access: Mutex::default(),
            delete_finished: Condvar::new(),
            upload_finished: Condvar::new(),
            bases: Mutex::new(Bases::default()),
            reads: Semaphore::new(4),
            self_test: Semaphore::new(1),
            checks_dir: None,
            missing_publications: Mutex::default(),
            #[cfg(test)]
            unchanged_disk_reads: std::sync::atomic::AtomicUsize::new(0),
            jobs: Mutex::new(VecDeque::new()),
            recovery: Mutex::new(Recovery::default()),
            coordination_stale_seconds,
            stopping: AtomicBool::new(false),
            finals: Mutex::default(),
            final_files: RwLock::default(),
            #[cfg(test)]
            before_loss: Mutex::default(),
            final_worker: Mutex::default(),
            final_upload: Mutex::default(),
            next_proof: Mutex::default(),
        }
    }

    pub fn stop(&self) {
        self.stopping.store(true, Ordering::Release);
    }

    pub(crate) async fn self_test(&self, account: Option<&str>) -> BackupSelfTest {
        use BackupSelfTestFailure::*;
        let Ok(store) = self.store() else {
            return BackupSelfTest::Failed {
                reason: NotConfigured,
            };
        };
        if !self.policy.hosted
            || account.is_some_and(|account| store.check_account(Some(account)).is_err())
        {
            return BackupSelfTest::Failed {
                reason: NotConfigured,
            };
        }
        let Ok(_permit) = self.self_test.try_acquire() else {
            return BackupSelfTest::Failed { reason: Busy };
        };
        store.test_backup().await
    }

    fn jobs(&self) -> std::sync::MutexGuard<'_, VecDeque<StateSnapshot>> {
        self.jobs.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn bases(&self) -> std::sync::MutexGuard<'_, Bases> {
        self.bases.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn enrolled_host(&self) -> std::sync::MutexGuard<'_, Option<String>> {
        self.enrolled_host
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    async fn end_dead_cleanups(&self, store: &S3) {
        let next = |next: Option<Instant>| {
            let mut slot = self
                .next_proof
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            std::mem::replace(&mut *slot, next)
        };
        let wait = next(None);
        if wait.is_some_and(|at| Instant::now() < at) {
            next(wait);
            return;
        }
        match store.end_dead_cleanups().await {
            Ok(true) => {}
            Ok(false) => {
                next(Some(Instant::now() + Duration::from_secs(60 * 60)));
            }
            Err(error) => {
                tracing::debug!(?error, "could not check what a cleanup left behind");
            }
        }
    }

    /// A node that crashed or a server that was restarted during a backup or a restore left
    /// a registration, and no cleanup can run until it is gone. The last request of the
    /// earlier process may still arrive for a while.
    async fn end_dead_transfers(&self, store: &S3, wait: Duration) {
        let enrolled = self.enrolled_host().clone();
        let enrolled = enrolled.as_deref();
        let dead = match store.dead_local_transfers(enrolled).await {
            Ok(dead) => dead,
            Err(error) => {
                tracing::debug!(?error, "could not look for transfers of an earlier process");
                return;
            }
        };
        let due: Vec<_> = {
            let mut seen = self
                .dead_transfers
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            seen.retain(|holder, _| dead.contains(holder));
            dead.into_iter()
                .filter(|holder| {
                    let since = seen.entry(*holder).or_insert_with(Instant::now);
                    since.elapsed() >= wait
                })
                .collect()
        };
        for holder in due {
            let cleared = store
                .clear_local_holder(holder, false, enrolled, std::future::ready(()))
                .await;
            if let Err(error) = cleared {
                tracing::debug!(%holder, ?error, "could not end a transfer of an earlier process");
            }
        }
    }

    async fn poll_coordination(&self) {
        let result = async {
            let store = self.store()?;
            self.end_dead_cleanups(store).await;
            self.end_dead_transfers(store, fence::FENCE_WAIT).await;
            let registrations = store.registrations().await?;
            Ok(BackupCoordination {
                gc_blocks_transfers: registrations.gc.is_some(),
                gc_unconfirmed_write: registrations.unconfirmed_gc,
                unfinished_cleanups: registrations.unfinished_cleanups as u32,
                deletes_settle_at_ms: registrations.deletes_settle_at_ms,
                oldest_registration: registrations
                    .gc
                    .or_else(|| registrations.transfers.into_iter().next()),
            })
        }
        .await;
        let failed = match &result {
            Ok(coordination) => {
                coordination.gc_unconfirmed_write
                    || coordination
                        .oldest_registration
                        .as_ref()
                        .is_some_and(|entry| {
                            entry.age_seconds.is_none_or(|age| {
                                age >= u64::from(self.coordination_stale_seconds.get())
                            })
                        })
            }
            Err(_) => true,
        };
        let mut recovery = self
            .recovery
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        recovery.coordination_failures = if failed {
            recovery.coordination_failures.saturating_add(1)
        } else {
            0
        };
        recovery.coordination = Some(result);
    }

    pub(crate) fn status(&self, resume_failed: bool) -> (Policy, BackupHealth) {
        let incremental_mismatch = self.bases().is_disabled();
        let recovery = self
            .recovery
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut check = recovery.operations.clone();
        if !self.policy.captures_enabled() && check.status != pp_api::BackupHealthStatus::Failed {
            check.status = pp_api::BackupHealthStatus::Off;
        }
        let sleep_failures = recovery.sleep_failures.values().copied().max();
        let storage_failures = sleep_failures
            .unwrap_or_default()
            .max(recovery.coordination_failures);
        if resume_failed || incremental_mismatch || storage_failures > 0 {
            check.status = pp_api::BackupHealthStatus::Failed;
            check.degraded = true;
            check.consecutive_failures = check.consecutive_failures.max(storage_failures).max(1);
            check.last_error_class = Some(if resume_failed {
                RecoveryErrorClass::Node
            } else {
                RecoveryErrorClass::Backup
            });
        }
        let (final_backups_waiting, final_backups_lost) = self.final_backups();
        let (coordination, coordination_error) = match &recovery.coordination {
            Some(Ok(coordination)) => (Some(coordination.clone()), None),
            Some(Err(error)) => (None, Some(*error)),
            None => (None, None),
        };
        (
            self.policy,
            BackupHealth {
                check,
                coordination,
                coordination_error,
                settings: self.policy.retention_days.map(|days| BackupSettings {
                    interval_seconds: self.policy.schedule_seconds.map_or(0, NonZeroU32::get),
                    on_pause: self.policy.on_pause,
                    on_stop: self.policy.on_stop,
                    retention_days: days.get(),
                }),
                hosted: self.policy.hosted,
                final_backups_waiting,
                final_backups_lost,
                // Only the server process knows.
                sleepers_not_copied: 0,
            },
        )
    }

    fn record(&self, result: Result<(), BackupError>, class: RecoveryErrorClass) {
        let mut recovery = self
            .recovery
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if matches!(result, Err(BackupError::Busy)) {
            let now = Instant::now();
            let grace = Duration::from_secs(5);
            let (since, last) = recovery.busy.get_or_insert((now, now));
            if now.duration_since(*last) > grace * 2 {
                *since = now;
            }
            *last = now;
            if now.duration_since(*since) >= grace {
                recovery.operations.record_failure(
                    pp_api::BackupHealthStatus::Failed,
                    RecoveryErrorClass::Capacity,
                    NonZeroU32::MIN,
                );
            }
            return;
        }
        recovery.busy = None;
        match result {
            Ok(()) => recovery.operations.record_success(
                pp_api::BackupHealthStatus::Complete,
                pp_vmm::unix_millis().ok(),
            ),
            Err(error) => {
                recovery.operations.record_failure(
                    pp_api::BackupHealthStatus::Failed,
                    class,
                    NonZeroU32::MIN,
                );
                tracing::warn!(?error, "state backup operation failed");
            }
        }
    }

    /// A copy can also end because the sandbox woke, or because its own files are damaged.
    /// Anything else is a storage that does not work, or something wrong in it.
    fn record_sleep_storage(&self, sandbox: Uuid, result: Result<(), BackupError>) {
        let mut recovery = self
            .recovery
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        match result {
            Ok(()) => drop(recovery.sleep_failures.remove(&sandbox)),
            Err(BackupError::Busy | BackupError::Capture) => {}
            Err(_) => {
                let failures = recovery.sleep_failures.entry(sandbox).or_default();
                *failures = failures.saturating_add(1);
            }
        }
    }

    /// A sandbox that is gone, or that runs again, has no more trouble with the storage,
    /// unless old copies of it are not marked yet.
    fn forget_sleep_failures(
        &self,
        vmm: &dyn Vmm,
        unmarked: &[(Uuid, Vec<pp_vmm::SleepCopyNote>)],
    ) {
        let Ok(power) = vmm.power_inventory() else {
            return;
        };
        let mut recovery = self
            .recovery
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        recovery.sleep_failures.retain(|id, _| {
            power.sleeping.contains_key(id) || unmarked.iter().any(|(sandbox, _)| sandbox == id)
        });
    }

    fn record_missed_final_capture(&self) {
        let mut recovery = self
            .recovery
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        recovery.operations.record_failure(
            pp_api::BackupHealthStatus::Failed,
            RecoveryErrorClass::Capacity,
            NonZeroU32::MIN,
        );
    }

    async fn register_upload<'a>(
        &self,
        store: &'a S3,
        host_id: Option<&str>,
    ) -> Result<s3::Guard<'a>, BackupError> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            match store.transfer_as(host_id).await {
                Err(BackupError::Busy) if !self.stopping.load(Ordering::Acquire) => {
                    self.record(Err(BackupError::Busy), RecoveryErrorClass::Capacity);
                    let millis = 150 + u64::from(Uuid::new_v4().as_bytes()[0]);
                    if tokio::time::timeout_at(
                        deadline,
                        tokio::time::sleep(Duration::from_millis(millis)),
                    )
                    .await
                    .is_err()
                    {
                        return Err(BackupError::Busy);
                    }
                }
                result => return result,
            }
        }
    }

    fn store(&self) -> Result<&S3, BackupError> {
        self.store.as_ref().ok_or(BackupError::Unavailable)
    }

    pub(crate) fn call(self: &Arc<Self>, shared: &Arc<dyn Vmm>, request: Request) -> Reply {
        let vmm = &**shared;
        let result = match request {
            Request::SelfTest { account } => Ok(Reply::SelfTest(
                Handle::current().block_on(self.self_test(Some(&account))),
            )),
            Request::Capture {
                sandbox,
                sandbox_type,
                guest,
                report_busy,
                distinguish_capture_busy,
                account,
                placement,
                reuse_unchanged,
                remember,
                last,
            } => {
                let result = self.check_account(account.as_deref()).and_then(|()| {
                    self.capture(
                        vmm,
                        sandbox,
                        guest,
                        account,
                        placement,
                        CaptureOptions {
                            last,
                            sandbox_type,
                            reuse_unchanged,
                            remember,
                        },
                    )
                });
                match result {
                    Ok(Reply::CaptureBusy) if !distinguish_capture_busy => Err(BackupError::Busy),
                    Err(BackupError::Busy) if report_busy => {
                        if distinguish_capture_busy {
                            self.record_missed_final_capture();
                        } else {
                            tracing::debug!("backup deferred while the upload worker is occupied");
                        }
                        Err(BackupError::Busy)
                    }
                    result => result,
                }
            }
            Request::StandaloneChecked {
                sandbox_id,
                paused_at_ms,
            } => self.check_account(None).map(|()| {
                Reply::Checked(
                    self.checked(sandbox_id)
                        .is_some_and(|checked| checked.at_ms > paused_at_ms),
                )
            }),
            Request::CopySleep(request) => self.copy_sleep(shared, *request).map(Reply::SleepCopy),
            Request::SettleSleepCopies => self
                .settle_sleep_copies(vmm)
                .map(|()| Reply::SleepCopy(SleepCopied::Done)),
            Request::Enrolled { account, host_id } => {
                self.check_account(Some(&account)).map(|()| {
                    *self.enrolled_host() = Some(host_id);
                    Reply::Checked(true)
                })
            }
            Request::FinalBackups { owner, give_up } => self
                .list_final_backups(vmm, owner.as_ref(), give_up.as_ref())
                .map(Reply::FinalBackups),
            Request::MarkDeleted { account, placement } => {
                self.mark_retired(&account, &placement, None)
            }
            Request::MarkExpired {
                account,
                placement,
                expired_at_ms,
            } => self.mark_expired(&account, &placement, expired_at_ms),
            Request::Get { id, hosted } => self
                .check_source(hosted.as_ref())
                .and_then(|source| self.lookup(id, source).map(Reply::Snapshot)),
            Request::List { cursor, hosted } => self
                .check_source(hosted.as_ref())
                .and_then(|source| self.list(cursor, source).map(Reply::List)),
        };
        result.unwrap_or_else(Reply::Error)
    }

    fn mark_retired(
        &self,
        account: &str,
        placement: &Placement,
        expires: Option<u64>,
    ) -> Result<Reply, BackupError> {
        self.check_account(Some(account))?;
        // After the mark, a cleanup can remove the copy. The runtime asks again.
        if expires.is_none() && self.final_needs_copy(placement.sandbox_id) {
            return Err(BackupError::Busy);
        }
        Handle::current().block_on(self.store()?.mark_retired(placement, expires))?;
        Ok(Reply::Deleted)
    }

    /// The disk is gone by now. A last backup can still be owed from the time when backups
    /// were on, and it may need the copy.
    fn mark_expired(
        &self,
        account: &str,
        placement: &Placement,
        expired_at_ms: u64,
    ) -> Result<Reply, BackupError> {
        if self.policy.captures_enabled() {
            return self.mark_retired(account, placement, Some(expired_at_ms));
        }
        self.check_account(Some(account))?;
        // After the mark, a cleanup can remove the copy. The runtime asks again.
        if self.final_needs_copy(placement.sandbox_id) {
            return Err(BackupError::Busy);
        }
        let store = self.store()?;
        Handle::current().block_on(store.mark_expired_without_backups(placement, expired_at_ms))?;
        Ok(Reply::Deleted)
    }

    fn check_account(&self, account: Option<&str>) -> Result<(), BackupError> {
        self.store()?.check_account(account)
    }

    fn check_source(&self, source: Option<&HostedSource>) -> Result<Option<Uuid>, BackupError> {
        self.check_account(source.map(|source| source.account_id.as_str()))?;
        Ok(source.map(|source| source.sandbox_id))
    }

    fn capture(
        self: &Arc<Self>,
        vmm: &dyn Vmm,
        source: Sandbox,
        guest: Guest,
        account: Option<String>,
        placement: Option<CapturePlacement>,
        options: CaptureOptions,
    ) -> Result<Reply, BackupError> {
        self.store()?;
        if options.last {
            let manifest = Manifest {
                version: 1,
                id: Uuid::new_v4(),
                account_id: account,
                source,
                sandbox_type: options.sandbox_type.clone(),
                guest,
                captured_at_ms: 0,
                disk: pp_vmm::DiskLayout {
                    bytes: 0,
                    base_sha256: None,
                },
                chunks: Vec::new(),
                uploaded_bytes: 0,
            };
            return self.capture_final(vmm, manifest, placement, &options);
        }
        let (upload, reading) = {
            let mut access = self
                .disk_access
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if access.deleting.contains_key(&source.id) || access.capture == Some(source.id) {
                return Ok(Reply::CaptureBusy);
            }
            let permit = Arc::clone(&self.transfer)
                .try_acquire_owned()
                .map_err(|_| BackupError::Busy)?;
            access.capture = Some(source.id);
            access.upload = placement
                .as_ref()
                .map(|placement| (source.id, placement.generation));
            (
                UploadGuard {
                    service: Arc::clone(self),
                    _permit: permit,
                },
                DiskAccessGuard {
                    service: self,
                    deleting: None,
                },
            )
        };
        if let Some(placement) = &placement {
            vmm.check_placement_capture(source.id, placement.generation.get())
                .map_err(|_| BackupError::Busy)?;
        }
        let captured = self.capture_source(vmm, source.id);
        let (mut disk, layout, captured_at_ms) = match captured {
            Ok(disk) => disk,
            Err(VmmError::SleepBusy) => return Ok(Reply::CaptureBusy),
            Err(error) => {
                tracing::warn!(sandbox = %source.id, %error, "could not capture sandbox disk");
                self.record(Err(BackupError::Capture), RecoveryErrorClass::Node);
                return Err(BackupError::Capture);
            }
        };
        if layout.bytes > MAX_DISK_BYTES {
            self.record(Err(BackupError::Limit), RecoveryErrorClass::Capacity);
            return Err(BackupError::Limit);
        }
        let id = Uuid::new_v4();
        let summary = StateSnapshot {
            id,
            status: BackupStatus::Pending,
            source: options.sandbox_type.as_ref().map_or_else(
                || source.clone(),
                |sandbox_type| sandbox_type.public_source(source.clone()),
            ),
            captured_at_ms,
            checked_at_ms: None,
            uploaded_bytes: None,
            restore_bytes: None,
            generation: account
                .as_ref()
                .map(|_| generation(placement.as_ref()).get()),
            error: None,
        };
        if options.remember {
            self.record_accepted(&summary, account.is_some())?;
        }
        self.jobs().push_front(summary.clone());
        // Publication uses the staged file. A delete can now remove the original disk.
        drop(reading);
        let service = Arc::clone(self);
        let mut manifest = Manifest {
            version: 1,
            id,
            account_id: account,
            source,
            sandbox_type: options.sandbox_type,
            guest,
            captured_at_ms,
            disk: layout,
            chunks: Vec::new(),
            uploaded_bytes: 0,
        };
        tokio::task::spawn_blocking(move || {
            let _upload = upload;
            let source_id = manifest.source.id;
            let base = service.bases().take(source_id);
            let result = match &mut disk {
                Captured::File(disk) => service.complete_capture(
                    disk.file.as_file_mut(),
                    &mut manifest,
                    base.as_ref(),
                    placement.as_ref(),
                    options.reuse_unchanged,
                ),
                Captured::Away(away) => service.back_up_copy(
                    &|| Ok(()),
                    away,
                    &mut manifest,
                    placement.as_ref(),
                    options.reuse_unchanged,
                ),
            };
            drop(base);
            if let Ok(verified_at) = result
                && !service.full_verify.is_zero()
                && let Captured::File(disk) = disk
            {
                // The unlinked capture stays private to this process. Its
                // allocated blocks count in statvfs, and it cannot grow.
                service
                    .bases()
                    .retain(disk.file.into_file(), manifest, verified_at);
            }
            let mut jobs = service
                .jobs
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if let Err(error) = result {
                if let Some(job) = jobs.iter_mut().find(|job| job.id == id) {
                    job.status = BackupStatus::Failed;
                    job.error = Some(error);
                }
                service.shorten(&mut jobs);
            } else {
                jobs.retain(|job| {
                    job.id != id
                        && (job.source.id != source_id || job.status == BackupStatus::Pending)
                });
            }
            drop(jobs);
            if options.remember {
                service.forget_accepted(id);
            }
        });
        Ok(Reply::Snapshot(summary))
    }

    pub(crate) fn placement_final_snapshot(
        &self,
        id: Uuid,
        generation: u64,
        deadline_us: u64,
    ) -> pp_api::placement::FinalSnapshot {
        use pp_api::placement::FinalSnapshot;

        let unknown = |reason: &str| FinalSnapshot::Unknown {
            reason: reason.into(),
        };
        let (Some(store), Some(through)) = (&self.store, NonZeroU64::new(generation)) else {
            return unknown("storage_unavailable");
        };
        let remaining =
            || Duration::from_micros(deadline_us.saturating_sub(pp_vmm::create_clock_us()));
        {
            let uploading = |access: &DiskAccess| {
                access
                    .upload
                    .is_some_and(|(sandbox, generation)| sandbox == id && generation <= through)
            };
            let access = self
                .disk_access
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let (access, _) = self
                .upload_finished
                .wait_timeout_while(access, remaining(), |access| uploading(access))
                .unwrap_or_else(|error| error.into_inner());
            if uploading(&access) {
                return unknown("upload_pending");
            }
        }
        let known =
            |CommittedSnapshot { id, generation }: CommittedSnapshot| FinalSnapshot::Known {
                snapshot_id: id,
                generation: generation.get(),
                disk: None,
            };
        if let Some(dir) = self.checks_dir.as_deref() {
            match Publication::latest(dir, &store.publication_prefix(id), through) {
                Ok(Some((generation, key, mut record))) => {
                    let placement = Placement {
                        sandbox_id: id,
                        generation,
                    };
                    let resolved = Handle::current().block_on(async {
                        tokio::time::timeout(
                            remaining(),
                            self.settle_publication(store, &placement, &mut record),
                        )
                        .await
                    });
                    match resolved {
                        Ok(Ok(PublicationReceipt::Committed)) => {
                            if let Err(error) = record.save(dir, &key) {
                                tracing::warn!(sandbox=%id, ?error, "could not save reconciled publication");
                            }
                            if generation == through {
                                return known(CommittedSnapshot {
                                    id: record.snapshot.expect("verified publication").id,
                                    generation,
                                });
                            }
                        }
                        Ok(Ok(PublicationReceipt::Abandoned)) => {
                            if let Err(error) = record.save(dir, &key) {
                                tracing::warn!(sandbox=%id, ?error, "could not save cleared publication");
                            }
                            // A refused or removed publication can expose an
                            // older snapshot. Obtain it from current inventory.
                        }
                        Ok(Ok(PublicationReceipt::Missing)) => return unknown("upload_pending"),
                        Ok(Err(BackupError::Corrupt)) => {
                            let snapshot = record.snapshot.expect("unreadable publication").id;
                            tracing::warn!(%snapshot, "could not verify placement publication");
                            return unknown(&format!("unreadable_snapshot:{snapshot}"));
                        }
                        Err(_) => return unknown("deadline"),
                        Ok(Err(error)) => {
                            tracing::warn!(sandbox=%id, ?error, "could not reconcile placement publication");
                            return unknown("storage_unavailable");
                        }
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(sandbox=%id, ?error, "could not read placement publication records");
                    return unknown("storage_unavailable");
                }
            }
        }

        // The node fence and the sandbox's settled upload make this a read-only scan.
        let cancelled = AtomicBool::new(false);
        let check = CreateCheck::new(&cancelled, deadline_us);
        match Handle::current().block_on(store.final_placement_snapshot(id, through, check)) {
            Ok(Some(snapshot)) => known(snapshot),
            Ok(None) => FinalSnapshot::None,
            Err(RestoreError::UnreadablePlacementSnapshot(snapshot)) => {
                unknown(&format!("unreadable_snapshot:{snapshot}"))
            }
            Err(_) if remaining().is_zero() => unknown("deadline"),
            Err(error) => {
                tracing::warn!(sandbox=%id, ?error, "could not verify final placement snapshot");
                unknown("storage_unavailable")
            }
        }
    }

    async fn settle_publication(
        &self,
        store: &S3,
        placement: &Placement,
        record: &mut Publication,
    ) -> Result<PublicationReceipt, BackupError> {
        let Some(snapshot) = record.snapshot else {
            return Ok(PublicationReceipt::Abandoned);
        };
        let mut receipt = store
            .publication_receipt(
                placement.sandbox_id,
                snapshot.id,
                placement.generation,
                snapshot.sequence,
            )
            .await?;
        if receipt == PublicationReceipt::Missing {
            if snapshot.confirmed {
                receipt = PublicationReceipt::Abandoned;
            } else {
                let quiesced = record.writer.as_ref().is_some_and(|writer| {
                    writer.closed
                        || fence::publication_writer_quiesced(writer.boot, writer.process.as_ref())
                });
                if !quiesced {
                    return Ok(receipt);
                }
                // Wait one S3 operation timeout after observing both writer
                // quiescence and a missing object, giving a delivered PUT
                // time to finish. The conditional fence arbitrates even a
                // later write, so correctness does not depend on the grace.
                let elapsed = self
                    .missing_publications
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .entry(snapshot.id)
                    .or_insert_with(Instant::now)
                    .elapsed();
                if elapsed < s3::PUBLICATION_GRACE {
                    return Ok(receipt);
                }
                receipt = store
                    .fence_publication(
                        placement.sandbox_id,
                        snapshot.id,
                        placement.generation,
                        snapshot.sequence,
                    )
                    .await?;
            }
        }
        match receipt {
            PublicationReceipt::Committed => {
                record.snapshot = Some(checks::PublicationSnapshot {
                    confirmed: true,
                    ..snapshot
                });
                record.previous = None;
                record.writer = None;
            }
            PublicationReceipt::Abandoned => {
                record.snapshot = record.previous.take();
                record.writer = None;
            }
            PublicationReceipt::Missing => return Ok(receipt),
        }
        self.missing_publications
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&snapshot.id);
        Ok(receipt)
    }

    pub(crate) fn capturing_disk(&self, id: Uuid) -> bool {
        self.disk_access
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .capture
            == Some(id)
    }

    pub(crate) fn with_disk_delete<T>(
        &self,
        id: Uuid,
        delete: impl FnOnce() -> Result<T, VmmError>,
    ) -> Result<T, VmmError> {
        {
            let mut access = self
                .disk_access
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if access.capture == Some(id) {
                return Err(VmmError::SleepBusy);
            }
            // Keep captures out until both the active delete and its waiters finish.
            access.deleting.entry(id).or_default().count += 1;
            let mut access = self
                .delete_finished
                .wait_while(access, |access| access.deleting[&id].active)
                .unwrap_or_else(|error| error.into_inner());
            access
                .deleting
                .get_mut(&id)
                .expect("registered delete")
                .active = true;
        }
        let _guard = DiskAccessGuard {
            service: self,
            deleting: Some(id),
        };
        delete()
    }

    pub(crate) fn requires_stop_capture(&self) -> bool {
        self.policy.hosted && self.policy.on_stop
    }

    pub(crate) fn disk_capture_for_release(
        &self,
        id: Uuid,
        probe_only: bool,
    ) -> Option<StateSnapshot> {
        let unfinished = self
            .jobs
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .find(|job| {
                job.source.id == id
                    && match job.status {
                        BackupStatus::Pending => true,
                        // With backups off nothing repeats a failed one, unless it was
                        // the last backup of a stopped sandbox.
                        BackupStatus::Failed => {
                            self.policy.captures_enabled()
                                || job.source.state == pp_api::SandboxState::Dead
                        }
                        BackupStatus::Complete => false,
                    }
            })
            .cloned();
        // A probe must be able to find a completed stopped capture whose
        // acknowledgement was lost, even after the node has restarted.
        unfinished.or_else(|| {
            probe_only
                .then(|| self.checked(id)?.stopped_snapshot)
                .flatten()
        })
    }

    fn checked(&self, sandbox: Uuid) -> Option<Checked> {
        Checked::load(self.checks_dir.as_deref()?, sandbox)
    }

    fn complete_capture(
        &self,
        file: &mut File,
        manifest: &mut Manifest,
        base: Option<&Base>,
        placement: Option<&CapturePlacement>,
        reuse_unchanged: bool,
    ) -> Result<Instant, BackupError> {
        self.complete_capture_while(
            &|| Ok(()),
            Disk::File(file),
            manifest,
            base,
            placement,
            reuse_unchanged,
        )
    }

    /// Asks `may_go_on` before each block. It can wait, or end the upload.
    fn complete_capture_while(
        &self,
        may_go_on: &dyn Fn() -> Result<(), BackupError>,
        disk: Disk<'_>,
        manifest: &mut Manifest,
        base: Option<&Base>,
        placement: Option<&CapturePlacement>,
        reuse_unchanged: bool,
    ) -> Result<Instant, BackupError> {
        let mut released = Ok(());
        let result = self.store_capture(
            may_go_on,
            disk,
            manifest,
            base,
            placement,
            reuse_unchanged,
            &mut released,
        );
        // The only place that tells the health how a capture ended, so none is missed.
        self.record(result.map(drop).and(released), RecoveryErrorClass::Backup);
        result
    }

    /// `released` says whether the storage knows that the upload is over.
    #[allow(clippy::too_many_arguments)]
    fn store_capture(
        &self,
        may_go_on: &dyn Fn() -> Result<(), BackupError>,
        mut disk: Disk<'_>,
        manifest: &mut Manifest,
        base: Option<&Base>,
        placement: Option<&CapturePlacement>,
        reuse_unchanged: bool,
        released: &mut Result<(), BackupError>,
    ) -> Result<Instant, BackupError> {
        let attempt = manifest.id;
        let at = manifest.captured_at_ms;
        let generation = generation(placement);
        if reuse_unchanged {
            let checked =
                self.confirm_unchanged(may_go_on, &mut disk, manifest, base, placement)?;
            if let Some((canonical, verified_at, verified_at_ms)) = checked {
                self.save_check(attempt, &canonical, generation, at, verified_at_ms)?;
                *manifest = canonical;
                tracing::info!(%attempt, snapshot = %manifest.id, checked_at_ms = at, "backup checked unchanged");
                return Ok(verified_at);
            }
        }
        if let Some(dir) = &self.checks_dir {
            Checked::clear(dir, manifest.source.id)?;
        }
        let verified_at = self.upload(may_go_on, disk, manifest, base, placement, released)?;
        let verified_at_ms = pp_vmm::unix_millis()
            .unwrap_or(at)
            .saturating_sub(verified_at.elapsed().as_millis() as u64);
        if let Err(error) = self.save_check(attempt, manifest, generation, at, verified_at_ms) {
            // Snapshot publication is already durable. A missing index forces a
            // normal export next time instead of guessing that data is unchanged.
            tracing::warn!(snapshot = %manifest.id, ?error, "could not save backup check index");
        }
        Ok(verified_at)
    }

    fn save_check(
        &self,
        attempt: Uuid,
        manifest: &Manifest,
        generation: NonZeroU64,
        at: u64,
        verified_at_ms: u64,
    ) -> Result<(), BackupError> {
        self.checks_dir.as_deref().map_or(Ok(()), |dir| {
            Checked::save(dir, attempt, manifest, generation, at, verified_at_ms)
        })
    }

    fn confirm_unchanged(
        &self,
        may_go_on: &dyn Fn() -> Result<(), BackupError>,
        disk: &mut Disk<'_>,
        request: &Manifest,
        base: Option<&Base>,
        placement: Option<&CapturePlacement>,
    ) -> Result<Option<(Manifest, Instant, u64)>, BackupError> {
        let Some(last) = self.checked(request.source.id) else {
            return Ok(None);
        };
        let source = request.account_id.as_ref().map(|_| request.source.id);
        let generation = generation(placement);
        let Ok((previous, modified_ms)) = Handle::current().block_on(
            self.store()?
                .manifest_for_generation(last.snapshot, source, generation),
        ) else {
            return Ok(None);
        };
        if previous.source.id != request.source.id
            || previous.disk != request.disk
            || previous.source.profile_id != request.source.profile_id
            || previous.source.template_id != request.source.template_id
            || previous.source.state != request.source.state
            || previous.source.labels != request.source.labels
            || previous.guest != request.guest
        {
            return Ok(None);
        }
        // Keep standalone backups readable by maintenance binaries with
        // their original age-only retention policy.
        if source.is_none()
            && modified_ms.is_none_or(|modified| {
                request.captured_at_ms.saturating_sub(modified) >= 86_400_000
            })
        {
            return Ok(None);
        }
        let now_ms = pp_vmm::unix_millis().map_err(|_| BackupError::Unavailable)?;
        let recently_verified = last.verified_at_ms.and_then(|at| {
            let age = Duration::from_millis(now_ms.checked_sub(at)?);
            (age < self.full_verify).then_some((at, age))
        });
        let cached = base.filter(|base| {
            recently_verified.is_some()
                && base.manifest == previous
                && base.verified_at.elapsed() < self.full_verify
        });
        let unchanged = match disk {
            Disk::File(file) => self.same_content(may_go_on, file, request, &previous, cached)?,
            Disk::Copied(chunks) => previous.chunks == *chunks,
        };
        if !unchanged {
            return Ok(None);
        }
        let (verified_at, verified_at_ms) = if let Some((at, age)) = recently_verified {
            let instant = cached
                .map_or_else(
                    || Instant::now().checked_sub(age),
                    |base| Some(base.verified_at),
                )
                .ok_or(BackupError::Unavailable)?;
            (instant, at)
        } else {
            let store = self.store()?;
            let verified = Handle::current().block_on(async {
                let transfer = self
                    .register_upload(store, placement.map(|p| p.host_id.as_str()))
                    .await?;
                let result = async {
                    let current = store
                        .manifest_for_generation(previous.id, source, generation)
                        .await;
                    match current {
                        Ok((current, _))
                            if current == previous && !transfer.may_lose_blocks(&previous) =>
                        {
                            transfer.verify_manifest_chunks(&previous).await
                        }
                        Ok(_) | Err(BackupError::Missing) => Ok(false),
                        Err(error) => Err(error),
                    }
                }
                .await;
                let released = transfer.release().await;
                result.and_then(|exists| released.map(|()| exists))
            })?;
            if !verified {
                return Ok(None);
            }
            (
                Instant::now(),
                pp_vmm::unix_millis().map_err(|_| BackupError::Unavailable)?,
            )
        };
        Ok(Some((previous, verified_at, verified_at_ms)))
    }

    /// Whether the disk still has exactly the content of an earlier backup.
    fn same_content(
        &self,
        may_go_on: &dyn Fn() -> Result<(), BackupError>,
        file: &mut File,
        request: &Manifest,
        previous: &Manifest,
        cached: Option<&Base>,
    ) -> Result<bool, BackupError> {
        let changes =
            cached.and_then(|base| extents::changed_chunks(&base.file, file, request.disk.bytes));
        let _priority = DiskPriority::idle();
        let check = CreateCheck::new(
            &self.stopping,
            pp_vmm::create_clock_us() + MAX_TRANSFER.as_micros() as u64,
        );
        let mut io = Pacer::new(self.rate, check);
        let mut chunks = previous.chunks.iter().peekable();
        let mut next_data_offset = 0;
        for index in 0..request.disk.bytes.div_ceil(CHUNK) {
            io.check()?;
            may_go_on()?;
            let old = chunks.next_if(|chunk| chunk.index == index);
            if changes
                .as_ref()
                .is_some_and(|changed| !changed[index as usize])
            {
                continue;
            }
            let offset = index * CHUNK;
            let len = (request.disk.bytes - offset).min(CHUNK) as usize;
            #[cfg(test)]
            self.unchanged_disk_reads.fetch_add(1, Ordering::Relaxed);
            let data = read_backup_chunk(file, &mut io, &mut next_data_offset, offset, len)?;
            match (old, data) {
                (None, None) => {}
                (None, Some(data)) if data.iter().all(|&byte| byte == 0) => {}
                (Some(old), Some(data)) if checksum(&data) == old.sha256 => {}
                _ => return Ok(false),
            }
        }
        Ok(true)
    }

    fn lookup(&self, id: Uuid, source: Option<Uuid>) -> Result<StateSnapshot, BackupError> {
        let local = self
            .jobs
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .find(|job| job.id == id && source.is_none_or(|source| job.source.id == source))
            .cloned();
        if let Some(local) = local {
            return Ok(local);
        }
        let _permit = self.reads.try_acquire().map_err(|_| BackupError::Busy)?;
        // Only automatic checks can converge on an existing snapshot. A local
        // alias lets the release worker finish its pending check after a restart.
        let checked = source.and_then(|source| self.checked(source));
        let id_to_fetch = checked
            .as_ref()
            .filter(|check| check.attempt == id)
            .map_or(id, |check| check.snapshot);
        let result = Handle::current()
            .block_on(self.store()?.manifest_and_generation(id_to_fetch, source))
            .map(|(manifest, generation)| {
                let checked = checked.or_else(|| self.checked(manifest.source.id));
                let mut summary = manifest.summary(generation);
                summary.checked_at_ms = checked
                    .filter(|check| check.snapshot == summary.id)
                    .map(|check| check.at_ms);
                summary
            });
        self.record_read_failure(&result);
        result
    }

    fn list(
        &self,
        cursor: Option<String>,
        source: Option<Uuid>,
    ) -> Result<StateSnapshots, BackupError> {
        let _permit = self.reads.try_acquire().map_err(|_| BackupError::Busy)?;
        let result = Handle::current().block_on(self.store()?.list(cursor, source));
        self.record_read_failure(&result);
        result
    }

    fn record_read_failure<T>(&self, result: &Result<T, BackupError>) {
        if let Err(error @ (BackupError::Unavailable | BackupError::Corrupt)) = result {
            self.record(Err(*error), RecoveryErrorClass::Backup);
        }
    }

    fn upload(
        &self,
        may_go_on: &dyn Fn() -> Result<(), BackupError>,
        mut disk: Disk<'_>,
        manifest: &mut Manifest,
        base: Option<&Base>,
        placement: Option<&CapturePlacement>,
        released: &mut Result<(), BackupError>,
    ) -> Result<Instant, BackupError> {
        let started = Instant::now();
        let handle = Handle::current();
        let store = self.store()?;
        let mut guard =
            handle.block_on(self.register_upload(store, placement.map(|p| p.host_id.as_str())))?;
        let changes = base
            .filter(|base| base.manifest.disk == manifest.disk)
            .and_then(|base| {
                let Disk::File(file) = &disk else { return None };
                extents::changed_chunks(&base.file, file, manifest.disk.bytes)
                    .map(|changed| (base, changed))
            });
        // A retained capture does not pin remote objects. Prove the base
        // manifest still protects them while we hold the GC registration.
        let reuse = changes.as_ref().filter(|(base, _)| {
            base.verified_at.elapsed() < self.full_verify
                && handle
                    .block_on(store.manifest(
                        base.manifest.id,
                        manifest.account_id.as_ref().map(|_| manifest.source.id),
                    ))
                    .is_ok_and(|stored| stored == base.manifest)
        });
        let read = match &mut disk {
            Disk::File(file) => self.upload_chunks(
                &guard,
                file,
                manifest,
                reuse.map(|(base, changed)| (base.manifest.chunks.as_slice(), changed.as_slice())),
                self.rate,
                may_go_on,
            ),
            Disk::Copied(chunks) => self.reuse_chunks(&guard, chunks, manifest),
        };
        let result = read.and_then(|scanned_bytes| {
            if reuse.is_none()
                && let Some((base, changed)) = &changes
            {
                let unchanged = |chunk: &&Chunk| !changed[chunk.index as usize];
                if !manifest.chunks.iter().filter(unchanged)
                    .eq(base.manifest.chunks.iter().filter(unchanged))
                {
                    self.bases().disable();
                    tracing::error!(sandbox = %manifest.source.id, "full backup scan disagreed with extent comparison; disabled reuse until restart");
                }
            }
            let mut publication = match (placement, self.checks_dir.as_deref()) {
                (Some(placement), Some(dir)) => {
                    let sandbox_id = manifest.source.id;
                    let generation = placement.generation;
                    let scope = Placement { sandbox_id, generation };
                    let key = store.publication_key(sandbox_id, generation);
                    let mut last = Publication::load(dir, &key).map_err(|_| BackupError::Capture)?;
                    if let Some(record) = last.as_mut()
                        && record.snapshot.is_some_and(|snapshot| !snapshot.confirmed)
                    {
                        let settled = handle.block_on(self.settle_publication(store, &scope, record))?;
                        if settled == PublicationReceipt::Missing {
                            return Err(BackupError::Busy);
                        }
                        record.save(dir, &key)?;
                    }
                    let seed = if last.is_none() {
                        // Recover the placement's high-water mark before a
                        // node with missing local state can publish again.
                        let check = CreateCheck::new(&self.stopping,
                            pp_vmm::create_clock_us().saturating_add(MAX_TRANSFER.as_micros() as u64));
                        handle.block_on(store.placement_sequence(sandbox_id, generation, check))
                            .map_err(|error| {
                                tracing::warn!(%sandbox_id, %generation, ?error, "could not recover placement publication sequence");
                                BackupError::Unavailable
                            })?
                    } else {
                        None
                    };
                    let record = Publication::reserve(dir, &key, manifest.id, last, seed)?;
                    Some((dir, key, record))
                }
                _ => None,
            };
            let publication_result = handle.block_on(guard.commit_sequenced(
                manifest,
                generation(placement),
                publication.as_ref().map(|(_, _, record)| record.sequence),
            ));
            if let Some((dir, key, record)) = &mut publication {
                if publication_result.is_ok() {
                    if let Some(snapshot) = record.snapshot.as_mut() {
                        snapshot.confirmed = true;
                    }
                    record.previous = None;
                    record.writer = None;
                } else if !guard.has_unconfirmed_write() {
                    // Keep the reserved sequence and recover the prior
                    // receipt when this PUT was definitively refused.
                    record.snapshot = record.previous.take();
                    record.writer = None;
                } else if let Some(writer) = record.writer.as_mut() {
                    writer.closed = true;
                }
                if let Err(error) = record.save(dir, key) {
                    tracing::warn!(snapshot=%manifest.id, ?error, "could not save placement publication");
                }
            }
            publication_result?;
            tracing::info!(
                snapshot = %manifest.id,
                scanned_bytes,
                uploaded_bytes = manifest.uploaded_bytes,
                full_scan = reuse.is_none(),
                elapsed_ms = started.elapsed().as_millis() as u64,
                "state backup export committed"
            );
            Ok(reuse.map_or(started, |(base, _)| base.verified_at))
        });
        *released = handle.block_on(guard.release());
        // The manifest is already discoverable if publication succeeded.
        result
    }

    /// No cleanup can remove a block between this check and the end of the registration.
    fn reuse_chunks(
        &self,
        transfer: &s3::Guard<'_>,
        chunks: &[Chunk],
        manifest: &mut Manifest,
    ) -> Result<u64, BackupError> {
        let chunks = chunks.iter().map(|chunk| Chunk {
            index: chunk.index,
            sha256: chunk.sha256.clone(),
        });
        manifest.chunks.extend(chunks);
        manifest.validate(manifest.id)?;
        if !Handle::current().block_on(transfer.verify_manifest_chunks(manifest))? {
            return Err(BackupError::Missing);
        }
        Ok(0)
    }

    fn upload_chunks(
        &self,
        transfer: &s3::Guard<'_>,
        file: &mut File,
        manifest: &mut Manifest,
        reuse: Option<(&[Chunk], &[bool])>,
        rate: u64,
        before_chunk: &dyn Fn() -> Result<(), BackupError>,
    ) -> Result<u64, BackupError> {
        let _priority = DiskPriority::idle();
        advise_read(file);
        let handle = Handle::current();
        let check = CreateCheck::new(
            &self.stopping,
            pp_vmm::create_clock_us() + MAX_TRANSFER.as_micros() as u64,
        );
        let mut io = Pacer::new(rate, check);
        let mut network = Pacer::new(rate, check);
        let mut previous = reuse.into_iter().flat_map(|(chunks, _)| chunks).peekable();
        let mut scanned_bytes = 0;
        let mut next_data_offset = 0;
        for index in 0..manifest.disk.bytes.div_ceil(CHUNK) {
            io.check()?;
            before_chunk()?;
            let old = previous.next_if(|chunk| chunk.index == index);
            if reuse.is_some_and(|(_, changed)| !changed[index as usize]) {
                if let Some(old) = old {
                    manifest.chunks.push(Chunk {
                        index,
                        sha256: old.sha256.clone(),
                    });
                }
                continue;
            }
            let offset = index * CHUNK;
            let len = (manifest.disk.bytes - offset).min(CHUNK) as usize;
            let Some(chunk) = read_backup_chunk(file, &mut io, &mut next_data_offset, offset, len)?
            else {
                continue;
            };
            scanned_bytes += len as u64;
            if chunk.iter().any(|&byte| byte != 0) {
                let sha256 = checksum(&chunk);
                network.charge(len)?;
                if handle.block_on(transfer.put_chunk(&sha256, chunk))? {
                    manifest.uploaded_bytes += len as u64;
                }
                manifest.chunks.push(Chunk { index, sha256 });
            }
        }
        io.check()?;
        manifest.validate(manifest.id)?;
        Ok(scanned_bytes)
    }

    pub(crate) fn restore(
        &self,
        vmm: &dyn Vmm,
        id: Uuid,
        snapshot: Uuid,
        hosted: Option<&HostedSource>,
        profile: pp_profile::Profile,
        check: CreateCheck<'_>,
    ) -> Result<(), RestoreError> {
        self.restore_with_placement(vmm, id, snapshot, hosted, profile, check, None)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn restore_with_placement(
        &self,
        vmm: &dyn Vmm,
        id: Uuid,
        snapshot: Uuid,
        hosted: Option<&HostedSource>,
        profile: pp_profile::Profile,
        check: CreateCheck<'_>,
        placement: Option<PlacementRestore>,
    ) -> Result<(), RestoreError> {
        self.check_source(hosted)?;
        let _permit = match self.transfer.try_acquire() {
            Ok(permit) => permit,
            Err(_) => placement
                .is_some()
                .then(|| self.wait_for_turn(check))
                .flatten()
                .ok_or(RestoreError::NotStarted(
                    "another backup or restore is running",
                ))?,
        };
        let result = self.restore_inner(vmm, id, snapshot, hosted, profile, check, placement);
        match &result {
            Ok(()) => self.record(Ok(()), RecoveryErrorClass::Backup),
            Err(RestoreError::Backup(
                error @ (BackupError::Unavailable | BackupError::Corrupt | BackupError::Capture),
            )) => {
                self.record(Err(*error), RecoveryErrorClass::Backup);
            }
            Err(RestoreError::TooSlow) => {
                self.record(Err(BackupError::Unavailable), RecoveryErrorClass::Backup);
            }
            _ => {}
        }
        result
    }

    /// It gets the next turn. An ordinary backup does not queue, so it comes after this.
    fn wait_for_turn(&self, check: CreateCheck<'_>) -> Option<SemaphorePermit<'_>> {
        let wait = check.limit(MAX_TURN_WAIT * 4).ok()? / 4;
        let end = Instant::now() + wait;
        Handle::current().block_on(async {
            let turn = self.transfer.acquire();
            tokio::pin!(turn);
            loop {
                let left = end.saturating_duration_since(Instant::now());
                let turn =
                    tokio::time::timeout(left.min(Duration::from_millis(100)), &mut turn).await;
                // A turn that comes too late is given back.
                if Instant::now() >= end
                    || check.check().is_err()
                    || self.stopping.load(Ordering::Acquire)
                {
                    return None;
                }
                if let Ok(permit) = turn {
                    return permit.ok();
                }
            }
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn restore_inner(
        &self,
        vmm: &dyn Vmm,
        id: Uuid,
        snapshot: Uuid,
        hosted: Option<&HostedSource>,
        profile: pp_profile::Profile,
        check: CreateCheck<'_>,
        placement: Option<PlacementRestore>,
    ) -> Result<(), RestoreError> {
        let store = self.store()?;
        let handle = Handle::current();
        let mut guard = handle
            .block_on(store.transfer_as(hosted.and_then(|host| host.host_id.as_deref())))
            .map_err(|error| match error {
                // The store registered nothing, for example during a cleanup.
                BackupError::Busy => {
                    RestoreError::NotStarted("the backup storage is being cleaned up")
                }
                error => error.into(),
            })?;
        let source = hosted.map(|host| host.sandbox_id);
        let staged = (|| -> Result<_, RestoreError> {
            let manifest = match placement {
                Some(order) => {
                    let read = store.placement_manifest(snapshot, source, order.generation);
                    let timeout = check
                        .limit(Duration::from_secs(15))
                        .map_err(|_| BackupError::Unavailable)?;
                    let (manifest, sequence) = handle.block_on(async { tokio::time::timeout(timeout, read).await })
                        .map_err(|_| BackupError::Unavailable)?
                        .map_err(|error| {
                            if error == BackupError::Corrupt {
                                tracing::warn!(%snapshot, ?source, "could not read selected placement manifest");
                                RestoreError::UnreadablePlacementSnapshot(snapshot)
                            } else { error.into() }
                        })?;
                    if let Some(newer) = handle.block_on(guard.newer_placement_snapshot(
                        &manifest,
                        order.generation,
                        sequence,
                        check,
                    ))? {
                        return Err(RestoreError::NewerPlacementSnapshot(newer));
                    }
                    manifest
                }
                None => handle.block_on(store.manifest(snapshot, source))?,
            };
            let compatible_type = match hosted {
                Some(host) if let Some(revision) = &host.revision_switch => {
                    let target_matches = host.sandbox_type.as_ref().map_or_else(
                        || {
                            profile.id == revision.current.id
                                && revision.enrolled_revision.as_ref()
                                    == Some(&revision.current.revision)
                        },
                        |target| target == &revision.current,
                    );
                    target_matches
                        && match &manifest.sandbox_type {
                            Some(saved) => {
                                saved.id == revision.current.id
                                    && saved.revision == revision.saved_revision
                            }
                            None => {
                                manifest.source.profile_id == revision.current.id
                                    && revision.enrolled_revision.as_ref()
                                        == Some(&revision.saved_revision)
                            }
                        }
                }
                host => match (
                    &manifest.sandbox_type,
                    host.and_then(|host| host.sandbox_type.as_ref()),
                ) {
                    (Some(source), Some(target)) => source == target,
                    (None, None) => manifest.source.profile_id == profile.id,
                    _ => false,
                },
            };
            if !compatible_type || manifest.guest != profile.guest {
                return Err(BackupError::Incompatible.into());
            }
            if manifest.disk.bytes != u64::from(profile.resources.disk_mb.get()) * MIB {
                return Err(
                    if hosted.is_some_and(|source| source.revision_switch.is_some()) {
                        RestoreError::DiskSizeMismatch
                    } else {
                        BackupError::Incompatible.into()
                    },
                );
            }
            let config = crate::node::machine_config(vmm, &profile)?;
            check.check().map_err(|_| BackupError::Unavailable)?;
            let mut disk = vmm.stage_backup_disk(manifest.disk.bytes)?;
            let loaded = self.download(&guard, disk.file.as_file_mut(), &manifest, check);
            loaded.map_err(|error| match error {
                DownloadError::TooSlow if placement.is_some() => RestoreError::TooSlow,
                DownloadError::TooSlow => BackupError::Unavailable.into(),
                DownloadError::Backup(error) => error.into(),
            })?;
            // The time was checked just now. An order that ends for good leaves no pin.
            if let Some(source) = source {
                handle.block_on(guard.pin_source(
                    &Placement {
                        sandbox_id: id,
                        generation: placement.map_or(INITIAL_GENERATION, |order| {
                            NonZeroU64::new(order.lease.generation)
                                .expect("validated placement generation")
                        }),
                    },
                    source,
                    snapshot,
                ))?;
            }
            Ok((config, disk, manifest.disk))
        })();
        let release = handle.block_on(guard.release());
        // "For good" also promises that nothing is left in the storage. Otherwise the same
        // order comes again.
        if release.is_err() && matches!(staged, Err(RestoreError::TooSlow)) {
            return Err(BackupError::Unavailable.into());
        }
        let (config, disk, layout) = staged?;
        release?;
        // The data is here. It was the storage that took too long after that.
        check.check().map_err(|_| BackupError::Unavailable)?;
        match placement {
            Some(order) => vmm.boot_placement_disk(id, &config, disk, &layout, order.lease, check),
            None => vmm.create_from_disk(id, &config, disk, &layout, check),
        }
        .map_err(|error| match error {
            VmmError::IncompatibleSnapshot(_) => RestoreError::Backup(BackupError::Incompatible),
            error => RestoreError::Driver(error),
        })
    }

    fn download(
        &self,
        transfer: &s3::Guard<'_>,
        file: &mut File,
        manifest: &Manifest,
        check: CreateCheck<'_>,
    ) -> Result<(), DownloadError> {
        let _priority = DiskPriority::idle();
        let handle = Handle::current();
        let mut io = Pacer::new(self.restore_rate, check);
        let mut network = Pacer::new(self.restore_rate, check);
        file.set_len(manifest.disk.bytes)
            .map_err(|_| BackupError::Capture)?;
        let mut chunks = manifest.chunks.iter();
        let mut downloads = JoinSet::new();
        let started = Instant::now();
        let mut bytes = 0;
        let mut retries = 0_u32;
        let mut failing = HashSet::new();
        let read = |offset: u64, len: usize, digest: String, base_ms: u64, pause: Duration| {
            let download = transfer.download_chunk(digest.clone(), len);
            async move {
                tokio::time::sleep(pause).await;
                (offset, len, digest, base_ms, download.await)
            }
        };
        let timed = |error: BackupError| {
            if check.check().is_err() && !check.is_cancelled() {
                DownloadError::TooSlow
            } else {
                error.into()
            }
        };
        let result = (|| -> Result<(), DownloadError> {
            loop {
                if self.stopping.load(Ordering::Acquire) {
                    return Err(BackupError::Unavailable.into());
                }
                io.check().map_err(timed)?;
                while downloads.len() < RESTORE_DOWNLOADS {
                    let Some(chunk) = chunks.next() else {
                        break;
                    };
                    let offset = chunk.index * CHUNK;
                    let len = (manifest.disk.bytes - offset).min(CHUNK) as usize;
                    network.charge(len).map_err(timed)?;
                    downloads.spawn(read(offset, len, chunk.sha256.clone(), 0, Duration::ZERO));
                }
                if downloads.is_empty() {
                    break;
                }
                let completed = handle.block_on(async {
                    tokio::time::timeout(Duration::from_millis(100), downloads.join_next()).await
                });
                let Ok(Some(completed)) = completed else {
                    continue;
                };
                let (offset, len, digest, base_ms, data) =
                    completed.map_err(|_| BackupError::Unavailable)?;
                let data = match data {
                    Ok(data) => data,
                    Err(s3::ReadFailure::Final(error)) => return Err(error.into()),
                    // The storage was away for a moment. The time of the restore
                    // itself limits how often the same chunk is read again.
                    Err(s3::ReadFailure::Interrupted) => {
                        let (base_ms, pause) =
                            restore_retry(base_ms, Uuid::new_v4().as_u128() as u64);
                        retries += 1;
                        failing.insert(offset);
                        tracing::warn!(
                            snapshot = %manifest.id,
                            offset,
                            pause_ms = pause.as_millis() as u64,
                            "state backup storage did not answer; the restore will read this part again"
                        );
                        network.charge(len).map_err(timed)?;
                        downloads.spawn(read(offset, len, digest, base_ms, pause));
                        continue;
                    }
                };
                verify_chunk(&data, len, &digest)?;
                failing.remove(&offset);
                file.seek(SeekFrom::Start(offset))
                    .map_err(|_| BackupError::Capture)?;
                for block in data.chunks(IO_BLOCK) {
                    io.charge(block.len()).map_err(timed)?;
                    file.write_all(block).map_err(|_| BackupError::Capture)?;
                }
                file.sync_data().map_err(|_| BackupError::Capture)?;
                release_cache(file, offset, len);
                bytes += len;
            }
            file.sync_all().map_err(|_| BackupError::Capture)?;
            io.check().map_err(timed)
        })();
        // A fault that is not over yet can be over when the same order comes again. So the
        // time was not the reason. That also counts for one that came during the last write.
        let fault = match &result {
            Err(DownloadError::TooSlow) if !failing.is_empty() => Some(BackupError::Unavailable),
            Err(DownloadError::TooSlow) => failed_read(&mut downloads),
            _ => None,
        };
        // The coordination registration must outlive every download, including
        // when staging fails or the caller cancels.
        handle.block_on(downloads.shutdown());
        if let Some(fault) = fault {
            return Err(fault.into());
        }
        result?;
        tracing::info!(
            snapshot = %manifest.id,
            bytes,
            chunks = manifest.chunks.len(),
            rate = self.restore_rate,
            retries,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "state backup restore staged"
        );
        Ok(())
    }
}

fn read_backup_chunk(
    file: &mut File,
    io: &mut Pacer<'_>,
    next_data_offset: &mut u64,
    offset: u64,
    len: usize,
) -> Result<Option<Vec<u8>>, BackupError> {
    if offset >= *next_data_offset {
        *next_data_offset = next_data(file, offset)
            .map_err(|_| BackupError::Capture)?
            .unwrap_or(u64::MAX);
    }
    if *next_data_offset >= offset + len as u64 {
        return Ok(None);
    }
    let mut data = vec![0; len];
    file.seek(SeekFrom::Start(offset))
        .map_err(|_| BackupError::Capture)?;
    for block in data.chunks_mut(IO_BLOCK) {
        io.charge(block.len())?;
        file.read_exact(block).map_err(|_| BackupError::Capture)?;
    }
    release_cache(file, offset, len);
    Ok(Some(data))
}

fn verify_chunk(data: &[u8], len: usize, digest: &str) -> Result<(), BackupError> {
    if data.len() != len || checksum(data) != digest {
        return Err(BackupError::Corrupt);
    }
    Ok(())
}

type ChunkRead = (u64, usize, String, u64, Result<Vec<u8>, s3::ReadFailure>);

/// A failure among the reads that have ended but were not looked at yet.
fn failed_read(downloads: &mut JoinSet<ChunkRead>) -> Option<BackupError> {
    while let Some(read) = downloads.try_join_next() {
        match read {
            Ok((.., Ok(_))) => {}
            Ok((.., Err(s3::ReadFailure::Final(error)))) => return Some(error),
            _ => return Some(BackupError::Unavailable),
        }
    }
    None
}

#[derive(Debug, Eq, PartialEq)]
enum DownloadError {
    /// The time was up, and no fault of the storage or the disk was left then. A storage
    /// that gives no answer looks the same as a slow one.
    TooSlow,
    Backup(BackupError),
}

impl From<BackupError> for DownloadError {
    fn from(error: BackupError) -> Self {
        Self::Backup(error)
    }
}

#[derive(Debug)]
pub(crate) enum RestoreError {
    /// Something else has to end first. No download, disk or reservation exists yet.
    NotStarted(&'static str),
    /// The download used up the time of a placement order without any error. The same
    /// order would start it again and run out of time again. The unfinished disk is gone.
    TooSlow,
    DiskSizeMismatch,
    NewerPlacementSnapshot(Uuid),
    UnreadablePlacementSnapshot(Uuid),
    Backup(BackupError),
    Driver(VmmError),
}

impl From<BackupError> for RestoreError {
    fn from(error: BackupError) -> Self {
        Self::Backup(error)
    }
}

impl From<VmmError> for RestoreError {
    fn from(error: VmmError) -> Self {
        Self::Driver(error)
    }
}

struct Pacer<'a> {
    rate: u64,
    next: Instant,
    deadline: Instant,
    check: CreateCheck<'a>,
}

impl<'a> Pacer<'a> {
    fn new(rate: u64, check: CreateCheck<'a>) -> Self {
        let next = Instant::now();
        Self {
            rate,
            next,
            deadline: next + MAX_TRANSFER,
            check,
        }
    }

    fn check(&self) -> Result<(), BackupError> {
        if Instant::now() >= self.deadline || self.check.check().is_err() {
            return Err(BackupError::Unavailable);
        }
        Ok(())
    }

    fn charge(&mut self, bytes: usize) -> Result<(), BackupError> {
        let now = Instant::now();
        // Idle time may cover this transfer but never accumulates burst credit.
        self.next =
            (self.next + Duration::from_secs_f64(bytes as f64 / self.rate.max(1) as f64)).max(now);
        while let Some(wait) = self.next.checked_duration_since(Instant::now()) {
            self.check()?;
            thread::sleep(wait.min(Duration::from_millis(100)));
        }
        self.check()
    }
}

#[cfg(target_os = "linux")]
fn next_data(file: &File, offset: u64) -> io::Result<Option<u64>> {
    use std::os::fd::AsRawFd;
    let next = unsafe { libc::lseek(file.as_raw_fd(), offset as libc::off_t, libc::SEEK_DATA) };
    if next >= 0 {
        return Ok(Some(next as u64));
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ENXIO) => Ok(None),
        Some(libc::EINVAL | libc::EOPNOTSUPP) => Ok(Some(offset)),
        _ => Err(error),
    }
}

#[cfg(not(target_os = "linux"))]
fn next_data(_file: &File, offset: u64) -> io::Result<Option<u64>> {
    Ok(Some(offset))
}

fn advise_read(_file: &File) {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        // Keep kernel read-ahead from extending a paced read.
        unsafe { libc::posix_fadvise(_file.as_raw_fd(), 0, 0, libc::POSIX_FADV_RANDOM) };
    }
}

fn release_cache(_file: &File, _offset: u64, _len: usize) {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        unsafe {
            libc::posix_fadvise(
                _file.as_raw_fd(),
                _offset as libc::off_t,
                _len as libc::off_t,
                libc::POSIX_FADV_DONTNEED,
            )
        };
    }
}

struct DiskPriority {
    #[cfg(target_os = "linux")]
    original: libc::c_long,
}

impl DiskPriority {
    fn idle() -> Self {
        #[cfg(target_os = "linux")]
        unsafe {
            // Linux applies priority to this blocking worker thread only.
            let original = libc::syscall(libc::SYS_ioprio_get, 1, 0);
            if original >= 0 {
                libc::syscall(libc::SYS_ioprio_set, 1, 0, 3 << 13);
            }
            Self { original }
        }
        #[cfg(not(target_os = "linux"))]
        Self {}
    }
}

impl Drop for DiskPriority {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        if self.original >= 0 {
            unsafe { libc::syscall(libc::SYS_ioprio_set, 1, 0, self.original) };
        }
    }
}

pub use s3::gc::{
    CleanupPolicy, CleanupPreview, CleanupResult, CleanupStatus, CleanupStopReason, CleanupTiming,
    SLEEP_STORAGE_VERSION,
};

pub async fn preview_backup_garbage(policy: CleanupPolicy) -> Result<CleanupPreview, BackupError> {
    let config = Config::from_env()?.ok_or(BackupError::Disabled)?;
    let store = S3::new(config).await;
    let now = store.cleanup_now().await?;
    store.preview_gc(now, policy).await
}

pub async fn apply_backup_garbage(
    preview: CleanupPreview,
    host_id: Option<&str>,
    timing: CleanupTiming,
    cancelled: &AtomicBool,
) -> Result<CleanupResult, BackupError> {
    let mut config = Config::from_env()?.ok_or(BackupError::Disabled)?;
    config.host_id = cleanup_host(host_id)?.to_owned();
    let store = S3::new(config).await;
    let now = store.cleanup_now().await?;
    Ok(store.apply_gc_until(now, preview, timing, cancelled).await)
}

/// Record that a standalone sandbox has been deleted in this backup prefix.
pub async fn mark_standalone_backup_deleted(
    sandbox_id: Uuid,
    host_id: &str,
) -> Result<(), BackupError> {
    let mut config = Config::from_env()?.ok_or(BackupError::Disabled)?;
    require_standalone_prefix(&config)?;
    config.host_id = cleanup_host(Some(host_id))?.to_owned();
    S3::new(config)
        .await
        .mark_retired(
            &Placement {
                sandbox_id,
                generation: INITIAL_GENERATION,
            },
            None,
        )
        .await
}

pub async fn unmark_standalone_backup_deleted(
    sandbox_id: Uuid,
    host_id: &str,
) -> Result<(), BackupError> {
    let mut config = Config::from_env()?.ok_or(BackupError::Disabled)?;
    require_standalone_prefix(&config)?;
    config.host_id = cleanup_host(Some(host_id))?.to_owned();
    S3::new(config)
        .await
        .unmark_deleted(&Placement {
            sandbox_id,
            generation: INITIAL_GENERATION,
        })
        .await
}

fn require_standalone_prefix(config: &Config) -> Result<(), BackupError> {
    if config.account.is_some() || config.prefix.split('/').any(|segment| segment == "hosted") {
        return Err(BackupError::Disabled);
    }
    Ok(())
}

fn cleanup_host(host: Option<&str>) -> Result<&str, BackupError> {
    host.filter(|host| crate::runtime::hosted::identifier(host))
        .ok_or(BackupError::Unavailable)
}

#[test]
fn interrupted_restore_waits_longer_with_a_random_spread_and_a_limit() {
    assert_eq!(restore_retry(0, 250), (1_000, Duration::from_millis(1_250)));
    assert_eq!(restore_retry(1_000, 0), (2_000, Duration::from_secs(2)));
    assert_eq!(
        restore_retry(16_000, 0),
        (30_000, Duration::from_millis(22_500))
    );
    assert_eq!(
        restore_retry(30_000, 7_500),
        (30_000, Duration::from_secs(30))
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use pp_api::BackupHealthStatus;

    #[test]
    fn cleanup_apply_requires_an_explicit_valid_host() {
        assert_eq!(cleanup_host(None), Err(BackupError::Unavailable));
        assert_eq!(cleanup_host(Some("host 1")), Err(BackupError::Unavailable));
        assert_eq!(
            cleanup_host(Some("maintenance.example")),
            Ok("maintenance.example")
        );
    }

    #[test]
    fn standalone_deletion_markers_refuse_hosted_accounts_and_prefixes() {
        let mut config = Config {
            bucket: "test-backup".into(),
            account: None,
            host_id: "maintenance".into(),
            prefix: "paperplanes".into(),
            region: "us-east-1".into(),
            endpoint: None,
            encryption: Encryption::Bucket,
            policy: Policy::default(),
            rate: NonZeroU32::MIN,
            restore_rate: NonZeroU32::MIN,
            full_verify: DEFAULT_FULL_VERIFY,
            coordination_stale_seconds: DEFAULT_COORDINATION_STALE_SECONDS,
        };
        assert_eq!(require_standalone_prefix(&config), Ok(()));
        config.account = Some("known-account".into());
        assert_eq!(
            require_standalone_prefix(&config),
            Err(BackupError::Disabled)
        );
        config.account = None;
        config.prefix = "paperplanes/hosted/known-account".into();
        assert_eq!(
            require_standalone_prefix(&config),
            Err(BackupError::Disabled)
        );
    }

    #[test]
    fn a_busy_backup_does_not_change_operation_health() {
        let service = BackupService::new(
            None,
            with_backups(),
            MIB,
            MIB,
            DEFAULT_FULL_VERIFY,
            DEFAULT_COORDINATION_STALE_SECONDS,
        );
        service.record(Ok(()), RecoveryErrorClass::Backup);
        service.record(Err(BackupError::Busy), RecoveryErrorClass::Capacity);
        let (_, health) = service.status(false);
        assert_eq!(health.check.status, BackupHealthStatus::Complete);
        assert!(!health.check.degraded);
        assert_eq!(health.check.consecutive_failures, 0);
    }

    #[test]
    fn continued_storage_contention_degrades_backup_health_until_recovery() {
        let service = BackupService::new(
            None,
            with_backups(),
            MIB,
            MIB,
            DEFAULT_FULL_VERIFY,
            DEFAULT_COORDINATION_STALE_SECONDS,
        );
        service.record(Ok(()), RecoveryErrorClass::Backup);
        service.record(Err(BackupError::Busy), RecoveryErrorClass::Capacity);
        let now = Instant::now();
        // Two remote contention reports six seconds apart are one streak.
        service.recovery.lock().unwrap().busy =
            Some((now - Duration::from_secs(7), now - Duration::from_secs(6)));
        service.record(Err(BackupError::Busy), RecoveryErrorClass::Capacity);
        let (_, health) = service.status(false);
        assert_eq!(health.check.status, BackupHealthStatus::Failed);
        assert!(health.check.degraded);
        service.record(Ok(()), RecoveryErrorClass::Backup);
        let (_, health) = service.status(false);
        assert!(!health.check.degraded);
    }

    #[test]
    fn failed_resume_keeps_recovery_degraded_after_other_backups_succeed() {
        let service = BackupService::new(
            None,
            with_backups(),
            MIB,
            MIB,
            DEFAULT_FULL_VERIFY,
            DEFAULT_COORDINATION_STALE_SECONDS,
        );
        service.record(Ok(()), RecoveryErrorClass::Backup);
        let (_, health) = service.status(true);
        assert_eq!(health.check.status, BackupHealthStatus::Failed);
        assert!(health.check.degraded);
        assert_eq!(
            health.check.last_error_class,
            Some(RecoveryErrorClass::Node)
        );
        let (_, recovered) = service.status(false);
        assert_eq!(recovered.check.status, BackupHealthStatus::Complete);
        assert!(!recovered.check.degraded);
    }

    /// A server that makes a backup of every sandbox that stops.
    pub(super) fn with_backups() -> Policy {
        Policy {
            on_stop: true,
            ..Policy::default()
        }
    }

    #[test]
    fn without_automatic_backups_the_health_is_off_until_something_fails() {
        for policy in [Policy::default(), with_backups()] {
            let off = !policy.captures_enabled();
            let service = BackupService::new(
                None,
                policy,
                MIB,
                MIB,
                DEFAULT_FULL_VERIFY,
                DEFAULT_COORDINATION_STALE_SECONDS,
            );
            let check = || {
                let check = service.status(false).1.check;
                assert_eq!(check.degraded, check.status == BackupHealthStatus::Failed);
                check
            };
            let healthy = |status| if off { BackupHealthStatus::Off } else { status };
            assert_eq!(check().status, healthy(BackupHealthStatus::Pending));

            // A backup or restore that somebody asked for.
            service.record(Ok(()), RecoveryErrorClass::Backup);
            assert_eq!(check().status, healthy(BackupHealthStatus::Complete));
            assert!(check().last_success_at_ms.is_some());
            service.record(Err(BackupError::Corrupt), RecoveryErrorClass::Backup);
            assert_eq!(check().status, BackupHealthStatus::Failed);
            assert_eq!(check().last_error_class, Some(RecoveryErrorClass::Backup));
            service.record(Ok(()), RecoveryErrorClass::Backup);
            assert_eq!(check().status, healthy(BackupHealthStatus::Complete));

            // A copy of a sleeping sandbox.
            let [one, other] = [Uuid::new_v4(), Uuid::new_v4()];
            service.record_sleep_storage(one, Err(BackupError::Unavailable));
            service.record(Ok(()), RecoveryErrorClass::Backup);
            service.record_sleep_storage(other, Ok(()));
            assert_eq!(check().status, BackupHealthStatus::Failed);
            service.record_sleep_storage(one, Ok(()));
            assert_eq!(check().status, healthy(BackupHealthStatus::Complete));
            // It woke, or its own files are damaged. The storage is fine.
            service.record_sleep_storage(one, Err(BackupError::Busy));
            service.record_sleep_storage(one, Err(BackupError::Capture));
            assert_eq!(check().status, healthy(BackupHealthStatus::Complete));
        }
        let wire = serde_json::to_value(BackupHealthStatus::Off).unwrap();
        assert_eq!(wire, "off");
    }

    pub(super) fn manifest() -> Manifest {
        let profile = pp_profile::built_in_profiles().unwrap().remove(0);
        Manifest {
            version: 1,
            account_id: None,
            sandbox_type: None,
            id: Uuid::new_v4(),
            source: Sandbox {
                id: Uuid::new_v4(),
                profile_id: profile.id.clone(),
                template_id: profile.id,
                node_id: "test-source".into(),
                state: pp_api::SandboxState::Running,
                labels: [("project".into(), "build-cache".into())].into(),
                created_at_ms: 1,
            },
            guest: profile.guest,
            captured_at_ms: 2,
            disk: DiskLayout {
                bytes: 3 * CHUNK + MIB,
                base_sha256: None,
            },
            chunks: Vec::new(),
            uploaded_bytes: 0,
        }
    }

    #[test]
    fn a_failed_backup_keeps_a_disk_only_if_it_will_be_repeated() {
        use pp_api::SandboxState;
        let on = Policy {
            on_pause: true,
            ..Policy::default()
        };
        for (policy, state, status, kept) in [
            (
                Policy::default(),
                SandboxState::Running,
                BackupStatus::Failed,
                false,
            ),
            (
                Policy::default(),
                SandboxState::Running,
                BackupStatus::Pending,
                true,
            ),
            (
                Policy::default(),
                SandboxState::Dead,
                BackupStatus::Failed,
                true,
            ),
            (on, SandboxState::Running, BackupStatus::Failed, true),
            (on, SandboxState::Running, BackupStatus::Complete, false),
        ] {
            let service = BackupService::new(
                None,
                policy,
                MIB,
                MIB,
                DEFAULT_FULL_VERIFY,
                DEFAULT_COORDINATION_STALE_SECONDS,
            );
            let mut backup = manifest();
            backup.source.state = state;
            let id = backup.source.id;
            let job = StateSnapshot {
                status,
                ..backup.summary(INITIAL_GENERATION)
            };
            service.jobs().push_back(job);
            assert_eq!(
                service.disk_capture_for_release(id, false).is_some(),
                kept,
                "{state:?} {status:?}"
            );
        }
    }

    #[test]
    fn release_probe_can_find_a_stopped_upload_after_its_acknowledgement_is_lost() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = BackupService::new(
            None,
            Policy::default(),
            MIB,
            MIB,
            DEFAULT_FULL_VERIFY,
            DEFAULT_COORDINATION_STALE_SECONDS,
        );
        service.checks_dir = Some(dir.path().to_owned());
        let mut backup = manifest();
        backup.account_id = Some("test-account".into());
        backup.sandbox_type = Some(SnapshotType {
            id: "backup-alias".into(),
            revision: format!("sha256:{}", "a".repeat(64)),
        });
        let id = backup.source.id;
        let generation = NonZeroU64::new(3).unwrap();
        Checked::save(dir.path(), Uuid::new_v4(), &backup, generation, 3, 2).unwrap();
        assert!(service.disk_capture_for_release(id, true).is_none());

        backup.source.state = pp_api::SandboxState::Dead;
        Checked::save(dir.path(), Uuid::new_v4(), &backup, generation, 4, 3).unwrap();
        assert!(service.disk_capture_for_release(id, false).is_none());
        let completed = service.disk_capture_for_release(id, true).unwrap();
        assert_eq!(completed.id, backup.id);
        assert_eq!(completed.status, BackupStatus::Complete);
        assert_eq!(completed.generation, Some(3));
        assert_eq!(completed.source.profile_id, "backup-alias");
        assert_eq!(completed.source.template_id, "backup-alias");
    }

    #[test]
    fn manifest_rejects_keys_and_offsets_outside_the_disk_format() {
        let mut manifest = manifest();
        assert_eq!(manifest.validate(manifest.id), Ok(()));
        assert_eq!(manifest.validate(Uuid::nil()), Err(BackupError::Corrupt));
        manifest.chunks.push(Chunk {
            index: 3,
            sha256: "../escape".into(),
        });
        assert_eq!(manifest.validate(manifest.id), Err(BackupError::Corrupt));
        manifest.chunks[0].sha256 = checksum(b"test");
        assert_eq!(manifest.validate(manifest.id), Ok(()));
        manifest.chunks[0].index = 4;
        assert_eq!(manifest.validate(manifest.id), Err(BackupError::Corrupt));
        manifest.chunks[0].index = 0;
        manifest.chunks.push(Chunk {
            index: 0,
            sha256: checksum(b"test"),
        });
        assert_eq!(manifest.validate(manifest.id), Err(BackupError::Corrupt));
    }

    #[test]
    fn transfer_pacer_honors_create_cancellation_before_io() {
        let cancelled = AtomicBool::new(true);
        let mut pacer = Pacer::new(1, CreateCheck::new(&cancelled, u64::MAX));
        assert_eq!(pacer.charge(CHUNK as usize), Err(BackupError::Unavailable));
    }
}
