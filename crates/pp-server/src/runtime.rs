pub(crate) mod backup;
pub(crate) mod elastic;
pub(crate) mod hosted;
mod idle_sleep;
pub(crate) mod placement;
mod release;
pub(crate) use release::Released;
#[cfg(test)]
pub(crate) use release::disk_state;
pub(crate) mod sandbox_types;
mod sleep_copies;

use crate::node::{NodeClient, NodeReply, NodeRequest, REMOTE_NODE, apply};
use crate::reservation_writer::{ReservationWriter, Write};
use pp_api::{
    CapacityDetails, CapacityScope, CreateSandbox, List, NODE_PROTOCOL_VERSION, Node, NodeState,
    ReconciliationStatus, RecoveryErrorClass, RecoveryHealth, Sandbox, SandboxState,
    TeardownFenceAcquire, TeardownFenceToken, TeardownFenceView,
};
use pp_guest::{Reply, Request};
use pp_profile::{Profile, ValidationError};
use pp_store::{
    ExistingReservation, PreparedReservation, Reservation, ReservationWriteResult, Store,
    StoreError,
};
use pp_vmm::{CreateCheck, CreatePhase, ExecPhase, FakeVmm, Vmm, VmmError, record_exec_phase};
use std::{
    collections::{HashMap, HashSet},
    num::{NonZeroU32, NonZeroUsize},
    sync::{
        Arc, Mutex, MutexGuard, RwLock, Weak,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use thiserror::Error;
use tokio::sync::watch;
use uuid::Uuid;

const FAKE_NODE: &str = "local-fake";
const PROTECTED_LABEL: &str = "ppr.ignore";
const KEYED_CREATE_GRACE_MS: u64 = 60_000;
const RECONCILE_LOG_INTERVAL: Duration = Duration::from_secs(60);
const RECONCILE_WORKERS: usize = 8;

#[derive(Debug, Error)]
pub enum RuntimeError {
    #[error("{0}")]
    NotFound(&'static str),
    #[error("sandbox VM exited")]
    SandboxDead,
    #[error("runtime state storage is unavailable")]
    StorageUnavailable,
    #[error("{0}")]
    BadRequest(&'static str),
    #[error("{0}")]
    Forbidden(&'static str),
    #[error("{0}")]
    Conflict(&'static str),
    #[error("sandbox wake capacity exhausted")]
    WakeCapacity,
    #[error("the sandbox is busy with a backup or a sleep")]
    HostedBusy,
    #[error("the sandbox node runs an older release")]
    NodeOutdated,
    #[error("the server is still checking its sandbox image after a start")]
    ImageUnchecked,
    #[error("the sandbox image on this server is missing or damaged")]
    ImageUnusable,
    #[error("the server is busy with a backup")]
    RestoreNotStarted,
    #[error("the sandbox is falling asleep, waking up or being backed up")]
    DeleteBusy,
    #[error("sandbox capacity reached")]
    Capacity(CapacityDetails),
    #[error("profile '{profile}' requires image '{image}', which is not installed on this server")]
    ImageNotInstalled { profile: String, image: String },
    #[error("invalid profile {id}: {source}")]
    InvalidProfile { id: String, source: ValidationError },
    #[error("state refers to a missing profile: {0}")]
    MissingProfile(String),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("sandbox reservation batch failed: {0}")]
    ReservationCommit(#[source] Arc<StoreError>),
    #[error("sandbox reservation writer stopped")]
    ReservationWriterStopped,
    #[error(transparent)]
    Driver(#[from] VmmError),
    #[error("system time is outside the supported range")]
    Clock,
    #[error("runtime lock was poisoned")]
    Poisoned,
    #[error(transparent)]
    SandboxType(sandbox_types::TypeError),
    #[error("state backup operation failed: {0:?}")]
    Backup(pp_api::BackupError),
}

enum Backend {
    Fake(FakeVmm),
    Node(NodeClient),
}

impl Backend {
    fn id(&self) -> &'static str {
        match self {
            Self::Fake(_) => FAKE_NODE,
            Self::Node(_) => REMOTE_NODE,
        }
    }

    fn call(&self, request: NodeRequest) -> Result<NodeReply, RuntimeError> {
        match self {
            Self::Fake(vmm) => Ok(apply(vmm, request, CreateCheck::default())?),
            Self::Node(node) => Ok(node.call(request)?),
        }
    }

    fn delete(&self, id: Uuid) -> Result<(), RuntimeError> {
        match self.call(NodeRequest::Delete { id })? {
            NodeReply::Ok => Ok(()),
            _ => Err(VmmError::Driver("unexpected node delete response".into()).into()),
        }
    }
}

pub(crate) struct Runtime {
    store: Arc<Mutex<Store>>,
    reservation_writer: ReservationWriter,
    reader: Option<Mutex<Store>>,
    profiles: RwLock<HashMap<String, Arc<Profile>>>,
    installed_profiles: HashSet<String>,
    hosted_type_updates: Mutex<()>,
    backend: Backend,
    max_sandboxes: NonZeroU32,
    sandbox_locks: Mutex<HashMap<Uuid, Weak<Mutex<()>>>>,
    // Sandboxes with a requested sleep in progress.
    requested_sleeps: Mutex<HashSet<Uuid>>,
    waiting_placements: Mutex<placement::WaitingPlacements>,
    sent_starts: Mutex<placement::SentStarts>,
    reservations_changed: watch::Sender<()>,
    reconciliation_errors: Mutex<HashMap<Uuid, Instant>>,
    recovery: Mutex<RecoveryHealth>,
    backup: Mutex<backup::Schedule>,
    sleep_copies: Mutex<sleep_copies::SleepCopies>,
    storage_room: Mutex<sleep_copies::StorageRoom>,
    hosted_disk_limit_mib: AtomicU32,
    reconciliation_failure_threshold: NonZeroU32,
    storage: Arc<StorageHealth>,
    hosted_enabled: AtomicBool,
    sleep_support: Mutex<Option<(Instant, bool)>>,
    idle_sleep: idle_sleep::IdleSleep,
    release_hosted_disks: AtomicBool,
    release_cursor: Mutex<Uuid>,
}

#[derive(Default)]
pub(crate) struct CreateCancellation(Mutex<CreateProgress>);

#[derive(Default)]
enum CreateProgress {
    #[default]
    Waiting,
    Staging(Uuid),
    Staged,
    Cancelled,
}

impl CreateCancellation {
    fn register(&self, id: Uuid) -> Result<(), RuntimeError> {
        let mut progress = self.0.lock().map_err(|_| RuntimeError::Poisoned)?;
        if matches!(*progress, CreateProgress::Cancelled) {
            return Err(RuntimeError::Conflict("sandbox create was cancelled"));
        }
        *progress = CreateProgress::Staging(id);
        Ok(())
    }

    fn check(&self) -> Result<(), RuntimeError> {
        let progress = self.0.lock().map_err(|_| RuntimeError::Poisoned)?;
        if matches!(*progress, CreateProgress::Cancelled) {
            return Err(RuntimeError::Conflict("sandbox create was cancelled"));
        }
        Ok(())
    }

    fn complete_staging(&self) -> Result<(), RuntimeError> {
        let mut progress = self.0.lock().map_err(|_| RuntimeError::Poisoned)?;
        if !matches!(*progress, CreateProgress::Staging(_)) {
            return Err(RuntimeError::Conflict("sandbox create was cancelled"));
        }
        // A subsequent disconnect leaves publication to the handler or the
        // reconciliation sweep. Once readiness is committed a retry can publish.
        *progress = CreateProgress::Staged;
        Ok(())
    }

    pub(crate) fn cancel(&self) -> Option<Uuid> {
        let mut progress = self.0.lock().ok()?;
        match *progress {
            CreateProgress::Staging(id) => {
                *progress = CreateProgress::Cancelled;
                Some(id)
            }
            CreateProgress::Waiting => {
                *progress = CreateProgress::Cancelled;
                None
            }
            CreateProgress::Staged | CreateProgress::Cancelled => None,
        }
    }
}

pub(crate) enum CreateOutcome {
    Ready(Sandbox, Arc<Mutex<()>>),
    Replay(Sandbox),
    Pending(Uuid),
}

#[derive(Default)]
pub(crate) struct StorageHealth(AtomicU64);

impl StorageHealth {
    fn generation(&self) -> u64 {
        self.0.load(Ordering::Acquire)
    }

    pub(crate) fn require_available(&self) -> Result<(), RuntimeError> {
        if self.generation() & 1 == 0 {
            Ok(())
        } else {
            Err(RuntimeError::StorageUnavailable)
        }
    }

    pub(crate) fn observe(&self, error: RuntimeError) -> RuntimeError {
        if !error.is_store_failure() {
            return error;
        }
        // The low bit indicates an outage. Every new failure changes the
        // generation so an older recovery cannot clear it.
        let previous = self
            .0
            .try_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                Some(state.wrapping_add(2) | 1)
            })
            .expect("storage generation always advances");
        if previous & 1 == 0 {
            tracing::error!(%error, "runtime state storage is unavailable");
        }
        RuntimeError::StorageUnavailable
    }

    fn recover(&self, generation: u64) {
        if self
            .0
            .compare_exchange(
                generation,
                generation & !1,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
        {
            tracing::info!("runtime state storage recovered");
        }
    }
}

impl RuntimeError {
    fn is_store_failure(&self) -> bool {
        match self {
            Self::Store(error) => error.storage_unavailable(),
            Self::ReservationCommit(error) => error.storage_unavailable(),
            Self::ReservationWriterStopped => true,
            _ => false,
        }
    }

    fn reconciliation_error_class(&self) -> RecoveryErrorClass {
        match self {
            Self::StorageUnavailable
            | Self::Store(_)
            | Self::ReservationCommit(_)
            | Self::ReservationWriterStopped => RecoveryErrorClass::Storage,
            Self::Driver(VmmError::HostCapacity { .. }) | Self::Capacity(_) => {
                RecoveryErrorClass::Capacity
            }
            Self::Driver(_) => RecoveryErrorClass::Node,
            Self::InvalidProfile { .. } | Self::MissingProfile(_) => {
                RecoveryErrorClass::Configuration
            }
            _ => RecoveryErrorClass::Internal,
        }
    }
}

fn is_parked(state: pp_api::power::SleepState) -> bool {
    use pp_api::power::SleepState::{Asleep, Failed};
    matches!(state, Asleep | Failed)
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct RequestWoke {
    pub boot: u64,
    pub cold_boot: bool,
    /// Whether the latest wake used the saved memory.
    pub memory_restored: bool,
}

impl Runtime {
    pub(crate) fn new(
        mut store: Store,
        profiles: &[Profile],
        node: Option<NodeClient>,
        max_sandboxes: NonZeroU32,
    ) -> Result<Self, RuntimeError> {
        for profile in profiles {
            profile
                .validate()
                .map_err(|source| RuntimeError::InvalidProfile {
                    id: profile.id.clone(),
                    source,
                })?;
        }
        let backend = match node {
            Some(node) => {
                if !matches!(
                    node.call(NodeRequest::Describe)?,
                    NodeReply::Capabilities(_)
                ) {
                    return Err(VmmError::Driver("invalid node describe response".into()).into());
                }
                Backend::Node(node)
            }
            None => Backend::Fake(FakeVmm::default()),
        };
        store.register_catalog(
            profiles,
            &Node {
                id: backend.id().into(),
                state: NodeState::Ready,
                protocol_version: NODE_PROTOCOL_VERSION.into(),
            },
        )?;
        let idle_sleep_status = idle_sleep::begin_idle_sleep(&backend);
        let idle_sleep = idle_sleep::IdleSleep::new(
            idle_sleep_status,
            if idle_sleep_status != pp_api::power::IdleSleepStatus::Disabled {
                store.idle_sleep_candidates(backend.id(), now_ms()?, None)?
            } else {
                HashMap::new()
            },
        );
        let reader = store.open_reader()?.map(Mutex::new);
        let catalog_ids: HashSet<_> = store.hosted_type_profile_ids()?.into_iter().collect();
        let profiles: HashMap<_, _> = store
            .profile_definitions()?
            .into_iter()
            .map(|profile| (profile.id.clone(), Arc::new(profile)))
            .collect();
        let installed_profiles = profiles
            .keys()
            .filter(|id| !catalog_ids.contains(*id))
            .cloned()
            .collect();
        let hosted_enabled = AtomicBool::new(store.has_hosted_enrollment()?);
        let store = Arc::new(Mutex::new(store));
        let storage = Arc::new(StorageHealth::default());
        let reservation_writer = ReservationWriter::start(Arc::clone(&store), Arc::clone(&storage))
            .map_err(StoreError::from)?;
        let runtime = Self {
            store,
            reservation_writer,
            reader,
            profiles: RwLock::new(profiles),
            installed_profiles,
            hosted_type_updates: Mutex::new(()),
            backend,
            max_sandboxes,
            sandbox_locks: Mutex::new(HashMap::new()),
            requested_sleeps: Mutex::default(),
            waiting_placements: Mutex::default(),
            sent_starts: Mutex::default(),
            reservations_changed: watch::Sender::new(()),
            reconciliation_errors: Mutex::new(HashMap::new()),
            recovery: Mutex::new(RecoveryHealth::default()),
            backup: Mutex::new(backup::Schedule::default()),
            sleep_copies: Mutex::default(),
            storage_room: Mutex::default(),
            hosted_disk_limit_mib: AtomicU32::new(u32::MAX),
            reconciliation_failure_threshold: pp_vmm::recovery_failure_threshold(
                "PP_API_RECONCILIATION_FAILURE_THRESHOLD",
            ),
            storage,
            hosted_enabled,
            sleep_support: Mutex::new(None),
            idle_sleep,
            release_hosted_disks: AtomicBool::new(false),
            release_cursor: Mutex::new(Uuid::nil()),
        };
        if matches!(runtime.backend, Backend::Fake(_)) {
            runtime.recover_fake()?;
            runtime.record_reconciliation(None);
        }
        // Remote VMs and interrupted creates reconcile in maintenance. Their
        // existing SQLite reservations still count against new admission.
        Ok(runtime)
    }

    fn recover_fake(&self) -> Result<(), RuntimeError> {
        self.expire_hosted()?;
        let pending = self.read_store()?.pending_sandboxes()?;
        for sandbox in pending {
            if sandbox.node_id == FAKE_NODE && !sandbox.labels.contains_key(PROTECTED_LABEL) {
                self.backend.delete(sandbox.id)?;
                self.cancel_pending_after_cleanup(sandbox.id)?;
            }
        }
        let sandboxes = self.read_store()?.sandboxes()?;
        for sandbox in sandboxes.into_iter().filter(|sandbox| {
            sandbox.node_id == FAKE_NODE && !sandbox.labels.contains_key(PROTECTED_LABEL)
        }) {
            if self.read_store()?.sandbox_is_hosted(sandbox.id)? {
                self.store()?.mark_sandbox_dead(sandbox.id)?;
                continue;
            }
            let profile = self
                .profile(&sandbox.profile_id)?
                .ok_or_else(|| RuntimeError::MissingProfile(sandbox.profile_id.clone()))?;
            self.start_vm(sandbox.id, &profile)?;
            if sandbox.state == SandboxState::Paused {
                self.set_vm_state(sandbox.id, SandboxState::Paused)?;
            }
        }
        self.purge_keys()
    }

    fn profile(&self, id: &str) -> Result<Option<Arc<Profile>>, RuntimeError> {
        Ok(self
            .profiles
            .read()
            .map_err(|_| RuntimeError::Poisoned)?
            .get(id)
            .cloned())
    }

    pub(crate) fn has_hosted(&self) -> bool {
        self.hosted_enabled.load(Ordering::Acquire)
    }

    pub(crate) fn require_storage(&self) -> Result<(), RuntimeError> {
        self.storage.require_available()
    }

    pub(crate) fn storage_unavailable(&self) -> bool {
        self.storage.require_available().is_err()
    }

    pub(crate) fn observe_store_error(&self, error: RuntimeError) -> RuntimeError {
        self.storage.observe(error)
    }

    pub(crate) fn maintain(&self, purge_keys: bool) -> Result<(), RuntimeError> {
        let result = self.maintain_once(purge_keys);
        let failure = match &result {
            Ok(failure) => *failure,
            Err(error) => Some(error.reconciliation_error_class()),
        };
        self.record_reconciliation(failure);
        result.map(|_| ())
    }

    pub(crate) fn recovery_health(&self) -> RecoveryHealth {
        let mut health = self
            .recovery
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        health.idle_sleep = self.idle_sleep.health();
        if let Some(backup) = &mut health.backup {
            backup.sleepers_not_copied = self.sleepers_not_copied();
        }
        health.degraded = health.reconciliation.degraded
            || health.unexpected_paused_sandboxes > 0
            || health.missing_sandbox_records > 0
            || health.unreadable_sandbox_records > 0
            || health.warm_pools.values().any(|pool| pool.degraded)
            || health
                .backup
                .as_ref()
                .is_some_and(|backup| backup.check.degraded);
        health
    }

    pub(crate) fn record_reconciliation(&self, failure: Option<RecoveryErrorClass>) {
        let mut health = self
            .recovery
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(error) = failure {
            health.reconciliation.record_failure(
                ReconciliationStatus::Failing,
                error,
                self.reconciliation_failure_threshold,
            );
        } else {
            health
                .reconciliation
                .record_success(ReconciliationStatus::Ok, now_ms().ok());
        }
    }

    fn maintain_once(&self, purge_keys: bool) -> Result<Option<RecoveryErrorClass>, RuntimeError> {
        let generation = self.storage.generation();
        let recovering = generation & 1 != 0;
        if recovering {
            let mut store = self.store()?;
            if let Some(reopened) = store.reopen_writer()? {
                let reader = reopened.open_reader()?;
                if let (Some(slot), Some(reader)) = (&self.reader, reader) {
                    *slot.lock().map_err(|_| RuntimeError::Poisoned)? = reader;
                }
                *store = reopened;
            } else {
                store.probe_write()?;
            }
        }
        if purge_keys {
            self.purge_keys()?;
        }
        // A pending lease change needs the sandbox in this boot.
        self.confirm_unordered_placements()?;
        self.reconcile_hosted_leases()?;
        self.expire_hosted()?;
        let failure = self.reconcile_node()?;
        if recovering && failure.is_none() {
            self.storage.recover(generation);
        }
        Ok(failure)
    }

    pub(crate) fn reconcile_node(&self) -> Result<Option<RecoveryErrorClass>, RuntimeError> {
        let Backend::Node(node) = &self.backend else {
            return Ok(None);
        };
        let started = Instant::now();
        if let Ok(mut errors) = self.reconciliation_errors.lock() {
            errors.retain(|_, logged| logged.elapsed() < RECONCILE_LOG_INTERVAL);
        }
        let cutoff = now_ms()?.saturating_sub(KEYED_CREATE_GRACE_MS);
        let cutoff = i64::try_from(cutoff).map_err(|_| RuntimeError::Clock)?;
        let (active, pending, unpublished) = {
            let store = self.read_store()?;
            (
                store.sandboxes()?,
                store.pending_sandboxes()?,
                store.unpublished_sandboxes(self.backend.id(), cutoff)?,
            )
        };
        let NodeReply::Inventory {
            machines,
            sleeping,
            untracked_jails,
            sandbox_record_issues,
            unused_pool_vms,
            reattached_paused,
            warm_pools,
            backup,
            ..
        } = node.call(NodeRequest::Inventory)?
        else {
            return Err(VmmError::Driver("invalid node inventory response".into()).into());
        };
        self.update_backup_policy(backup.as_ref().map(|(policy, _)| *policy));
        {
            let paused: HashSet<_> = reattached_paused.into_iter().collect();
            let mut health = self
                .recovery
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            health.warm_pools = warm_pools;
            health.backup = backup.map(|(_, health)| health);
            health.unexpected_paused_sandboxes = active
                .iter()
                .filter(|sandbox| {
                    sandbox.node_id == self.backend.id()
                        && sandbox.state == SandboxState::Running
                        && paused.contains(&sandbox.id)
                })
                .count();
        }
        let known: HashSet<_> = active
            .iter()
            .chain(&pending)
            .map(|sandbox| sandbox.id)
            .collect();
        let preserved: HashSet<_> = sandbox_record_issues
            .iter()
            .flat_map(|issue| {
                [Some(issue.sandbox_id), issue.instance_id]
                    .into_iter()
                    .flatten()
            })
            .collect();
        let orphan_ids: HashSet<_> = machines
            .iter()
            .chain(&untracked_jails)
            .chain(sleeping.keys())
            .copied()
            .filter(|id| !known.contains(id) && !preserved.contains(id))
            .collect();
        let orphans: Vec<_> = orphan_ids.iter().map(|&id| (id, ())).collect();
        let missing_catalog = std::sync::atomic::AtomicUsize::new(0);
        let orphan_error = self.reconcile_batch(&orphans, |id, ()| {
            if self.reconcile_orphan(id, unused_pool_vms.contains(&id))? {
                missing_catalog.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            Ok(())
        })?;
        {
            let mut health = self
                .recovery
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let missing = sandbox_record_issues
                .iter()
                .filter(|issue| issue.problem == pp_api::SandboxRecordProblem::MissingRecord)
                .count();
            health.missing_sandbox_records = missing + missing_catalog.into_inner();
            health.unreadable_sandbox_records = sandbox_record_issues.len() - missing;
        }
        let machines: HashSet<_> = machines
            .into_iter()
            .chain(sleeping.keys().copied())
            .collect();
        let missing = active
            .iter()
            .filter(|sandbox| !machines.contains(&sandbox.id))
            .map(|sandbox| (sandbox, false));
        let stale: Vec<_> = missing
            .chain(pending.iter().map(|sandbox| (sandbox, true)))
            .filter(|(sandbox, _)| !preserved.contains(&sandbox.id))
            .map(|(sandbox, pending)| (sandbox.id, (sandbox, pending)))
            .collect();
        let stale_error = self.reconcile_batch(&stale, |_, &(sandbox, pending)| {
            self.reconcile_sandbox(sandbox, pending)
        })?;
        let unpublished: Vec<_> = unpublished
            .iter()
            .filter(|sandbox| !preserved.contains(&sandbox.id))
            .map(|sandbox| (sandbox.id, sandbox))
            .collect();
        let unpublished_error = self.reconcile_batch(&unpublished, |_, sandbox| {
            self.reconcile_unpublished(sandbox, cutoff)
        })?;
        let failure = unpublished_error.or(stale_error).or(orphan_error);
        tracing::debug!(target: "pp_startup", orphans = orphans.len(), stale = stale.len(), unpublished = unpublished.len(), elapsed_ms = started.elapsed().as_millis() as u64, reconciled = failure.is_none(), "API reconciliation completed");
        Ok(failure)
    }

    fn reconcile_batch<T: Sync>(
        &self,
        entries: &[(Uuid, T)],
        reconcile: impl Fn(Uuid, &T) -> Result<(), RuntimeError> + Sync,
    ) -> Result<Option<RecoveryErrorClass>, RuntimeError> {
        let run = |batch: &[(Uuid, T)]| {
            let mut failure = None;
            for (id, entry) in batch {
                if let Err(error) = reconcile(*id, entry) {
                    failure = Some(error.reconciliation_error_class());
                    self.handle_reconciliation_error(*id, error)?;
                }
            }
            Ok::<_, RuntimeError>(failure)
        };
        if entries.len() <= 1 {
            return run(entries);
        }
        thread::scope(|scope| {
            let chunk = entries.len().div_ceil(RECONCILE_WORKERS);
            let run = &run;
            let workers: Vec<_> = entries
                .chunks(chunk)
                .map(|batch| scope.spawn(move || run(batch)))
                .collect();
            let mut failure = None;
            for worker in workers {
                failure = worker
                    .join()
                    .map_err(|_| RuntimeError::Poisoned)??
                    .or(failure);
            }
            Ok(failure)
        })
    }

    fn reconcile_unpublished(&self, sandbox: &Sandbox, cutoff_ms: i64) -> Result<(), RuntimeError> {
        if sandbox.labels.contains_key(PROTECTED_LABEL) {
            return Ok(());
        }
        let id = sandbox.id;
        let lock = self.sandbox_lock(id, "reconcile_unpublished")?;
        let Ok(_guard) = lock.try_lock() else {
            return Ok(());
        };
        // The create handler retains a reference across the optional initial exec.
        if Arc::strong_count(&lock) > 1 {
            return Ok(());
        }
        // A timed-out node delete can continue in the background. Fence replay
        // durably before sending it so a retry cannot publish a sandbox being removed.
        if !self.store()?.begin_reclaim_unpublished(id, cutoff_ms)? {
            return Ok(());
        }
        self.backend.delete(id)?;
        self.store()?.cancel_unpublished(id)?;
        self.reservations_changed.send_replace(());
        tracing::warn!(sandbox = %id, "reclaimed unpublished sandbox");
        Ok(())
    }

    pub(crate) fn publish_sandbox(&self, id: Uuid) -> Result<(), RuntimeError> {
        let publish = Instant::now();
        let lock = self.sandbox_lock(id, "publish")?;
        let started = Instant::now();
        let _guard = lock.lock().map_err(|_| RuntimeError::Poisoned)?;
        CreatePhase::record_debug(id, "publish_sandbox_lock_wait", started.elapsed());
        let started = Instant::now();
        let store = self.store()?;
        CreatePhase::record_debug(id, "publish_store_lock_wait", started.elapsed());
        self.storage.require_available()?;
        let result = match store.publish_sandbox(id) {
            Err(StoreError::SandboxMissing(_)) => Err(RuntimeError::Conflict(
                "sandbox create expired before publication",
            )),
            result => result.map_err(|error| self.observe_store_error(error.into())),
        };
        drop(store);
        CreatePhase::record_debug(id, "publish", publish.elapsed());
        result
    }

    fn handle_reconciliation_error(
        &self,
        id: Uuid,
        error: RuntimeError,
    ) -> Result<(), RuntimeError> {
        if error.is_store_failure() {
            return Err(error);
        }
        if let Ok(mut errors) = self.reconciliation_errors.lock()
            && should_log_reconciliation_error(&mut errors, id, Instant::now())
        {
            tracing::error!(sandbox = %id, %error, "sandbox reconciliation failed");
        }
        Ok(())
    }

    fn reconcile_orphan(&self, id: Uuid, unused_pool_vm: bool) -> Result<bool, RuntimeError> {
        let lock = self.sandbox_lock(id, "reconcile_orphan")?;
        let Ok(_guard) = lock.try_lock() else {
            return Ok(false);
        };
        let store = self.read_store()?;
        let Some((sandbox, ready)) = store.reservation_result(id)? else {
            if unused_pool_vm {
                drop(store);
                self.backend.delete(id)?;
                tracing::warn!(vm = %id, "removed a pool VM after its first cleanup failed");
                return Ok(false);
            }
            if let Ok(mut errors) = self.reconciliation_errors.lock()
                && should_log_reconciliation_error(&mut errors, id, Instant::now())
            {
                tracing::error!(sandbox = %id, "sandbox catalog record is missing; kept its files");
            }
            return Ok(true);
        };
        // A guest request can record a VM exit before the reaper removes its jail.
        let remove = ready
            && !sandbox.labels.contains_key(PROTECTED_LABEL)
            && (store.sandbox(id)?.is_some_and(|(_, deleted)| deleted)
                || (sandbox.state == SandboxState::Dead
                    && sandbox.node_id == self.backend.id()
                    && !store.sandbox_is_hosted(id)?));
        drop(store);
        if remove {
            self.backend.delete(id)?;
            tracing::warn!(sandbox = %id, "removed orphaned node resources");
        }
        Ok(false)
    }

    fn reconcile_sandbox(&self, sandbox: &Sandbox, pending: bool) -> Result<(), RuntimeError> {
        if sandbox.node_id != self.backend.id() || sandbox.labels.contains_key(PROTECTED_LABEL) {
            return Ok(());
        }
        let lock = self.sandbox_lock(sandbox.id, "reconcile_sandbox")?;
        let Ok(_guard) = lock.try_lock() else {
            return Ok(());
        };
        let current = self.read_store()?.reservation_result(sandbox.id)?;
        if !current.is_some_and(|(_, ready)| ready != pending) {
            return Ok(());
        }
        let result = if pending {
            if self.read_store()?.pending_placement(sandbox.id)?.is_some() {
                // A repeated signed order can recover the node's result. Generic
                // create cleanup would discard the kept placement disk.
                return self.settle_unanswered_placement(sandbox.id);
            }
            self.backend.delete(sandbox.id)?;
            self.cancel_pending_after_cleanup(sandbox.id)
        } else {
            if self.read_store()?.sandbox_is_hosted(sandbox.id)? {
                self.resolve_hosted_lease(sandbox.id)?;
                return self.observe_hosted_stop(sandbox.id);
            }
            // The first inventory only identifies candidates. Confirm that
            // this standalone sandbox is still missing before deleting it.
            if self.live_inventory()?.contains(&sandbox.id) {
                return Ok(());
            }
            self.backend.delete(sandbox.id)?;
            self.mark_sandbox_dead(sandbox.id)
        };
        match result {
            Ok(()) | Err(RuntimeError::Store(StoreError::SandboxMissing(_))) => Ok(()),
            Err(error) => Err(error),
        }
    }

    pub(crate) fn store(&self) -> Result<MutexGuard<'_, Store>, RuntimeError> {
        self.store.lock().map_err(|_| RuntimeError::Poisoned)
    }

    pub(crate) fn read_store(&self) -> Result<MutexGuard<'_, Store>, RuntimeError> {
        self.reader
            .as_ref()
            .unwrap_or(self.store.as_ref())
            .lock()
            .map_err(|_| RuntimeError::Poisoned)
    }

    pub(crate) fn purge_keys(&self) -> Result<(), RuntimeError> {
        self.store()?.purge_expired_keys(now_ms()?)?;
        Ok(())
    }

    pub(crate) fn sandbox_lock(
        &self,
        id: Uuid,
        caller: &'static str,
    ) -> Result<Arc<Mutex<()>>, RuntimeError> {
        let started = Instant::now();
        let mut locks = self
            .sandbox_locks
            .lock()
            .map_err(|_| RuntimeError::Poisoned)?;
        tracing::debug!(
            target: "pp_create", sandbox = %id, phase = "sandbox_lock_map_wait", caller,
            elapsed_us = started.elapsed().as_micros() as u64,
            "sandbox create phase"
        );
        locks.retain(|_, lock| lock.strong_count() != 0);
        if let Some(lock) = locks.get(&id).and_then(Weak::upgrade) {
            return Ok(lock);
        }
        let lock = Arc::new(Mutex::new(()));
        locks.insert(id, Arc::downgrade(&lock));
        Ok(lock)
    }

    #[cfg(test)]
    pub(crate) fn create(
        &self,
        request: &CreateSandbox,
        key: Option<&str>,
        started: Instant,
        mutation_started: Instant,
    ) -> Result<CreateOutcome, RuntimeError> {
        self.create_with_cancellation(
            request,
            key,
            started,
            mutation_started,
            &CreateCancellation::default(),
        )
    }

    pub(crate) fn cancel_node_create(&self, id: Uuid) {
        // The node fences registration and waits for the launch worker to exit.
        // The worker that owns the SQLite reservation releases it after cleanup.
        if let Backend::Node(_) = &self.backend
            && let Err(error) = self.backend.delete(id)
        {
            tracing::warn!(sandbox = %id, %error, "could not forward create cancellation to the node");
        }
    }

    pub(crate) fn create_with_cancellation(
        &self,
        request: &CreateSandbox,
        key: Option<&str>,
        started: Instant,
        mutation_started: Instant,
        cancellation: &CreateCancellation,
    ) -> Result<CreateOutcome, RuntimeError> {
        self.create_with_source(request, key, started, mutation_started, cancellation, None)
    }

    pub(crate) fn create_with_source(
        &self,
        request: &CreateSandbox,
        key: Option<&str>,
        started: Instant,
        mutation_started: Instant,
        cancellation: &CreateCancellation,
        snapshot: Option<Uuid>,
    ) -> Result<CreateOutcome, RuntimeError> {
        self.storage.require_available()?;
        cancellation.check()?;
        let mutate_wait = mutation_started.elapsed();
        if request.labels.contains_key(PROTECTED_LABEL) {
            return Err(RuntimeError::BadRequest(
                "ppr.ignore is reserved for discovery",
            ));
        }
        if let Some(on_wake) = &request.on_wake {
            on_wake
                .validate()
                .map_err(|error| RuntimeError::BadRequest(error.0))?;
        }
        let id = Uuid::new_v4();
        CreatePhase::record(id, "mutate_wait", mutate_wait);
        let admission = CreatePhase::begin(id, "admit");
        let preparation = Instant::now();
        let sandbox = Sandbox {
            id,
            template_id: request.profile_id.clone(),
            profile_id: request.profile_id.clone(),
            node_id: self.backend.id().into(),
            state: SandboxState::Running,
            labels: request.labels.clone(),
            created_at_ms: now_ms()?,
        };

        let profile = self
            .profile(&sandbox.profile_id)?
            .filter(|_| self.installed_profiles.contains(&sandbox.profile_id));
        let prepared = PreparedReservation::new(&sandbox)?.with_on_wake(request.on_wake.clone());
        CreatePhase::record(id, "admit_prepare", preparation.elapsed());

        if let Some(key) = key {
            let started = Instant::now();
            let store = self.read_store()?;
            CreatePhase::record_debug(id, "admit_reader_lock_wait", started.elapsed());
            let previous = store.idempotent_reservation(&prepared, key)?;
            drop(store);
            CreatePhase::record(id, "admit_idempotency_read", started.elapsed());
            if let Some(previous) = previous {
                return create_replay(previous);
            }
        }
        let profile = profile.ok_or(RuntimeError::NotFound("profile not found"))?;
        profile
            .resources
            .validate_vcpu()
            .map_err(StoreError::from)?;

        // Hold the sandbox lock from reservation through launch so reconciliation
        // cannot cancel a create that is still owned by this request.
        let lock = self.sandbox_lock(id, "create")?;
        let started_waiting = Instant::now();
        let _sandbox_lock = lock.lock().map_err(|_| RuntimeError::Poisoned)?;
        CreatePhase::record_debug(id, "admit_sandbox_lock_wait", started_waiting.elapsed());
        let (parked, parked_profile, _) = self.sleeping_slot_credit(&profile.id)?;
        let waiting = Instant::now();
        let committed = self
            .reservation_writer
            .write(Write::Reserve {
                request: Box::new(prepared),
                key: key.map(str::to_owned),
                max_per_node: profile
                    .admission
                    .max_per_node
                    .get()
                    .saturating_add(parked_profile),
                max_sandboxes: self.max_sandboxes.get().saturating_add(parked),
            })
            .map_err(|error| match error {
                RuntimeError::Store(StoreError::Capacity(details)) => {
                    RuntimeError::Capacity(details)
                }
                RuntimeError::ReservationCommit(error)
                    if matches!(*error, StoreError::TeardownFence(_)) =>
                {
                    RuntimeError::Store(StoreError::TeardownFence(
                        "admission is fenced for teardown",
                    ))
                }
                error => error,
            })?;
        CreatePhase::record(id, "admit_store_wait", committed.wait);
        CreatePhase::record(
            id,
            "admit_reserve",
            waiting.elapsed().saturating_sub(committed.wait),
        );
        match committed.result {
            ReservationWriteResult::Reserve(Reservation::New) => {
                CreatePhase::record(id, "admit_commit", committed.commit);
            }
            ReservationWriteResult::Reserve(Reservation::Existing(previous)) => {
                return create_replay(previous);
            }
            ReservationWriteResult::Ready => unreachable!("expected a reservation"),
        }
        drop(admission);
        if let Err(error) = cancellation
            .register(sandbox.id)
            .and_then(|()| self.storage.require_available())
            .and_then(|()| match snapshot {
                Some(snapshot) => {
                    self.start_restored_disk(sandbox.id, snapshot, (*profile).clone())
                }
                None => self.start_vm(sandbox.id, &profile),
            })
            .and_then(|()| cancellation.complete_staging())
            .and_then(|()| self.finish_reservation(sandbox.id))
        {
            let error = self.observe_store_error(error);
            // The node reports a problem with the image before it allocates any VM resources.
            let cleanup = if matches!(
                error,
                RuntimeError::ImageNotInstalled { .. }
                    | RuntimeError::ImageUnchecked
                    | RuntimeError::ImageUnusable
            ) {
                self.cancel_reservation(sandbox.id)
            } else {
                self.backend
                    .delete(sandbox.id)
                    .and_then(|()| self.cancel_reservation(sandbox.id))
            };
            if let Err(cleanup) = cleanup {
                let cleanup = self.observe_store_error(cleanup);
                tracing::error!(sandbox = %sandbox.id, %cleanup, "sandbox reservation cleanup failed");
                if matches!(cleanup, RuntimeError::StorageUnavailable) {
                    return Err(cleanup);
                }
            }
            return Err(error);
        }
        CreatePhase::record(id, "critical_path", started.elapsed());
        drop(_sandbox_lock);
        Ok(CreateOutcome::Ready(sandbox, lock))
    }

    pub(crate) fn reservation_events(&self) -> watch::Receiver<()> {
        self.reservations_changed.subscribe()
    }

    pub(crate) fn reservation_result(
        &self,
        reservation: Uuid,
    ) -> Result<Option<CreateOutcome>, RuntimeError> {
        Ok(self
            .read_store()?
            .reservation_result(reservation)?
            .map(|(mut sandbox, ready)| {
                if ready {
                    if sandbox.state != SandboxState::Dead {
                        sandbox.state = SandboxState::Running;
                    }
                    CreateOutcome::Replay(sandbox)
                } else {
                    CreateOutcome::Pending(reservation)
                }
            }))
    }

    fn finish_reservation(&self, id: Uuid) -> Result<(), RuntimeError> {
        let started = Instant::now();
        if self.idle_sleep.enabled() {
            self.idle_sleep.track(&*self.read_store()?, id, false);
        }
        let committed = self.reservation_writer.write(Write::Ready(id))?;
        CreatePhase::record(id, "ready_store_wait", committed.wait);
        CreatePhase::record(id, "ready_commit", committed.commit);
        CreatePhase::record(id, "ready_write", started.elapsed());
        self.reservations_changed.send_replace(());
        Ok(())
    }

    fn cancel_pending_after_cleanup(&self, id: Uuid) -> Result<(), RuntimeError> {
        let mut store = self.store()?;
        if store
            .fail_hosted(id, "interrupted_create", hosted::from_ms(now_ms()?)?)?
            .is_none()
        {
            store.cancel_reservation(id)?;
        }
        self.reservations_changed.send_replace(());
        Ok(())
    }

    fn cancel_reservation(&self, id: Uuid) -> Result<(), RuntimeError> {
        self.store()?.cancel_reservation(id)?;
        self.reservations_changed.send_replace(());
        Ok(())
    }

    pub(crate) fn get(&self, id: Uuid) -> Result<Sandbox, RuntimeError> {
        let mut sandbox = self.stored_sandbox(id)?;
        if self.storage_unavailable()
            && sandbox.state != SandboxState::Dead
            && sandbox.node_id == self.backend.id()
            && !sandbox.labels.contains_key(PROTECTED_LABEL)
            && !self.live_inventory()?.contains(&id)
        {
            sandbox.state = SandboxState::Dead;
        }
        let store = self.read_store()?;
        self.public_sandbox(&mut sandbox, &store)?;
        Ok(sandbox)
    }

    pub(crate) fn list(&self) -> Result<Vec<Sandbox>, RuntimeError> {
        let mut sandboxes = self.read_store()?.published_sandboxes()?;
        if self.storage_unavailable() {
            let live: HashSet<_> = self.live_inventory()?.into_iter().collect();
            sandboxes.retain(|sandbox| {
                sandbox.node_id != self.backend.id()
                    || sandbox.labels.contains_key(PROTECTED_LABEL)
                    || live.contains(&sandbox.id)
            });
        }
        let store = self.read_store()?;
        for sandbox in &mut sandboxes {
            self.public_sandbox(sandbox, &store)?;
        }
        Ok(sandboxes)
    }

    fn public_sandbox(&self, sandbox: &mut Sandbox, store: &Store) -> Result<(), RuntimeError> {
        if let Some((type_id, _)) = store.hosted_sandbox_type(sandbox.id)? {
            sandbox.template_id.clone_from(&type_id);
            sandbox.profile_id = type_id;
        }
        Ok(())
    }

    fn live_inventory(&self) -> Result<Vec<Uuid>, RuntimeError> {
        match self.backend.call(NodeRequest::Inventory) {
            Ok(NodeReply::Inventory {
                mut machines,
                sleeping,
                ..
            }) => {
                machines.extend(sleeping.into_keys());
                Ok(machines)
            }
            _ => Err(RuntimeError::StorageUnavailable),
        }
    }

    fn stored_sandbox(&self, id: Uuid) -> Result<Sandbox, RuntimeError> {
        let store = self.read_store()?;
        Self::load_sandbox(&store, id)
    }

    fn load_sandbox(store: &Store, id: Uuid) -> Result<Sandbox, RuntimeError> {
        store
            .sandbox(id)?
            .filter(|(_, deleted)| !deleted)
            .map(|(sandbox, _)| sandbox)
            .ok_or(RuntimeError::NotFound("sandbox not found"))
    }

    pub(crate) fn mark_sandbox_dead(&self, id: Uuid) -> Result<(), RuntimeError> {
        match self.store()?.mark_sandbox_dead(id) {
            Ok(()) | Err(StoreError::SandboxMissing(_)) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    fn power_target(&self, id: Uuid, hosted: bool) -> Result<Sandbox, RuntimeError> {
        let sandbox = self.stored_sandbox(id)?;
        ensure_unprotected(&sandbox)?;
        self.ensure_current_node(&sandbox)?;
        if self.read_store()?.sandbox_is_hosted(id)? != hosted {
            return Err(RuntimeError::NotFound("sandbox not found"));
        }
        if sandbox.state == SandboxState::Dead {
            return Err(RuntimeError::SandboxDead);
        }
        Ok(sandbox)
    }

    pub(crate) fn sleep(
        &self,
        id: Uuid,
        hosted: bool,
    ) -> Result<pp_api::power::SandboxPower, RuntimeError> {
        self.require_storage()?;
        let lock = self.sandbox_lock(id, "sleep")?;
        let _guard = lock.try_lock().map_err(|_| VmmError::SleepBusy)?;
        let sandbox = self.power_target(id, hosted)?;
        if sandbox.state != SandboxState::Running {
            return Err(RuntimeError::Conflict("sandbox must be running"));
        }
        let (policy, on_wake, keep_memory) = {
            let store = self.read_store()?;
            let policy = store
                .sandbox_sleep_policy(sandbox.id)?
                .filter(|policy| policy.enabled)
                .ok_or(VmmError::SleepUnavailable)?;
            (
                policy,
                store.sandbox_on_wake(sandbox.id)?,
                store.sandbox_keeps_memory(sandbox.id)?,
            )
        };
        // Waiting for an automatic sleep below cancels a save that already runs.
        // A repeated request must not do that to the first one.
        let _request = RequestedSleep::begin(&self.requested_sleeps, id)?;
        self.wait_for_idle_sleep(id, Instant::now() + idle_sleep::WAIT_FOR_IDLE_SLEEP)?;
        drop(_guard);
        let reply = self.call_live_vm(NodeRequest::Sleep {
            id,
            policy,
            on_wake,
            keep_memory,
        })?;
        if !matches!(Self::check_host_capacity(reply)?, NodeReply::Ok) {
            return Err(VmmError::Driver("unexpected sleep response".into()).into());
        }
        let power = self.power(id)?;
        if power.parked_at_ms.is_some() {
            self.idle_sleep.check_power_on_request(id);
            self.backup_after_sleep(sandbox, hosted);
        }
        Ok(power)
    }

    /// Sleep on request, waiting out a sleep or wake that is already running.
    /// `None` means the sandbox stayed awake because it is in use.
    pub(crate) fn sleep_when_settled(
        &self,
        id: Uuid,
        hosted: bool,
        wait: Duration,
    ) -> Result<Option<pp_api::power::SandboxPower>, RuntimeError> {
        use pp_api::power::SleepState;
        const IN_USE_WAIT: Duration = Duration::from_secs(2);
        let started = Instant::now();
        let mut awake_since = None;
        loop {
            match self.sleep(id, hosted) {
                Err(RuntimeError::Driver(VmmError::SleepBusy | VmmError::IdleSleepRefused(_))) => {}
                result => return result.map(Some),
            }
            let sleeping = lock_requests(&self.requested_sleeps).contains(&id);
            // If the node cannot answer, the next try reports the reason.
            let awake = !sleeping
                && self
                    .power(id)
                    .is_ok_and(|power| power.power == SleepState::Awake);
            // Another caller can hold the sandbox for a moment before its
            // power state changes, so one awake reading is not enough.
            if !awake {
                awake_since = None;
            } else if awake_since.get_or_insert_with(Instant::now).elapsed() >= IN_USE_WAIT {
                tracing::info!(sandbox = %id, "a requested sleep ended because the sandbox stayed in use");
                return Ok(None);
            }
            if started.elapsed() >= wait {
                return Err(VmmError::SleepBusy.into());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn backup_after_sleep(&self, sandbox: Sandbox, hosted: bool) {
        let backup = self.backup_policy();
        if backup.backs_up_sleepers()
            && backup.hosted == hosted
            && self.capture_newly_parked(sandbox, hosted).is_err()
        {
            tracing::warn!("parked disk backup will retry during maintenance");
        }
    }

    pub(crate) fn wake(
        &self,
        id: Uuid,
        hosted: bool,
        allow_memory_loss: bool,
    ) -> Result<pp_api::power::WakeResult, RuntimeError> {
        Self::retry_busy_wake(|| self.wake_once(id, hosted, allow_memory_loss))
    }

    /// Tries again for a moment, so that two calls at once both succeed. The
    /// backup after an automatic sleep also holds the sandbox for a moment.
    fn retry_busy_wake(
        wake: impl Fn() -> Result<pp_api::power::WakeResult, RuntimeError>,
    ) -> Result<pp_api::power::WakeResult, RuntimeError> {
        const RETRY_FOR: Duration = Duration::from_secs(2);
        let started = Instant::now();
        loop {
            match wake() {
                Err(RuntimeError::Driver(VmmError::SleepBusy)) if started.elapsed() < RETRY_FOR => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                result => return result,
            }
        }
    }

    fn wake_once(
        &self,
        id: Uuid,
        hosted: bool,
        allow_memory_loss: bool,
    ) -> Result<pp_api::power::WakeResult, RuntimeError> {
        self.require_storage()?;
        let lock = self.sandbox_lock(id, "wake")?;
        let _guard = lock.try_lock().map_err(|_| VmmError::SleepBusy)?;
        let sandbox = self.power_target(id, hosted)?;
        self.wait_for_idle_sleep(id, Instant::now() + idle_sleep::WAIT_FOR_IDLE_SLEEP)?;
        self.wake_locked(sandbox, hosted, allow_memory_loss, None)
    }

    pub(crate) fn wake_hosted(
        &self,
        target: &pp_api::hosted::Target,
        allow_memory_loss: bool,
    ) -> Result<pp_api::power::WakeResult, RuntimeError> {
        match Self::retry_busy_wake(|| self.wake_hosted_once(target, allow_memory_loss)) {
            Err(RuntimeError::Driver(VmmError::SleepBusy)) => {
                tracing::info!(
                    sandbox = %target.sandbox_id,
                    reason = "sandbox_busy",
                    "wake order refused; the caller can try again"
                );
                Err(RuntimeError::HostedBusy)
            }
            result => result,
        }
    }

    fn wake_hosted_once(
        &self,
        target: &pp_api::hosted::Target,
        allow_memory_loss: bool,
    ) -> Result<pp_api::power::WakeResult, RuntimeError> {
        self.require_storage()?;
        let id = target.sandbox_id;
        let lock = self.sandbox_lock(id, "wake")?;
        let _guard = lock.try_lock().map_err(|_| VmmError::SleepBusy)?;
        self.require_placement_boot(target)?;
        let sandbox = self.power_target(id, true)?;
        self.wait_for_idle_sleep(id, Instant::now() + idle_sleep::WAIT_FOR_IDLE_SLEEP)?;
        self.wake_locked(sandbox, true, allow_memory_loss, None)
    }

    fn wake_locked(
        &self,
        sandbox: Sandbox,
        hosted: bool,
        allow_memory_loss: bool,
        deadline: Option<Instant>,
    ) -> Result<pp_api::power::WakeResult, RuntimeError> {
        let id = sandbox.id;
        let generation = if hosted {
            self.read_store()?
                .hosted_target(id)?
                .map(|target| target.generation)
        } else {
            None
        };
        let request = NodeRequest::Wake {
            id,
            generation: generation.filter(|generation| *generation > 1),
            allow_memory_loss: hosted || allow_memory_loss,
            management: hosted,
        };
        let _waking = hosted.then(|| self.take_storage_room(id)).transpose()?;
        let result = match (deadline, &self.backend) {
            (Some(deadline), Backend::Node(node)) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(VmmError::SleepBusy.into());
                }
                node.call_with_timeout(request, Some(remaining))
                    .map_err(RuntimeError::from)
                    .map_err(|error| {
                        if Instant::now() >= deadline {
                            VmmError::SleepBusy.into()
                        } else {
                            error
                        }
                    })
            }
            _ => self.call_live_vm(request),
        };
        let reply = result.map_err(|error| match error {
            RuntimeError::Driver(VmmError::HostCapacity { .. }) => RuntimeError::WakeCapacity,
            other => other,
        })?;
        let memory_restored = match reply {
            NodeReply::Woke(memory_restored) => memory_restored,
            NodeReply::HostCapacity { .. } => return Err(RuntimeError::WakeCapacity),
            _ => return Err(VmmError::Driver("unexpected wake response".into()).into()),
        };
        self.idle_sleep_woke(id);
        let power = self.power(id)?;
        Ok(pp_api::power::WakeResult {
            sandbox,
            memory_restored,
            boot: power.boot,
            reason: power.wake_reason,
        })
    }

    pub(crate) fn standalone_power(
        &self,
        id: Uuid,
    ) -> Result<pp_api::power::SandboxPower, RuntimeError> {
        self.power_target(id, false)?;
        self.power(id)
    }

    pub(crate) fn power(&self, id: Uuid) -> Result<pp_api::power::SandboxPower, RuntimeError> {
        match self.call_live_vm(NodeRequest::Power { id })? {
            NodeReply::Power(mut power) => {
                if let Some(target) = self.read_store()?.hosted_target(id)? {
                    power.generation = target.generation;
                }
                power.cannot_sleep = self.idle_sleep.cannot_sleep(id);
                Ok(power)
            }
            _ => Err(VmmError::Driver("unexpected power response".into()).into()),
        }
    }

    /// Whether this server puts sandboxes to sleep. Only its configuration and build
    /// decide that, so the answer stays the same while sandboxes sleep and wake.
    pub(crate) fn offers_sleep(&self) -> bool {
        self.idle_sleep.ready()
    }

    /// Whether this server knows the power state of sandboxes and takes wake orders, also
    /// with sleep off.
    pub(crate) fn understands_sleep(&self) -> bool {
        matches!(self.backend, Backend::Node(_))
    }

    /// Whether sandboxes can wake from the backup storage here, and the capacity report
    /// says how many are there. Does not depend on the switch that sends them there.
    pub(crate) fn wakes_from_storage(&self) -> Result<bool, RuntimeError> {
        // After a start, sandboxes in the storage are known before the backup settings.
        Ok(self.understands_sleep()
            && (self.backup_policy().hosted || !self.read_store()?.disks_in_storage()?.is_empty()))
    }

    /// Whether the node can be asked for the power state now.
    pub(crate) fn reports_power(&self) -> bool {
        self.understands_sleep() && self.check_sleep_support(Duration::from_secs(2)).is_ok()
    }

    /// Whether a sandbox can be asleep. Also true on a server with sleep off while it
    /// still has a sleeping sandbox.
    pub(crate) fn sleep_enabled(&self) -> bool {
        self.check_sleep_support(Duration::from_secs(2))
            .unwrap_or(false)
    }

    fn check_sleep_support(&self, remaining: Duration) -> Result<bool, RuntimeError> {
        let Backend::Node(node) = &self.backend else {
            return Ok(false);
        };
        if remaining.is_zero() {
            return Err(VmmError::SleepBusy.into());
        }
        let deadline = Instant::now() + remaining;
        let mut cache = idle_sleep::lock_sleep_operation(&self.sleep_support, deadline)?;
        if let Some((checked, supported)) = *cache
            && checked.elapsed() < Duration::from_secs(2)
        {
            return Ok(supported);
        }
        let timeout = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_secs(2));
        if timeout.is_zero() {
            return Err(VmmError::SleepBusy.into());
        }
        let supported = match node.call_with_timeout(NodeRequest::SleepSupported, Some(timeout)) {
            Ok(NodeReply::SleepSupported(supported)) => supported,
            Err(VmmError::SleepUnavailable) => false,
            Ok(_) => return Err(VmmError::SleepUnavailable.into()),
            Err(error) => return Err(error.into()),
        };
        *cache = Some((Instant::now(), supported));
        Ok(supported)
    }

    fn sleeping_slot_credit(&self, profile: &str) -> Result<(u32, u32, u32), RuntimeError> {
        let (parked, reserve) = self.sleeping_slots()?;
        let same = parked
            .iter()
            .filter(|sandbox| sandbox.profile_id == profile)
            .count();
        let total = parked.len() as u32;
        Ok((total, same as u32, total.min(reserve)))
    }

    fn sleeping_slots(&self) -> Result<(Vec<Sandbox>, u32), RuntimeError> {
        if !self.sleep_enabled() {
            return Ok((Vec::new(), 0));
        }
        let NodeReply::Inventory {
            sleeping,
            wake_reserve_slots,
            ..
        } = self.backend.call(NodeRequest::Inventory)?
        else {
            return Err(VmmError::Driver("unexpected sleep inventory response".into()).into());
        };
        let store = self.read_store()?;
        let mut parked = Vec::new();
        for (id, state) in sleeping {
            if is_parked(state)
                && let Some((sandbox, false)) = store.sandbox(id)?
                && sandbox.state == SandboxState::Running
                && sandbox.node_id == self.backend.id()
            {
                parked.push(sandbox);
            }
        }
        Ok((parked, wake_reserve_slots.unwrap_or_default()))
    }

    fn parked_ids(&self) -> Result<HashSet<Uuid>, RuntimeError> {
        let NodeReply::Inventory { sleeping, .. } = self.backend.call(NodeRequest::Inventory)?
        else {
            return Err(VmmError::Driver("unexpected power inventory response".into()).into());
        };
        Ok(sleeping
            .into_iter()
            .filter(|(_, state)| is_parked(*state))
            .map(|(id, _)| id)
            .collect())
    }

    pub(crate) fn power_capacity(&self) -> Result<pp_api::power::PowerCapacity, RuntimeError> {
        let NodeReply::Inventory {
            machines,
            sleeping,
            away,
            wake_reserve_slots,
            ..
        } = self.backend.call(NodeRequest::Inventory)?
        else {
            return Err(VmmError::Driver("unexpected power inventory response".into()).into());
        };
        let asleep = sleeping.values().filter(|state| is_parked(**state)).count();
        let in_storage = sleeping.iter().filter(|(id, state)| {
            is_parked(**state) && away.get(id) == Some(&pp_vmm::AwayStage::Removed)
        });
        Ok(pp_api::power::PowerCapacity {
            active: machines.len() + sleeping.len() - asleep,
            asleep,
            wake_reserve: asleep.min(wake_reserve_slots.unwrap_or_default() as usize),
            in_storage: in_storage.count(),
        })
    }

    pub(crate) fn wake_for_request(
        &self,
        id: Uuid,
        generation: u64,
    ) -> Result<RequestWoke, RuntimeError> {
        // Only a hosted sandbox may start from disk without being asked.
        let allow_memory_loss = self.read_store()?.sandbox_is_hosted(id)?;
        let _waking = allow_memory_loss
            .then(|| self.take_storage_room(id))
            .transpose()?;
        let memory_restored = match self.call_live_vm(NodeRequest::Wake {
            id,
            allow_memory_loss,
            management: false,
            generation: (generation > 1).then_some(generation),
        }) {
            Ok(NodeReply::Woke(memory_restored)) => memory_restored,
            Ok(NodeReply::HostCapacity { .. })
            | Err(RuntimeError::Driver(VmmError::HostCapacity { .. })) => {
                return Err(RuntimeError::WakeCapacity);
            }
            Ok(_) => return Err(VmmError::Driver("unexpected wake response".into()).into()),
            Err(error) => return Err(error),
        };
        self.idle_sleep_woke(id);
        let power = self.power(id)?;
        Ok(RequestWoke {
            boot: power.boot,
            cold_boot: power.wake_reason.is_some(),
            memory_restored,
        })
    }

    pub(crate) fn activity(
        &self,
        id: Uuid,
    ) -> Result<pp_api::power::SandboxActivity, RuntimeError> {
        self.power_target(id, false)?;
        match self.call_live_vm(NodeRequest::Activity { id })? {
            NodeReply::Activity(activity) => Ok(activity),
            _ => Err(VmmError::Driver("unexpected activity response".into()).into()),
        }
    }

    pub(crate) fn set_state(&self, id: Uuid, state: SandboxState) -> Result<Sandbox, RuntimeError> {
        self.storage.require_available()?;
        let lock = self.sandbox_lock(id, "set_state")?;
        let deadline = Instant::now() + idle_sleep::WAIT_FOR_IDLE_SLEEP;
        let _sandbox_lock = if self.idle_sleep.enabled() {
            idle_sleep::lock_sleep_operation(&lock, deadline)?
        } else {
            match lock.try_lock() {
                Ok(lock) => lock,
                Err(std::sync::TryLockError::WouldBlock) => {
                    return Err(RuntimeError::Conflict("sandbox is changing state"));
                }
                Err(std::sync::TryLockError::Poisoned(_)) => return Err(RuntimeError::Poisoned),
            }
        };
        let mut sandbox = self.get(id)?;
        ensure_unprotected(&sandbox)?;
        if self.read_store()?.sandbox_is_hosted(id)? {
            return Err(RuntimeError::NotFound("sandbox not found"));
        }
        self.ensure_current_node(&sandbox)?;
        if sandbox.state == SandboxState::Dead {
            return Err(RuntimeError::SandboxDead);
        }
        if sandbox.state == state {
            return Ok(sandbox);
        }

        self.storage.require_available()?;
        self.wait_for_idle_sleep(id, deadline)?;
        if state == SandboxState::Paused
            && self.idle_sleep.enabled()
            && (self.idle_may_need_wake(id) || self.sleep_enabled())
            && self.power(id)?.power != pp_api::power::SleepState::Awake
        {
            loop {
                match self.wake_locked(sandbox.clone(), false, false, Some(deadline)) {
                    Ok(_) => break,
                    Err(RuntimeError::Driver(VmmError::SleepBusy) | RuntimeError::WakeCapacity) => {
                        idle_sleep::retry_sleep_before(deadline)?;
                    }
                    Err(error) => return Err(error),
                }
            }
        }
        self.set_vm_state(id, state)?;
        let updated = self
            .store()?
            .update_sandbox_state(id, state)
            .map_err(|error| self.observe_store_error(error.into()));
        match updated {
            Ok(()) => {}
            Err(RuntimeError::Store(StoreError::SandboxMissing(_))) => {
                return Err(RuntimeError::NotFound("sandbox not found"));
            }
            Err(error) => {
                if let Err(rollback) = self.set_vm_state(id, sandbox.state) {
                    tracing::error!(sandbox = %id, %rollback, "sandbox state rollback failed");
                }
                return Err(error);
            }
        }
        sandbox.state = state;
        if state == SandboxState::Paused && self.backup_policy().on_pause {
            self.capture_on_transition(&sandbox);
        }
        Ok(sandbox)
    }

    pub(crate) fn delete(&self, id: Uuid) -> Result<(), RuntimeError> {
        self.delete_once(id).map_err(|error| match error {
            RuntimeError::Driver(VmmError::SleepBusy) => {
                tracing::info!(sandbox = %id, "delete refused for now, the sandbox is busy");
                RuntimeError::DeleteBusy
            }
            error => error,
        })
    }

    fn delete_once(&self, id: Uuid) -> Result<(), RuntimeError> {
        self.storage.require_available()?;
        let lock = self.sandbox_lock(id, "delete")?;
        let deadline = Instant::now() + idle_sleep::WAIT_FOR_IDLE_SLEEP;
        let _guard = if self.idle_sleep.enabled() {
            idle_sleep::lock_sleep_operation(&lock, deadline)?
        } else {
            lock.lock().map_err(|_| RuntimeError::Poisoned)?
        };
        let (sandbox, deleted) = self
            .read_store()?
            .sandbox(id)?
            .ok_or(RuntimeError::NotFound("sandbox not found"))?;
        ensure_unprotected(&sandbox)?;
        if deleted {
            return Ok(());
        }
        self.ensure_current_node(&sandbox)?;
        self.storage.require_available()?;
        if self.has_hosted() {
            self.resolve_hosted_lease(id)?;
        }
        self.quiesce_for_delete(id, deadline)?;
        if sandbox.state != SandboxState::Dead && self.backup_policy().on_stop {
            self.capture_before_stop(&sandbox, deadline, false)?;
        }
        self.backend.delete(id)?;
        match self.store()?.mark_sandbox_deleted(id) {
            Ok(()) | Err(StoreError::SandboxMissing(_)) => Ok(()),
            Err(error) => Err(self.observe_store_error(error.into())),
        }
    }

    pub(crate) fn authorize_guest(
        &self,
        id: Uuid,
        exec: bool,
        admission: Option<Instant>,
    ) -> Result<(), RuntimeError> {
        let lookup = admission.map(|_| Instant::now());
        let sandbox = {
            let waiting = exec.then(|| ExecPhase::begin(id, "api", "reader_lock_wait"));
            let store = self.read_store()?;
            drop(waiting);
            if self.has_hosted() {
                store
                    .standalone_guest_sandbox(id)?
                    .ok_or(RuntimeError::NotFound("sandbox not found"))?
            } else {
                Self::load_sandbox(&store, id)?
            }
        };
        let lookup = lookup.map(|started| started.elapsed());
        ensure_unprotected(&sandbox)?;
        self.ensure_current_node(&sandbox)?;
        if sandbox.state == SandboxState::Dead {
            return Err(RuntimeError::SandboxDead);
        }
        if sandbox.state == SandboxState::Paused {
            return Err(RuntimeError::Conflict("sandbox is paused"));
        }
        if let Some(lookup) = lookup {
            record_exec_phase(id, "exec_lookup", lookup);
        }
        if let Some(started) = admission {
            record_exec_phase(id, "exec_admit", started.elapsed());
        }
        Ok(())
    }

    pub(crate) async fn guest_concurrency_limit(&self, id: Uuid) -> Result<NonZeroUsize, VmmError> {
        match &self.backend {
            Backend::Fake(vmm) => vmm.guest_concurrency_limit(id),
            Backend::Node(node) => node.guest_concurrency_limit(id).await,
        }
    }

    pub(crate) async fn authorized_guest(
        &self,
        id: Uuid,
        request: Request,
        generation: u64,
        queue_deadline_us: u64,
    ) -> Result<Reply, RuntimeError> {
        let result = match &self.backend {
            Backend::Fake(vmm) => vmm
                .guest_async(id, request, queue_deadline_us)
                .await
                .map(NodeReply::Guest),
            Backend::Node(node) => {
                node.call_guest(
                    id,
                    request,
                    (generation > 1).then_some(generation),
                    queue_deadline_us,
                )
                .await
            }
        };
        match result? {
            NodeReply::Guest(Reply::NotFound) => {
                Err(RuntimeError::NotFound("guest file not found"))
            }
            NodeReply::Guest(Reply::Invalid) => {
                Err(RuntimeError::BadRequest("invalid guest operation"))
            }
            NodeReply::Guest(Reply::Failed) => {
                Err(VmmError::Driver("guest operation failed".into()).into())
            }
            NodeReply::Guest(reply) => Ok(reply),
            _ => Err(VmmError::Driver("unexpected node guest response".into()).into()),
        }
    }

    fn ensure_current_node(&self, sandbox: &Sandbox) -> Result<(), RuntimeError> {
        if sandbox.node_id != self.backend.id() {
            return Err(RuntimeError::Conflict(
                "sandbox belongs to a different node",
            ));
        }
        Ok(())
    }

    fn set_vm_state(&self, id: Uuid, state: SandboxState) -> Result<(), RuntimeError> {
        self.call_live_vm(NodeRequest::SetPaused {
            id,
            paused: state == SandboxState::Paused,
        })?;
        Ok(())
    }

    fn call_live_vm(&self, request: NodeRequest) -> Result<NodeReply, RuntimeError> {
        match self.backend.call(request) {
            Err(RuntimeError::Driver(VmmError::NotFound(_))) => Err(RuntimeError::SandboxDead),
            result => result,
        }
    }

    fn start_vm(&self, id: Uuid, profile: &Profile) -> Result<(), RuntimeError> {
        let expires_at_us = match &self.backend {
            Backend::Node(node) => node.create_deadline_us(),
            Backend::Fake(_) => 0,
        };
        match self.start_vm_with_deadline(id, profile, expires_at_us, None)? {
            NodeReply::Ok => Ok(()),
            NodeReply::ImageNotInstalled => Err(RuntimeError::ImageNotInstalled {
                profile: profile.id.clone(),
                image: profile.guest.image_ref.clone(),
            }),
            NodeReply::ImageUnchecked => Err(RuntimeError::ImageUnchecked),
            NodeReply::ImageUnusable => Err(RuntimeError::ImageUnusable),
            _ => Err(VmmError::Driver("unexpected node create response".into()).into()),
        }
    }

    fn start_vm_with_deadline(
        &self,
        id: Uuid,
        profile: &Profile,
        expires_at_us: u64,
        lease_seconds: Option<(u32, u32)>,
    ) -> Result<NodeReply, RuntimeError> {
        let profile = Box::new(profile.clone());
        let reply = self.backend.call(match lease_seconds {
            Some((lease_seconds, maximum_lease_seconds)) => NodeRequest::HostedCreate {
                id,
                profile,
                expires_at_us,
                lease_seconds,
                maximum_lease_seconds,
            },
            None => NodeRequest::Create {
                id,
                profile,
                expires_at_us,
            },
        })?;
        Self::check_host_capacity(reply)
    }

    fn check_host_capacity(reply: NodeReply) -> Result<NodeReply, RuntimeError> {
        match reply {
            NodeReply::HostCapacity {
                limit,
                current,
                resource,
            } => Err(RuntimeError::Capacity(CapacityDetails {
                scope: CapacityScope::Host,
                limit,
                current,
                resource,
            })),
            reply => Ok(reply),
        }
    }

    pub(crate) fn acquire_teardown_fence(
        &self,
        request: TeardownFenceAcquire,
    ) -> Result<TeardownFenceView, RuntimeError> {
        self.storage.require_available()?;
        let now = now_ms()?;
        let lease_ms = u64::from(request.lease_ms);
        let token_id = Uuid::new_v4();
        let token = token_id.as_bytes().to_vec();
        let mut store = self.store()?;
        store.clear_expired_teardown_fence(now)?;
        let (fence, inventory) =
            store.acquire_teardown_fence(&request.operation_id, lease_ms, now, &token)?;
        drop(store);
        self.cancel_idle_sleeps();
        Ok(teardown_fence_view(fence, inventory.items))
    }

    pub(crate) fn renew_teardown_fence(
        &self,
        request: TeardownFenceToken,
    ) -> Result<TeardownFenceView, RuntimeError> {
        self.storage.require_available()?;
        let now = now_ms()?;
        let token = decode_teardown_fence_token(&request.fence_token)?;
        let fence = self
            .store()?
            .renew_teardown_fence(&token, u64::from(request.lease_ms), now)?;
        let inventory = self.read_store()?.teardown_fence_inventory()?;
        Ok(teardown_fence_view(fence, inventory.items))
    }

    pub(crate) fn release_teardown_fence(
        &self,
        request: TeardownFenceToken,
    ) -> Result<(), RuntimeError> {
        self.storage.require_available()?;
        let token = decode_teardown_fence_token(&request.fence_token)?;
        self.store()?.release_teardown_fence(&token)?;
        Ok(())
    }

    pub(crate) fn begin_teardown_destroy(
        &self,
        request: TeardownFenceToken,
    ) -> Result<TeardownFenceView, RuntimeError> {
        self.storage.require_available()?;
        let now = now_ms()?;
        let token = decode_teardown_fence_token(&request.fence_token)?;
        let mut store = self.store()?;
        store.begin_teardown_destroy(&token, now)?;
        let fence = store
            .active_teardown_fence(now)?
            .ok_or(RuntimeError::Conflict("teardown fence is not active"))?;
        let inventory = store.teardown_fence_inventory()?;
        Ok(teardown_fence_view(fence, inventory.items))
    }
}

fn teardown_fence_view(fence: pp_store::TeardownFence, items: Vec<Sandbox>) -> TeardownFenceView {
    let fence_token = Uuid::from_slice(&fence.token)
        .map(|id| id.to_string())
        .unwrap_or_default();
    TeardownFenceView {
        fence_token,
        operation_id: fence.operation_id,
        expires_at_ms: fence.expires_at_ms,
        destroy_started: fence.destroy_started,
        inventory: List { items },
    }
}

fn decode_teardown_fence_token(token: &str) -> Result<Vec<u8>, RuntimeError> {
    Ok(Uuid::parse_str(token)
        .map_err(|_| RuntimeError::BadRequest("invalid teardown fence token"))?
        .as_bytes()
        .to_vec())
}

fn create_replay(previous: ExistingReservation) -> Result<CreateOutcome, RuntimeError> {
    match previous {
        ExistingReservation::Replay(sandbox) => Ok(CreateOutcome::Replay(sandbox)),
        ExistingReservation::Pending(id) => Ok(CreateOutcome::Pending(id)),
        ExistingReservation::KeyConflict => {
            Err(RuntimeError::Conflict("idempotency key already used"))
        }
    }
}

fn should_log_reconciliation_error(
    errors: &mut HashMap<Uuid, Instant>,
    id: Uuid,
    now: Instant,
) -> bool {
    if errors
        .get(&id)
        .is_some_and(|logged| now.duration_since(*logged) < RECONCILE_LOG_INTERVAL)
    {
        return false;
    }
    errors.insert(id, now);
    true
}

pub(crate) fn now_ms() -> Result<u64, RuntimeError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| RuntimeError::Clock)?
        .as_millis()
        .try_into()
        .map_err(|_| RuntimeError::Clock)
}

fn ensure_unprotected(sandbox: &Sandbox) -> Result<(), RuntimeError> {
    if sandbox.labels.contains_key(PROTECTED_LABEL) {
        return Err(RuntimeError::Conflict("sandbox is protected by ppr.ignore"));
    }
    Ok(())
}

struct RequestedSleep<'a> {
    requests: &'a Mutex<HashSet<Uuid>>,
    id: Uuid,
}

impl<'a> RequestedSleep<'a> {
    fn begin(requests: &'a Mutex<HashSet<Uuid>>, id: Uuid) -> Result<Self, VmmError> {
        if lock_requests(requests).insert(id) {
            Ok(Self { requests, id })
        } else {
            Err(VmmError::SleepBusy)
        }
    }
}

impl Drop for RequestedSleep<'_> {
    fn drop(&mut self) {
        lock_requests(self.requests).remove(&self.id);
    }
}

fn lock_requests(requests: &Mutex<HashSet<Uuid>>) -> std::sync::MutexGuard<'_, HashSet<Uuid>> {
    requests
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staging_completion_and_disconnect_choose_one_owner_for_cleanup() {
        let id = Uuid::new_v4();
        let before = CreateCancellation::default();
        assert_eq!(before.cancel(), None);
        assert!(before.register(id).is_err());

        let during = CreateCancellation::default();
        during.register(id).unwrap();
        assert_eq!(during.cancel(), Some(id));
        assert!(during.complete_staging().is_err());
        assert_eq!(during.cancel(), None);

        let after = CreateCancellation::default();
        after.register(id).unwrap();
        after.complete_staging().unwrap();
        assert_eq!(after.cancel(), None);
        assert!(after.check().is_ok());
    }

    #[test]
    fn recovery_cannot_clear_a_concurrent_storage_failure() {
        let storage = StorageHealth::default();
        let fail = || storage.observe(StoreError::from(std::io::Error::other("I/O fault")).into());
        assert!(matches!(fail(), RuntimeError::StorageUnavailable));
        let earlier = storage.generation();
        assert!(matches!(fail(), RuntimeError::StorageUnavailable));
        storage.recover(earlier);
        assert!(storage.require_available().is_err());
        storage.recover(storage.generation());
        assert!(storage.require_available().is_ok());
    }

    #[test]
    fn reconciliation_throttles_repeated_errors_independently_per_id() {
        let mut errors = HashMap::new();
        let first = Uuid::new_v4();
        let second = Uuid::new_v4();
        let started = Instant::now();
        let next_sweep = started + Duration::from_secs(5);
        assert!(should_log_reconciliation_error(&mut errors, first, started));
        assert!(!should_log_reconciliation_error(
            &mut errors,
            first,
            next_sweep
        ));
        assert!(should_log_reconciliation_error(
            &mut errors,
            second,
            next_sweep
        ));
        let next_interval = started + RECONCILE_LOG_INTERVAL;
        assert!(should_log_reconciliation_error(
            &mut errors,
            first,
            next_interval
        ));
        assert!(!should_log_reconciliation_error(
            &mut errors,
            second,
            next_interval
        ));
    }
    use crate::{AppState, guest_slots::GuestSlots};
    use std::time::Duration;
    use tokio::sync::Semaphore;

    #[test]
    fn guest_lookup_can_run_while_a_create_holds_the_writer() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = Runtime::new(
            Store::open(&dir.path().join("runtime.sqlite3"), "test").unwrap(),
            &pp_profile::built_in_profiles().unwrap(),
            None,
            NonZeroU32::new(2).unwrap(),
        )
        .unwrap();
        let started = Instant::now();
        let CreateOutcome::Ready(sandbox, _) = runtime
            .create(
                &CreateSandbox {
                    profile_id: "agent".into(),
                    labels: Default::default(),
                    on_wake: None,
                },
                None,
                started,
                started,
            )
            .unwrap()
        else {
            panic!("create did not finish");
        };

        std::thread::scope(|scope| {
            let writer = runtime.store().unwrap();
            let (finished, result) = std::sync::mpsc::channel();
            let runtime = &runtime;
            scope.spawn(move || {
                let reply = runtime.authorize_guest(sandbox.id, false, None);
                let _ = finished.send(reply);
            });
            let reply = result.recv_timeout(Duration::from_secs(2));
            drop(writer);
            reply.unwrap().unwrap();
        });
    }

    #[test]
    fn crash_preserves_committed_pending_and_ready_reservations() {
        const CHILD_DB: &str = "PP_TEST_CRASH_RESERVATIONS_DB";
        let profiles = pp_profile::built_in_profiles().unwrap();
        let limit = NonZeroU32::new(2).unwrap();
        let request = CreateSandbox {
            profile_id: "agent".into(),
            labels: Default::default(),
            on_wake: None,
        };
        let open = |path: &std::path::Path| Store::open(path, "crash").unwrap();

        if let Some(path) = std::env::var_os(CHILD_DB) {
            let runtime = Runtime::new(open(path.as_ref()), &profiles, None, limit).unwrap();
            let started = Instant::now();
            assert!(matches!(
                runtime
                    .create(&request, Some("ready"), started, started)
                    .unwrap(),
                CreateOutcome::Ready(..)
            ));
            let pending = Sandbox {
                id: Uuid::new_v4(),
                template_id: "agent".into(),
                profile_id: "agent".into(),
                node_id: FAKE_NODE.into(),
                state: SandboxState::Running,
                labels: Default::default(),
                created_at_ms: now_ms().unwrap(),
            };
            assert!(matches!(
                runtime
                    .reservation_writer
                    .write(Write::Reserve {
                        request: Box::new(PreparedReservation::new(&pending).unwrap()),
                        key: Some("pending".into()),
                        max_per_node: 2,
                        max_sandboxes: 2,
                    })
                    .unwrap()
                    .result,
                ReservationWriteResult::Reserve(Reservation::New)
            ));
            // Leave WAL recovery to the next process. Dropping Runtime would
            // join the writer and close SQLite cleanly.
            std::process::exit(0);
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.sqlite3");
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "runtime::tests::crash_preserves_committed_pending_and_ready_reservations",
            ])
            .env(CHILD_DB, &path)
            .status()
            .unwrap();
        assert!(status.success());
        let mut store = open(&path);
        let ready = store.sandboxes().unwrap().pop().unwrap();
        let pending = store.pending_sandboxes().unwrap().pop().unwrap();
        let replacement = Sandbox {
            id: Uuid::new_v4(),
            ..pending.clone()
        };
        assert!(
            matches!(store.reserve_sandbox(&PreparedReservation::new(&replacement).unwrap(), None, 2, 2),
            Err(StoreError::Capacity(details)) if details.current == 2)
        );
        let runtime = Runtime::new(store, &profiles, None, limit).unwrap();
        assert!(runtime.reservation_result(pending.id).unwrap().is_none());
        let started = Instant::now();
        assert!(matches!(
            runtime.create(&request, Some("ready"), started, started).unwrap(),
            CreateOutcome::Replay(replay) if replay == ready
        ));
        assert!(matches!(
            runtime.create(&request, Some("pending"), started, started).unwrap(),
            CreateOutcome::Ready(sandbox, _) if sandbox.id != pending.id
        ));
    }

    #[tokio::test]
    async fn burst_waiters_keep_order_and_leave_a_worker_for_delete() {
        use axum::{
            body::Body,
            http::{Request, StatusCode, header},
            response::IntoResponse,
        };
        use tower::ServiceExt;

        let state = AppState {
            runtime: Arc::new(
                Runtime::new(
                    Store::in_memory("test").unwrap(),
                    &pp_profile::built_in_profiles().unwrap(),
                    None,
                    NonZeroU32::new(4).unwrap(),
                )
                .unwrap(),
            ),
            guests: Arc::new(GuestSlots::new("api")),
            mutations: Arc::new(Semaphore::new(1)),
            deletes: Arc::new(Semaphore::new(1)),
            backup_workers: Arc::new(Semaphore::new(1)),
            restore_worker: Arc::new(Semaphore::new(1)),
            create_queue: Arc::new(Semaphore::new(2)),
            create_queue_limit: 2,
        };
        let started = Instant::now();
        let existing = state
            .runtime
            .create(
                &CreateSandbox {
                    profile_id: "agent".into(),
                    labels: Default::default(),
                    on_wake: None,
                },
                None,
                started,
                started,
            )
            .unwrap();
        let CreateOutcome::Ready(existing, lease) = existing else {
            panic!("expected an existing sandbox")
        };
        drop(lease);
        state.runtime.publish_sandbox(existing.id).unwrap();
        let worker = state.mutations.acquire().await.unwrap();
        let app = crate::v0_router(
            state.clone(),
            crate::RuntimeToken::new("test-token").unwrap(),
        );
        let create = || {
            Request::post("/v0/sandboxes")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, "Bearer test-token")
                .body(Body::from(r#"{"profile_id":"agent"}"#))
                .unwrap()
        };
        let first = app.clone().oneshot(create());
        let second = app.clone().oneshot(create());
        tokio::pin!(first, second);
        std::future::poll_fn(|cx| {
            assert!(first.as_mut().poll(cx).is_pending());
            assert!(second.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        let response = app.clone().oneshot(create()).await.unwrap();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.headers()[header::RETRY_AFTER], "2");
        let delete = Request::delete(format!("/v0/sandboxes/{}", existing.id))
            .header(header::AUTHORIZATION, "Bearer test-token")
            .body(Body::empty())
            .unwrap();
        let response = tokio::time::timeout(Duration::from_secs(2), app.oneshot(delete))
            .await
            .expect("delete waited behind a create burst")
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let expiry = state
            .create_worker(Instant::now())
            .await
            .err()
            .unwrap()
            .into_response();
        assert_eq!(expiry.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(expiry.headers()[header::RETRY_AFTER], "2");
        drop(worker);
        // Leave the first HTTP future unpolled while the released worker is
        // assigned. The second client must still wait for the earlier claim.
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut second)
                .await
                .is_err()
        );
        assert_eq!(first.await.unwrap().status(), StatusCode::CREATED);
        assert_eq!(second.await.unwrap().status(), StatusCode::CREATED);
        assert_eq!(state.create_queue.available_permits(), 2);
    }

    #[tokio::test]
    async fn late_create_cannot_skip_the_backlog_with_a_free_worker() {
        use axum::{http::StatusCode, response::IntoResponse};

        let state = crate::runtime_state(
            Store::in_memory("test").unwrap(),
            &pp_profile::built_in_profiles().unwrap(),
            None,
            NonZeroU32::MIN,
        )
        .unwrap();
        let running = state
            .mutations
            .acquire_many(crate::CREATE_WORKERS)
            .await
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let waiting = state.create_worker(deadline);
        tokio::pin!(waiting);
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(waiting.as_mut().poll(cx)))
                .await
                .is_pending()
        );
        state.mutations.add_permits(2);
        // One permit has been assigned to the waiter, which still holds the
        // backlog ticket until it observes the assignment. A second is free.
        assert_eq!(state.mutations.available_permits(), 1);
        let late = state
            .create_worker(deadline)
            .await
            .err()
            .unwrap()
            .into_response();
        assert_eq!(late.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(waiting.await.is_ok());
        assert!(state.create_worker(deadline).await.is_ok());
        drop(running);
    }

    #[tokio::test]
    async fn pending_duplicate_replays_the_result_without_holding_a_lifecycle_worker() {
        let runtime = Arc::new(
            Runtime::new(
                Store::in_memory("test").unwrap(),
                &pp_profile::built_in_profiles().unwrap(),
                None,
                NonZeroU32::new(2).unwrap(),
            )
            .unwrap(),
        );
        let original = Sandbox {
            id: Uuid::new_v4(),
            profile_id: "agent".into(),
            template_id: "agent".into(),
            node_id: FAKE_NODE.into(),
            state: SandboxState::Running,
            labels: Default::default(),
            created_at_ms: now_ms().unwrap(),
        };
        assert!(matches!(
            runtime
                .store()
                .unwrap()
                .reserve_sandbox(
                    &PreparedReservation::new(&original).unwrap(),
                    Some("claim"),
                    2,
                    2
                )
                .unwrap(),
            Reservation::New
        ));
        let state = AppState {
            runtime: Arc::clone(&runtime),
            guests: Arc::new(GuestSlots::new("api")),
            mutations: Arc::new(Semaphore::new(1)),
            deletes: Arc::new(Semaphore::new(1)),
            backup_workers: Arc::new(Semaphore::new(1)),
            restore_worker: Arc::new(Semaphore::new(1)),
            create_queue: Arc::new(Semaphore::new(2)),
            create_queue_limit: 2,
        };
        let request = CreateSandbox {
            profile_id: original.profile_id.clone(),
            labels: Default::default(),
            on_wake: None,
        };
        let duplicate = state.clone().create(request.clone(), Some("claim".into()));
        tokio::pin!(duplicate);
        tokio::time::timeout(Duration::from_secs(2), async {
            tokio::select! {
                biased;
                _ = &mut duplicate => panic!("duplicate completed before the reservation"),
                permit = state.mutations.acquire() => drop(permit.unwrap()),
            }
        })
        .await
        .expect("duplicate released the lifecycle worker");
        let Ok(unrelated) = state.create(request, Some("different".into())).await else {
            panic!("the unrelated reservation failed");
        };
        let CreateOutcome::Ready(unrelated, _) = unrelated else {
            panic!("the unrelated reservation did not launch");
        };
        assert_ne!(unrelated.id, original.id);
        runtime.finish_reservation(original.id).unwrap();
        let Ok(replayed) = duplicate.await else {
            panic!("the duplicate did not replay the completed reservation");
        };
        assert!(matches!(replayed, CreateOutcome::Replay(sandbox) if sandbox == original));
    }
}
