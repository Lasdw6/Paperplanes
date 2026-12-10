//! Cross-node recovery of sandbox disks and catalog metadata.

mod s3;

use pp_api::{
    BackupCoordination, BackupError, BackupHealth, BackupSettings, BackupStatus, RecoveryCheck,
    RecoveryErrorClass, Sandbox, StateSnapshot, StateSnapshots,
};
use pp_profile::Guest;
use pp_vmm::{CreateCheck, DiskLayout, Vmm, VmmError};
use s3::{Encryption, S3};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::VecDeque,
    env,
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    num::{NonZeroU16, NonZeroU32},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use tokio::{runtime::Handle, sync::Semaphore};
use uuid::Uuid;

const MIB: u64 = 1024 * 1024;
const CHUNK: u64 = 4 * MIB;
const IO_BLOCK: usize = 256 * 1024;
const MAX_DISK_BYTES: u64 = 64 * 1024 * MIB;
const MANIFEST_LIMIT: usize = 4 * MIB as usize;
const MAX_TRANSFER: Duration = Duration::from_secs(7200);
const COORDINATION_POLL_INTERVAL: Duration = Duration::from_secs(60);
const DEFAULT_COORDINATION_STALE_SECONDS: NonZeroU32 = NonZeroU32::new(6 * 60 * 60).unwrap();
pub(crate) const RESTORE_WINDOW: Duration = Duration::from_secs(1800);

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
pub(crate) struct Policy {
    pub schedule_seconds: Option<NonZeroU32>,
    pub on_pause: bool,
    pub on_stop: bool,
    #[serde(default)]
    pub hosted: bool,
    #[serde(default)]
    pub retention_days: Option<NonZeroU16>,
}

struct Config {
    bucket: String,
    account: Option<String>,
    prefix: String,
    region: String,
    endpoint: Option<String>,
    encryption: Encryption,
    policy: Policy,
    rate: NonZeroU32,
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
            prefix: prefix.into(),
            region,
            endpoint,
            encryption,
            policy: Policy {
                schedule_seconds: NonZeroU32::new(number("PP_BACKUP_INTERVAL_SECONDS", 300)?),
                on_pause: boolean("PP_BACKUP_ON_PAUSE", true)?,
                on_stop: boolean("PP_BACKUP_ON_STOP", true)?,
                hosted: account.is_some(),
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
            coordination_stale_seconds: NonZeroU32::new(number(
                "PP_BACKUP_COORDINATION_STALE_SECONDS",
                DEFAULT_COORDINATION_STALE_SECONDS.get(),
            )?)
            .ok_or(invalid)?,
        }))
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub(crate) enum Request {
    Capture {
        sandbox: Sandbox,
        guest: Guest,
        report_busy: bool,
        #[serde(default)]
        account: Option<String>,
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

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct HostedSource {
    pub account_id: String,
    pub sandbox_id: Uuid,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub(crate) enum Reply {
    Snapshot(StateSnapshot),
    List(StateSnapshots),
    Error(BackupError),
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u32,
    id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    account_id: Option<String>,
    source: Sandbox,
    guest: Guest,
    captured_at_ms: u64,
    disk: DiskLayout,
    chunks: Vec<Chunk>,
    uploaded_bytes: u64,
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Chunk {
    index: u64,
    sha256: String,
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

    fn summary(self) -> StateSnapshot {
        StateSnapshot {
            id: self.id,
            status: BackupStatus::Complete,
            source: self.source,
            captured_at_ms: self.captured_at_ms,
            uploaded_bytes: Some(self.uploaded_bytes),
            error: None,
        }
    }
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
    operations: RecoveryCheck<BackupStatus>,
    coordination: Option<Result<BackupCoordination, BackupError>>,
    coordination_failures: u32,
}

pub struct BackupService {
    store: Option<S3>,
    policy: Policy,
    rate: u64,
    transfer: Arc<Semaphore>,
    reads: Semaphore,
    jobs: Mutex<VecDeque<StateSnapshot>>,
    recovery: Mutex<Recovery>,
    coordination_stale_seconds: NonZeroU32,
    stopping: AtomicBool,
}

impl BackupService {
    pub async fn load(host_rate: u64) -> Option<Arc<Self>> {
        let (store, policy, rate, stale_seconds) = match Config::from_env() {
            Ok(None) => return None,
            Err(_) => {
                tracing::warn!("invalid state backup configuration");
                (
                    None,
                    Policy::default(),
                    0,
                    DEFAULT_COORDINATION_STALE_SECONDS,
                )
            }
            Ok(Some(config)) => {
                let rate = (u64::from(config.rate.get()) * MIB).min(host_rate);
                let policy = config.policy;
                let stale_seconds = config.coordination_stale_seconds;
                (Some(S3::new(config).await), policy, rate, stale_seconds)
            }
        };
        let service = Arc::new(Self::new(store, policy, rate, stale_seconds));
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
                    service.poll_coordination().await;
                }
            });
        }
        Some(service)
    }

    fn new(
        store: Option<S3>,
        policy: Policy,
        rate: u64,
        coordination_stale_seconds: NonZeroU32,
    ) -> Self {
        Self {
            store,
            policy,
            rate,
            transfer: Arc::new(Semaphore::new(1)),
            reads: Semaphore::new(4),
            jobs: Mutex::new(VecDeque::new()),
            recovery: Mutex::new(Recovery::default()),
            coordination_stale_seconds,
            stopping: AtomicBool::new(false),
        }
    }

    pub fn stop(&self) {
        self.stopping.store(true, Ordering::Release);
    }

    async fn poll_coordination(&self) {
        let result = async {
            let registrations = self.store()?.registrations().await?;
            Ok(BackupCoordination {
                gc_blocks_transfers: registrations.gc.is_some(),
                oldest_registration: registrations
                    .gc
                    .or_else(|| registrations.transfers.into_iter().next()),
            })
        }
        .await;
        let failed = match &result {
            Ok(coordination) => coordination
                .oldest_registration
                .as_ref()
                .is_some_and(|entry| {
                    entry
                        .age_seconds
                        .is_none_or(|age| age >= u64::from(self.coordination_stale_seconds.get()))
                }),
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
        let recovery = self
            .recovery
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut check = recovery.operations.clone();
        if resume_failed || recovery.coordination_failures > 0 {
            check.status = BackupStatus::Failed;
            check.degraded = true;
            check.consecutive_failures = check
                .consecutive_failures
                .max(recovery.coordination_failures)
                .max(1);
            check.last_error_class = Some(if resume_failed {
                RecoveryErrorClass::Node
            } else {
                RecoveryErrorClass::Backup
            });
        }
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
            },
        )
    }

    fn record(&self, result: Result<(), BackupError>, class: RecoveryErrorClass) {
        let mut recovery = self
            .recovery
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let health = &mut recovery.operations;
        match result {
            Ok(()) => health.record_success(BackupStatus::Complete, pp_vmm::unix_millis().ok()),
            Err(error) => {
                health.record_failure(BackupStatus::Failed, class, NonZeroU32::MIN);
                tracing::warn!(?error, "state backup operation failed");
            }
        }
    }

    fn store(&self) -> Result<&S3, BackupError> {
        self.store.as_ref().ok_or(BackupError::Unavailable)
    }

    pub(crate) fn call(self: &Arc<Self>, vmm: &dyn Vmm, request: Request) -> Reply {
        let result = match request {
            Request::Capture {
                sandbox,
                guest,
                report_busy,
                account,
            } => {
                let result = self.check_account(account.as_deref()).and_then(|()| {
                    self.capture(vmm, sandbox, guest, account)
                        .map(Reply::Snapshot)
                });
                if report_busy && matches!(result, Err(BackupError::Busy)) {
                    self.record(Err(BackupError::Busy), RecoveryErrorClass::Capacity);
                }
                result
            }
            Request::Get { id, hosted } => self
                .check_source(hosted.as_ref())
                .and_then(|source| self.lookup(id, source).map(Reply::Snapshot)),
            Request::List { cursor, hosted } => self
                .check_source(hosted.as_ref())
                .and_then(|source| self.list(cursor, source).map(Reply::List)),
        };
        result.unwrap_or_else(Reply::Error)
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
    ) -> Result<StateSnapshot, BackupError> {
        self.store()?;
        let permit = Arc::clone(&self.transfer)
            .try_acquire_owned()
            .map_err(|_| BackupError::Busy)?;
        let (mut disk, layout, captured_at_ms) = vmm.capture_disk(source.id).map_err(|error| {
            tracing::warn!(sandbox = %source.id, %error, "could not capture sandbox disk");
            self.record(Err(BackupError::Capture), RecoveryErrorClass::Node);
            BackupError::Capture
        })?;
        if layout.bytes > MAX_DISK_BYTES {
            self.record(Err(BackupError::Limit), RecoveryErrorClass::Capacity);
            return Err(BackupError::Limit);
        }
        let id = Uuid::new_v4();
        let summary = StateSnapshot {
            id,
            status: BackupStatus::Pending,
            source,
            captured_at_ms,
            uploaded_bytes: None,
            error: None,
        };
        self.jobs
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push_front(summary.clone());
        let service = Arc::clone(self);
        let mut manifest = Manifest {
            version: 1,
            id,
            account_id: account,
            source: summary.source.clone(),
            guest,
            captured_at_ms,
            disk: layout,
            chunks: Vec::new(),
            uploaded_bytes: 0,
        };
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let result = service.upload(disk.file.as_file_mut(), &mut manifest);
            drop(disk);
            let mut jobs = service
                .jobs
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if let Err(error) = result {
                if let Some(job) = jobs.iter_mut().find(|job| job.id == id) {
                    job.status = BackupStatus::Failed;
                    job.error = Some(error);
                }
                jobs.truncate(128);
            } else {
                jobs.retain(|job| job.id != id);
            }
        });
        Ok(summary)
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
        let result = Handle::current()
            .block_on(self.store()?.manifest(id, source))
            .map(Manifest::summary);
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

    fn upload(&self, file: &mut File, manifest: &mut Manifest) -> Result<(), BackupError> {
        let handle = Handle::current();
        let mut guard = match handle.block_on(self.store()?.transfer()) {
            Ok(guard) => guard,
            Err(BackupError::Busy) => return Err(BackupError::Busy),
            Err(error) => {
                self.record(Err(error), RecoveryErrorClass::Backup);
                return Err(error);
            }
        };
        let result = self
            .upload_chunks(&guard, file, manifest)
            .and_then(|()| handle.block_on(guard.commit(manifest)));
        let release = handle.block_on(guard.release());
        self.record(result.and(release), RecoveryErrorClass::Backup);
        // The manifest is already discoverable if publication succeeded.
        result
    }

    fn upload_chunks(
        &self,
        transfer: &s3::Guard<'_>,
        file: &mut File,
        manifest: &mut Manifest,
    ) -> Result<(), BackupError> {
        let _priority = DiskPriority::idle();
        advise_read(file);
        let handle = Handle::current();
        let check = CreateCheck::new(
            &self.stopping,
            pp_vmm::create_clock_us() + MAX_TRANSFER.as_micros() as u64,
        );
        let mut io = Pacer::new(self.rate, check);
        let mut network = Pacer::new(self.rate, check);
        let mut offset = 0;
        while offset < manifest.disk.bytes {
            io.check()?;
            let Some(data) = next_data(file, offset).map_err(|_| BackupError::Capture)? else {
                break;
            };
            offset = data / CHUNK * CHUNK;
            if offset >= manifest.disk.bytes {
                break;
            }
            let len = (manifest.disk.bytes - offset).min(CHUNK) as usize;
            let mut chunk = vec![0; len];
            file.seek(SeekFrom::Start(offset))
                .map_err(|_| BackupError::Capture)?;
            for block in chunk.chunks_mut(IO_BLOCK) {
                io.charge(block.len())?;
                file.read_exact(block).map_err(|_| BackupError::Capture)?;
            }
            release_cache(file, offset, len);
            if chunk.iter().any(|&byte| byte != 0) {
                let sha256 = checksum(&chunk);
                network.charge(len)?;
                if handle.block_on(transfer.put_chunk(&sha256, chunk))? {
                    manifest.uploaded_bytes += len as u64;
                }
                manifest.chunks.push(Chunk {
                    index: offset / CHUNK,
                    sha256,
                });
            }
            offset += len as u64;
        }
        io.check()?;
        manifest.validate(manifest.id)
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
        let source = self.check_source(hosted)?;
        let _permit = self.transfer.try_acquire().map_err(|_| BackupError::Busy)?;
        let result = self.restore_inner(vmm, id, snapshot, source, profile, check);
        match &result {
            Ok(()) => self.record(Ok(()), RecoveryErrorClass::Backup),
            Err(RestoreError::Backup(
                error @ (BackupError::Unavailable | BackupError::Corrupt | BackupError::Capture),
            )) => {
                self.record(Err(*error), RecoveryErrorClass::Backup);
            }
            _ => {}
        }
        result
    }

    fn restore_inner(
        &self,
        vmm: &dyn Vmm,
        id: Uuid,
        snapshot: Uuid,
        source: Option<Uuid>,
        profile: pp_profile::Profile,
        check: CreateCheck<'_>,
    ) -> Result<(), RestoreError> {
        let store = self.store()?;
        let handle = Handle::current();
        let guard = handle.block_on(store.transfer())?;
        let staged = (|| -> Result<_, RestoreError> {
            let manifest = handle.block_on(store.manifest(snapshot, source))?;
            if manifest.source.profile_id != profile.id
                || manifest.guest != profile.guest
                || manifest.disk.bytes != u64::from(profile.resources.disk_mb.get()) * MIB
            {
                return Err(BackupError::Incompatible.into());
            }
            let config = crate::node::machine_config(vmm, &profile)?;
            check.check()?;
            let mut disk = vmm.stage_backup_disk(manifest.disk.bytes)?;
            self.download(&guard, disk.file.as_file_mut(), &manifest, check)?;
            Ok((config, disk, manifest.disk))
        })();
        let release = handle.block_on(guard.release());
        let (config, disk, layout) = staged?;
        release?;
        check.check()?;
        vmm.create_from_disk(id, &config, disk, &layout, check)
            .map_err(|error| match error {
                VmmError::IncompatibleSnapshot(_) => {
                    RestoreError::Backup(BackupError::Incompatible)
                }
                error => RestoreError::Driver(error),
            })
    }

    fn download(
        &self,
        transfer: &s3::Guard<'_>,
        file: &mut File,
        manifest: &Manifest,
        check: CreateCheck<'_>,
    ) -> Result<(), BackupError> {
        let _priority = DiskPriority::idle();
        let handle = Handle::current();
        let mut io = Pacer::new(self.rate, check);
        let mut network = Pacer::new(self.rate, check);
        file.set_len(manifest.disk.bytes)
            .map_err(|_| BackupError::Capture)?;
        for chunk in &manifest.chunks {
            if self.stopping.load(Ordering::Acquire) {
                return Err(BackupError::Unavailable);
            }
            let offset = chunk.index * CHUNK;
            let len = (manifest.disk.bytes - offset).min(CHUNK) as usize;
            network.charge(len)?;
            let data = handle.block_on(transfer.get_chunk(&chunk.sha256, len))?;
            if data.len() != len || checksum(&data) != chunk.sha256 {
                return Err(BackupError::Corrupt);
            }
            file.seek(SeekFrom::Start(offset))
                .map_err(|_| BackupError::Capture)?;
            for block in data.chunks(IO_BLOCK) {
                io.charge(block.len())?;
                file.write_all(block).map_err(|_| BackupError::Capture)?;
            }
            file.sync_data().map_err(|_| BackupError::Capture)?;
            release_cache(file, offset, len);
        }
        io.check()?;
        file.sync_all().map_err(|_| BackupError::Capture)
    }
}

pub(crate) enum RestoreError {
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

#[derive(Debug, Serialize)]
pub struct GarbageCollection {
    expired_manifests: usize,
    unreferenced_chunks: usize,
    applied: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    registrations: Option<s3::Registrations>,
}

pub async fn collect_backup_garbage(
    retention_days: NonZeroU16,
    apply: bool,
) -> Result<GarbageCollection, BackupError> {
    let config = Config::from_env()?.ok_or(BackupError::Disabled)?;
    let now = pp_vmm::unix_millis().map_err(|_| BackupError::Unavailable)?;
    S3::new(config)
        .await
        .gc(now as i64, retention_days.get(), apply)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_resume_keeps_recovery_degraded_after_other_backups_succeed() {
        let service = BackupService::new(
            None,
            Policy::default(),
            MIB,
            DEFAULT_COORDINATION_STALE_SECONDS,
        );
        service.record(Ok(()), RecoveryErrorClass::Backup);
        let (_, health) = service.status(true);
        assert_eq!(health.check.status, BackupStatus::Failed);
        assert!(health.check.degraded);
        assert_eq!(
            health.check.last_error_class,
            Some(RecoveryErrorClass::Node)
        );
        let (_, recovered) = service.status(false);
        assert_eq!(recovered.check.status, BackupStatus::Complete);
        assert!(!recovered.check.degraded);
    }

    pub(super) fn manifest() -> Manifest {
        let profile = pp_profile::built_in_profiles().unwrap().remove(0);
        Manifest {
            version: 1,
            account_id: None,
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
