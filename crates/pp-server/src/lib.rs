//! Axum implementation of the Paperplanes runtime API v0.

mod auth;
mod backup;
mod guest_slots;
mod hosted;
pub use hosted::{
    DataTrust, HostedDataCredentials, HostedLifecycle, HostedManagementCredentials, HostedOptions,
    HostedRouters, hosted_lifecycle, hosted_routers, hosted_routers_with_elastic,
};
pub use runtime::elastic::ElasticSwitch;
pub use runtime::hosted::{HostedEnrollment, HostedProfile};
mod http_error;
mod http_timing;
mod node;
mod reservation_writer;
mod runtime;

pub use auth::{InvalidToken, RuntimeToken};
pub use backup::{
    BackupService, CleanupPolicy, CleanupPreview, CleanupResult, CleanupStatus, CleanupStopReason,
    CleanupTiming, GiveUp, SLEEP_STORAGE_VERSION, apply_backup_garbage, clear_backup_registration,
    clear_local_backup_registration, mark_standalone_backup_deleted, preview_backup_garbage,
    unmark_standalone_backup_deleted,
};
pub use http_timing::serve_api;
pub use node::{
    NodeClient, degraded_upgrade_node_router, node_router, node_router_shared,
    node_router_with_backup,
};
pub use runtime::RuntimeError;

use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{
        DefaultBodyLimit, FromRequestParts, Path, Query, State,
        rejection::{JsonRejection, QueryRejection},
    },
    http::{HeaderMap, Method, StatusCode, header, request::Parts},
    middleware,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use guest_slots::{GuestClass, GuestPermit, GuestSlots};
use http_error::HttpError;
use http_timing::RequestTiming;
use pp_api::{
    BackupError, CreateAndExecRequest, CreateAndExecResult, CreateSandbox, ErrorCode, ExecRequest,
    ExecResult, Health, HealthStatus, InitialExec, List, Node, ProfileInfo, RecoveryErrorClass,
    RecoveryHealth, Sandbox, SandboxState, StateSnapshot, StateSnapshots, TeardownFenceAcquire,
    TeardownFenceToken, TeardownFenceView, Template,
};
use pp_guest::{FileData, MAX_FILE_BYTES, Reply, Request as GuestRequest};
use pp_profile::Profile;
use pp_store::Store;
use pp_vmm::record_exec_phase;
use runtime::{CreateCancellation, CreateOutcome, Runtime};
use serde::{Deserialize, de::DeserializeOwned};
use std::{
    num::NonZeroU32,
    path::{Path as FsPath, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use uuid::Uuid;

const CREATE_QUEUE_WAIT: Duration = Duration::from_secs(15);
const CREATE_WORKERS: u32 = 128;
const DELETE_WORKERS: usize = 16;
const MAX_QUEUED_CREATES: u32 = 4096;

#[derive(Clone)]
struct AppState {
    runtime: Arc<Runtime>,
    guests: Arc<GuestSlots>,
    mutations: Arc<Semaphore>,
    deletes: Arc<Semaphore>,
    backup_workers: Arc<Semaphore>,
    restore_worker: Arc<Semaphore>,
    create_queue: Arc<Semaphore>,
    create_queue_limit: usize,
}

struct CancelCreateOnDrop {
    runtime: Arc<Runtime>,
    signal: Option<Arc<CreateCancellation>>,
}

struct CreateQueueWait(Option<Instant>);

impl Drop for CreateQueueWait {
    fn drop(&mut self) {
        if let Some(started) = self.0 {
            tracing::info!(target: "pp_create", create_queue_cancelled = true,
                create_queue_wait_ms = started.elapsed().as_millis() as u64);
        }
    }
}

impl Drop for CancelCreateOnDrop {
    fn drop(&mut self) {
        if let Some(id) = self.signal.as_ref().and_then(|signal| signal.cancel()) {
            let runtime = Arc::clone(&self.runtime);
            tokio::task::spawn_blocking(move || runtime.cancel_node_create(id));
        }
    }
}

impl AppState {
    async fn run<T: Send + 'static>(
        self,
        operation: impl FnOnce(&Runtime) -> Result<T, RuntimeError> + Send + 'static,
    ) -> Result<T, HttpError> {
        self.run_runtime(operation).await.map_err(Into::into)
    }

    async fn run_runtime<T: Send + 'static>(
        self,
        operation: impl FnOnce(&Runtime) -> Result<T, RuntimeError> + Send + 'static,
    ) -> Result<T, RuntimeError> {
        tokio::task::spawn_blocking(move || {
            operation(&self.runtime).map_err(|error| self.runtime.observe_store_error(error))
        })
        .await
        .map_err(|error| pp_vmm::VmmError::Driver(error.to_string()))?
    }

    async fn admit_guest(
        &self,
        id: Uuid,
        request: &GuestRequest,
        authorize: impl Future<Output = Result<(), RuntimeError>>,
    ) -> Result<GuestPermit, RuntimeError> {
        self.guests
            .acquire_from_metadata(
                id,
                GuestClass::for_request(request),
                authorize,
                self.runtime.guest_concurrency_limit(id),
            )
            .await
    }

    async fn guest(self, id: Uuid, request: GuestRequest) -> Result<Reply, HttpError> {
        let activity = self.runtime.track_idle_request(id, false);
        let result = async {
            if activity
                .as_ref()
                .is_some_and(|activity| activity.needs_wake_check())
            {
                let until = tokio::time::Instant::now() + Duration::from_secs(30);
                loop {
                    let wake = self
                        .clone()
                        .run_runtime(move |runtime| runtime.wake_standalone_idle(id));
                    match tokio::time::timeout_at(until, wake).await {
                        Ok(Err(RuntimeError::Driver(pp_vmm::VmmError::SleepBusy))) => {
                            tokio::time::sleep(Duration::from_millis(150)).await;
                        }
                        Ok(result) => break result?,
                        Err(_) => return Err(pp_vmm::VmmError::GuestQueueTimeout.into()),
                    }
                }
            }
            let exec = matches!(&request, GuestRequest::Exec { .. });
            let admission = exec.then(Instant::now);
            let authorize = self
                .clone()
                .run_runtime(move |runtime| runtime.authorize_guest(id, exec, None));
            let permit = self.admit_guest(id, &request, authorize).await?;
            let queued = admission.map(|_| Instant::now());
            let mut permit = self
                .clone()
                .run_runtime(move |runtime| {
                    if let Some((started, queued)) = admission.zip(queued) {
                        record_exec_phase(id, "exec_guest_slot", queued.duration_since(started));
                        record_exec_phase(id, "exec_worker_wait", queued.elapsed());
                    }
                    runtime.authorize_guest(id, exec, admission)?;
                    Ok(permit)
                })
                .await?;
            permit.dispatch()?;
            self.runtime
                .authorized_guest(id, request, 1, permit.deadline_us)
                .await
        }
        .await;
        match result {
            Err(RuntimeError::Driver(pp_vmm::VmmError::NotFound(_))) => {
                self.run(move |runtime| runtime.mark_sandbox_dead(id))
                    .await?;
                Err(RuntimeError::SandboxDead.into())
            }
            result => result.map_err(Into::into),
        }
    }

    async fn mutate<T: Send + 'static>(
        self,
        operation: impl FnOnce(&Runtime) -> Result<T, RuntimeError> + Send + 'static,
    ) -> Result<T, HttpError> {
        // Pause and resume share the lifecycle workers used by creates.
        let permit = Arc::clone(&self.mutations)
            .try_acquire_owned()
            .map_err(|_| HttpError::lifecycle_busy())?;
        self.run(move |runtime| {
            let _permit = permit;
            operation(runtime)
        })
        .await
    }

    async fn delete<T: Send + 'static>(
        self,
        operation: impl FnOnce(&Runtime) -> Result<T, RuntimeError> + Send + 'static,
    ) -> Result<T, HttpError> {
        let permit = Arc::clone(&self.deletes)
            .try_acquire_owned()
            .map_err(|_| HttpError::lifecycle_busy())?;
        self.run(move |runtime| {
            let _permit = permit;
            operation(runtime)
        })
        .await
    }

    async fn create(
        self,
        request: CreateSandbox,
        key: Option<String>,
    ) -> Result<CreateOutcome, HttpError> {
        self.create_from(request, key, None).await
    }

    async fn create_from(
        self,
        request: CreateSandbox,
        key: Option<String>,
        snapshot: Option<Uuid>,
    ) -> Result<CreateOutcome, HttpError> {
        let started = Instant::now();
        let deadline = started + CREATE_QUEUE_WAIT;
        let request = Arc::new(request);
        // Subscribe before claiming so a fast completion cannot be missed.
        let mut events = self.runtime.reservation_events();
        loop {
            let attempt = Arc::clone(&request);
            let attempt_key = key.clone();
            let mutation_started = Instant::now();
            let permit = if snapshot.is_some() {
                Arc::clone(&self.restore_worker)
                    .try_acquire_owned()
                    .map_err(|_| RuntimeError::Backup(BackupError::Busy))?
            } else {
                self.create_worker(deadline).await?
            };
            let signal = Arc::new(CreateCancellation::default());
            let mut cancel = CancelCreateOnDrop {
                runtime: Arc::clone(&self.runtime),
                signal: Some(Arc::clone(&signal)),
            };
            let outcome = self
                .clone()
                .run(move |runtime| {
                    let _permit = permit;
                    if let Some(snapshot) = snapshot {
                        runtime.create_with_source(
                            &attempt,
                            None,
                            started,
                            mutation_started,
                            &signal,
                            Some(snapshot),
                        )
                    } else {
                        runtime.create_with_cancellation(
                            &attempt,
                            attempt_key.as_deref(),
                            started,
                            mutation_started,
                            &signal,
                        )
                    }
                })
                .await;
            cancel.signal = None;
            let outcome = outcome?;
            match outcome {
                CreateOutcome::Ready(..) | CreateOutcome::Replay(_) => return Ok(outcome),
                CreateOutcome::Pending(id) => {
                    if let Some(sandbox) =
                        self.wait_for_reservation(id, &mut events, deadline).await?
                    {
                        return Ok(CreateOutcome::Replay(sandbox));
                    }
                    // A failed create released its claim. Reserve again atomically.
                }
            }
        }
    }

    async fn backup<T: Send + 'static>(
        self,
        operation: impl FnOnce(&Runtime) -> Result<T, RuntimeError> + Send + 'static,
    ) -> Result<T, HttpError> {
        let permit = Arc::clone(&self.backup_workers)
            .try_acquire_owned()
            .map_err(|_| RuntimeError::Backup(BackupError::Busy))?;
        self.run(move |runtime| {
            let _permit = permit;
            operation(runtime)
        })
        .await
    }

    async fn create_worker(&self, deadline: Instant) -> Result<OwnedSemaphorePermit, HttpError> {
        if Instant::now() >= deadline {
            tracing::info!(target: "pp_create", create_queue_rejected = true, reason = "timeout");
            return Err(HttpError::create_queue_timeout());
        }
        let queued = self.create_queue.try_acquire().map_err(|_| {
            tracing::info!(target: "pp_create", create_queue_rejected = true, reason = "full");
            HttpError::create_queue_full()
        })?;
        // Even when a worker is free, take the same FIFO acquisition path as
        // existing waiters. A late request cannot skip the backlog limit.
        let backlog_admitted = Instant::now();
        let mut wait = CreateQueueWait(Some(backlog_admitted));
        let worker_requested = Instant::now();
        let result =
            tokio::time::timeout_at(deadline.into(), Arc::clone(&self.mutations).acquire_owned())
                .await;
        let worker_wait = worker_requested.elapsed();
        wait.0 = None;
        drop(queued);
        let backlog_hold = backlog_admitted.elapsed();
        match result {
            Ok(Ok(permit)) if Instant::now() < deadline => {
                self.record_create_worker(backlog_hold, worker_wait);
                Ok(permit)
            }
            _ => {
                tracing::info!(target: "pp_create", create_queue_rejected = true, reason = "timeout",
                    create_queue_wait_ms = backlog_hold.as_millis() as u64,
                    create_worker_acquire_ms = worker_wait.as_millis() as u64);
                Err(HttpError::create_queue_timeout())
            }
        }
    }

    fn record_create_worker(&self, backlog_hold: Duration, worker_wait: Duration) {
        tracing::info!(target: "pp_create",
            create_queue_wait_ms = backlog_hold.as_millis() as u64,
            create_worker_acquire_ms = worker_wait.as_millis() as u64,
            create_workers_in_use = (CREATE_WORKERS as usize).saturating_sub(self.mutations.available_permits()),
            create_queue_permits_in_use = self.create_queue_limit.saturating_sub(self.create_queue.available_permits()));
    }

    async fn wait_for_reservation(
        &self,
        id: Uuid,
        events: &mut tokio::sync::watch::Receiver<()>,
        deadline: Instant,
    ) -> Result<Option<Sandbox>, HttpError> {
        tokio::time::timeout_at(deadline.into(), async {
            loop {
                match self
                    .clone()
                    .run(move |runtime| runtime.reservation_result(id))
                    .await?
                {
                    Some(CreateOutcome::Ready(sandbox, _) | CreateOutcome::Replay(sandbox)) => {
                        return Ok(Some(sandbox));
                    }
                    None => return Ok(None),
                    Some(CreateOutcome::Pending(_)) => {
                        events.changed().await.map_err(HttpError::internal)?;
                    }
                }
            }
        })
        .await
        .map_err(|_| HttpError::create_queue_timeout())?
    }
}

struct ApiPath<T>(T);

impl<S: Send + Sync, T: DeserializeOwned + Send> FromRequestParts<S> for ApiPath<T> {
    type Rejection = HttpError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        Path::from_request_parts(parts, state)
            .await
            .map(|Path(value)| Self(value))
            .map_err(|_| HttpError::bad_request("invalid resource ID"))
    }
}

pub fn health_router() -> Router {
    Router::new()
        .route("/healthz", get(health))
        .route("/v0/healthz", get(health))
        .method_not_allowed_fallback(method_not_allowed)
        .fallback(not_found)
}

pub fn runtime_router(
    store: Store,
    token: RuntimeToken,
    profiles: &[Profile],
) -> Result<Router, RuntimeError> {
    server_router(store, token, profiles, None, NonZeroU32::MAX)
}

pub fn server_router(
    store: Store,
    token: RuntimeToken,
    profiles: &[Profile],
    node: Option<NodeClient>,
    max_sandboxes: NonZeroU32,
) -> Result<Router, RuntimeError> {
    let state = runtime_state(store, profiles, node, max_sandboxes)?;
    Ok(v0_router(state, token))
}

/// Keep the stock HTTP API fenced while the installer verifies an upgrade.
pub fn server_router_with_upgrade_gate(
    store: Store,
    token: RuntimeToken,
    profiles: &[Profile],
    node: Option<NodeClient>,
    max_sandboxes: NonZeroU32,
    gate: PathBuf,
) -> Result<Router, RuntimeError> {
    let gate = Arc::new(gate);
    let state = runtime_state_with_gate(store, profiles, node, max_sandboxes, Some(gate.clone()))?;
    Ok(v0_router(state, token).layer(middleware::from_fn(
        move |request: axum::extract::Request, next: middleware::Next| {
            let gate = gate.clone();
            async move {
                let path = request.uri().path();
                let health = matches!(path, "/healthz" | "/v0/healthz");
                let degraded = upgrade_recovery_degraded(gate.parent().unwrap_or(FsPath::new(".")));
                if health && degraded {
                    return (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(Health {
                            status: HealthStatus::UpgradeRecoveryDegraded,
                            recovery: Some(RecoveryHealth { degraded: true, ..Default::default() }),
                        }),
                    ).into_response();
                }
                if !health && upgrade_marker_present(&gate) {
                    return HttpError::new(
                        StatusCode::SERVICE_UNAVAILABLE,
                        ErrorCode::TeardownDraining,
                        "runtime upgrade in progress",
                    )
                    .into_response();
                }
                if degraded {
                    let catalog = matches!(*request.method(), Method::GET | Method::HEAD)
                        && (path == "/v0/sandboxes"
                            || path.strip_prefix("/v0/sandboxes/")
                                .is_some_and(|id| Uuid::parse_str(id).is_ok()));
                    if !catalog {
                        return HttpError::new(
                            StatusCode::SERVICE_UNAVAILABLE,
                            ErrorCode::TeardownDraining,
                            "upgrade rollback could not reattach sandboxes; the catalog is read-only",
                        ).into_response();
                    }
                    let mut response = next.run(request).await;
                    response.headers_mut().insert(
                        "x-paperplanes-upgrade-recovery",
                        header::HeaderValue::from_static("degraded"),
                    );
                    return response;
                }
                next.run(request).await
            }
        },
    )))
}

fn upgrade_marker_present(path: &FsPath) -> bool {
    !matches!(std::fs::symlink_metadata(path), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
}

pub fn upgrade_recovery_degraded(database_dir: &FsPath) -> bool {
    upgrade_marker_present(&database_dir.join(".paperplanes-upgrade-degraded"))
}

fn upgrade_paused(gate: Option<&FsPath>) -> bool {
    gate.is_some_and(|path| {
        upgrade_marker_present(path)
            || upgrade_recovery_degraded(path.parent().unwrap_or(FsPath::new(".")))
    })
}

fn runtime_state(
    store: Store,
    profiles: &[Profile],
    node: Option<NodeClient>,
    max_sandboxes: NonZeroU32,
) -> Result<AppState, RuntimeError> {
    runtime_state_with_gate(store, profiles, node, max_sandboxes, None)
}

fn runtime_state_with_gate(
    store: Store,
    profiles: &[Profile],
    node: Option<NodeClient>,
    max_sandboxes: NonZeroU32,
    gate: Option<Arc<PathBuf>>,
) -> Result<AppState, RuntimeError> {
    let state = new_runtime_state(store, profiles, node, max_sandboxes)?;
    start_runtime_maintenance(&state, gate);
    Ok(state)
}

fn new_runtime_state(
    store: Store,
    profiles: &[Profile],
    node: Option<NodeClient>,
    max_sandboxes: NonZeroU32,
) -> Result<AppState, RuntimeError> {
    let create_queue_limit = max_sandboxes.get().min(MAX_QUEUED_CREATES) as usize;
    Ok(AppState {
        runtime: Arc::new(Runtime::new(store, profiles, node, max_sandboxes)?),
        guests: Arc::new(GuestSlots::new("api")),
        mutations: Arc::new(Semaphore::new(CREATE_WORKERS as usize)),
        deletes: Arc::new(Semaphore::new(DELETE_WORKERS)),
        backup_workers: Arc::new(Semaphore::new(4)),
        restore_worker: Arc::new(Semaphore::new(1)),
        create_queue: Arc::new(Semaphore::new(create_queue_limit)),
        create_queue_limit,
    })
}

fn start_runtime_maintenance(state: &AppState, gate: Option<Arc<PathBuf>>) {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        state.runtime.idle_sleep_scheduler(gate.clone());
        let backup_runtime = Arc::downgrade(&state.runtime);
        let backup_gate = gate.clone();
        handle.spawn(async move {
            let mut ticks = tokio::time::interval(Duration::from_secs(5));
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticks.tick().await;
                let Some(runtime) = backup_runtime.upgrade() else {
                    break;
                };
                // Without a schedule, only sleeping disks need retries.
                let policy = runtime.backup_policy();
                let backups = policy.schedule_seconds.is_some() || policy.retention_days.is_some();
                if !upgrade_paused(backup_gate.as_deref().map(PathBuf::as_path)) {
                    let _ = tokio::task::spawn_blocking(move || {
                        let backup = backups.then(|| {
                            runtime
                                .tick_backup()
                                .inspect_err(|error| tracing::warn!(%error, "backup check failed"))
                        });
                        let copies = runtime.tick_sleep_copies().inspect_err(
                            |error| tracing::warn!(%error, "sleeping sandboxes not checked"),
                        );
                        for result in backup.into_iter().chain([copies]) {
                            let _ = result.map_err(|error| runtime.observe_store_error(error));
                        }
                    })
                    .await;
                }
            }
        });
        let retirement_runtime = Arc::downgrade(&state.runtime);
        let retirement_gate = gate.clone();
        handle.spawn(async move {
            let mut ticks = tokio::time::interval(Duration::from_secs(5));
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticks.tick().await;
                let Some(runtime) = retirement_runtime.upgrade() else {
                    break;
                };
                if !upgrade_paused(retirement_gate.as_deref().map(PathBuf::as_path))
                    && runtime.backup_policy().hosted
                {
                    let _ = tokio::task::spawn_blocking(move || {
                        runtime.tell_enrolled_host();
                        runtime
                            .flush_backup_retirements()
                            .map_err(|error| runtime.observe_store_error(error))
                    })
                    .await;
                }
            }
        });
        let expiry_runtime = Arc::downgrade(&state.runtime);
        let expiry_gate = gate.clone();
        handle.spawn(async move {
            let mut ticks = tokio::time::interval(Duration::from_millis(250));
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticks.tick().await;
                let Some(runtime) = expiry_runtime.upgrade() else {
                    break;
                };
                if !upgrade_paused(expiry_gate.as_deref().map(PathBuf::as_path))
                    && runtime.has_hosted()
                {
                    let _ = tokio::task::spawn_blocking(move || {
                        runtime
                            .expire_hosted()
                            .map_err(|error| runtime.observe_store_error(error))
                    })
                    .await;
                }
            }
        });
        let disk_runtime = Arc::downgrade(&state.runtime);
        let disk_gate = gate.clone();
        handle.spawn(async move {
            let period = Duration::from_secs(5);
            // Hosted construction has already run its startup sweep. Give
            // pending captures one maintenance interval before retrying them.
            let mut ticks = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticks.tick().await;
                let Some(runtime) = disk_runtime.upgrade() else {
                    break;
                };
                if !upgrade_paused(disk_gate.as_deref().map(PathBuf::as_path)) {
                    let _ = tokio::task::spawn_blocking(move || {
                        runtime
                            .release_finished_hosted_disks()
                            .map_err(|error| runtime.observe_store_error(error))
                    })
                    .await;
                }
            }
        });
        let runtime = Arc::downgrade(&state.runtime);
        handle.spawn(async move {
            let mut sweeps = 0;
            let mut ticks = tokio::time::interval(Duration::from_secs(5));
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticks.tick().await;
                let Some(runtime) = runtime.upgrade() else {
                    break;
                };
                if upgrade_paused(gate.as_deref().map(PathBuf::as_path)) {
                    continue;
                }
                sweeps = (sweeps + 1) % 12;
                let maintenance = Arc::clone(&runtime);
                match tokio::task::spawn_blocking(move || {
                    maintenance
                        .maintain(sweeps == 0)
                        .map_err(|error| maintenance.observe_store_error(error))
                })
                .await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(RuntimeError::StorageUnavailable)) => {}
                    Ok(Err(error)) => tracing::error!(%error, "runtime maintenance failed"),
                    Err(error) => {
                        runtime.record_reconciliation(Some(RecoveryErrorClass::Internal));
                        tracing::error!(%error, "runtime maintenance task failed");
                    }
                }
            }
        });
    }
}

fn v0_router(state: AppState, token: RuntimeToken) -> Router {
    let health = Router::new()
        .route("/healthz", get(runtime_health))
        .route("/v0/healthz", get(runtime_health))
        .method_not_allowed_fallback(method_not_allowed)
        .fallback(not_found)
        .with_state(state.clone());
    let api = Router::new()
        .route("/v0/sandboxes", post(create_sandbox).get(list_sandboxes))
        .route("/v0/sandboxes/create-and-exec", post(create_and_exec))
        .route(
            "/v0/sandboxes/{sandbox_id}",
            get(get_sandbox).delete(delete_sandbox),
        )
        .route("/v0/sandboxes/{sandbox_id}/pause", post(pause_sandbox))
        .route("/v0/sandboxes/{sandbox_id}/resume", post(resume_sandbox))
        .route("/v0/sandboxes/{sandbox_id}/sleep", post(sleep_sandbox))
        .route("/v0/sandboxes/{sandbox_id}/wake", post(wake_sandbox))
        .route("/v0/sandboxes/{sandbox_id}/power", get(sandbox_power))
        .route("/v0/sandboxes/{sandbox_id}/activity", get(sandbox_activity))
        .route("/v0/sandboxes/{sandbox_id}/exec", post(exec))
        .route(
            "/v0/sandboxes/{sandbox_id}/files",
            get(read_file)
                .put(write_file)
                .layer(DefaultBodyLimit::max(MAX_FILE_BYTES)),
        )
        .route("/v0/templates", get(list_templates))
        .route("/v0/templates/{template_id}", get(get_template))
        .route("/v0/profiles", get(list_profiles))
        .route("/v0/profiles/{profile_id}", get(get_profile))
        .route("/v0/nodes", get(list_nodes))
        .route("/v0/nodes/{node_id}", get(get_node))
        .method_not_allowed_fallback(method_not_allowed)
        .route_layer(middleware::from_fn_with_state(
            (token.clone(), Arc::clone(&state.runtime)),
            auth::require_bearer,
        ))
        .with_state(state.clone());
    let backups = Router::new()
        .route(
            "/v0/sandboxes/{sandbox_id}/snapshots",
            post(capture_state_snapshot),
        )
        .route("/v0/snapshots", get(list_state_snapshots))
        .route("/v0/snapshots/{snapshot_id}", get(get_state_snapshot))
        .route(
            "/v0/snapshots/{snapshot_id}/restore",
            post(restore_state_snapshot),
        )
        .route(
            "/v0/admission/teardown-fence",
            post(acquire_teardown_fence)
                .put(renew_teardown_fence)
                .delete(release_teardown_fence),
        )
        .route(
            "/v0/admission/teardown-fence/destroy-started",
            post(begin_teardown_destroy),
        )
        .method_not_allowed_fallback(method_not_allowed)
        .route_layer(middleware::from_fn_with_state(
            (token, Arc::clone(&state.runtime)),
            auth::require_admin,
        ))
        .with_state(state);
    health
        .merge(api)
        .merge(backups)
        .layer(middleware::from_fn(http_timing::measure))
}

async fn acquire_teardown_fence(
    State(state): State<AppState>,
    request: Result<Json<TeardownFenceAcquire>, JsonRejection>,
) -> Result<Json<TeardownFenceView>, HttpError> {
    let Json(request) =
        request.map_err(|_| HttpError::bad_request("invalid teardown fence request"))?;
    state
        .run(move |runtime| runtime.acquire_teardown_fence(request))
        .await
        .map(Json)
}

async fn renew_teardown_fence(
    State(state): State<AppState>,
    request: Result<Json<TeardownFenceToken>, JsonRejection>,
) -> Result<Json<TeardownFenceView>, HttpError> {
    let Json(request) =
        request.map_err(|_| HttpError::bad_request("invalid teardown fence request"))?;
    state
        .run(move |runtime| runtime.renew_teardown_fence(request))
        .await
        .map(Json)
}

async fn release_teardown_fence(
    State(state): State<AppState>,
    request: Result<Json<TeardownFenceToken>, JsonRejection>,
) -> Result<StatusCode, HttpError> {
    let Json(request) =
        request.map_err(|_| HttpError::bad_request("invalid teardown fence request"))?;
    state
        .run(move |runtime| runtime.release_teardown_fence(request))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn begin_teardown_destroy(
    State(state): State<AppState>,
    request: Result<Json<TeardownFenceToken>, JsonRejection>,
) -> Result<Json<TeardownFenceView>, HttpError> {
    let Json(request) =
        request.map_err(|_| HttpError::bad_request("invalid teardown fence request"))?;
    state
        .run(move |runtime| runtime.begin_teardown_destroy(request))
        .await
        .map(Json)
}

async fn capture_state_snapshot(
    State(state): State<AppState>,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<(StatusCode, Json<StateSnapshot>), HttpError> {
    let snapshot = state
        .backup(move |runtime| runtime.capture_snapshot(id))
        .await?;
    Ok((StatusCode::ACCEPTED, Json(snapshot)))
}

#[derive(Deserialize)]
struct SnapshotCursor {
    cursor: Option<String>,
}

async fn list_state_snapshots(
    State(state): State<AppState>,
    query: Result<Query<SnapshotCursor>, QueryRejection>,
) -> Result<Json<StateSnapshots>, HttpError> {
    let Query(query) = query.map_err(|_| HttpError::bad_request("invalid snapshot cursor"))?;
    if query
        .cursor
        .as_ref()
        .is_some_and(|cursor| cursor.is_empty() || cursor.len() > 4096)
    {
        return Err(HttpError::bad_request("invalid snapshot cursor"));
    }
    state
        .backup(move |runtime| runtime.list_snapshots(query.cursor))
        .await
        .map(Json)
}

async fn get_state_snapshot(
    State(state): State<AppState>,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<Json<StateSnapshot>, HttpError> {
    state
        .backup(move |runtime| runtime.get_snapshot(id))
        .await
        .map(Json)
}

async fn restore_state_snapshot(
    State(state): State<AppState>,
    ApiPath(id): ApiPath<Uuid>,
    headers: HeaderMap,
) -> Result<(StatusCode, Json<Sandbox>), HttpError> {
    if headers.contains_key("idempotency-key") {
        return Err(HttpError::bad_request(
            "snapshot restore does not support an idempotency key",
        ));
    }
    let request = state
        .clone()
        .backup(move |runtime| runtime.restore_source(id))
        .await?;
    let (sandbox, _publication) =
        publication(state.clone().create_from(request, None, Some(id)).await?);
    let sandbox_id = sandbox.id;
    state
        .run(move |runtime| runtime.publish_sandbox(sandbox_id))
        .await?;
    Ok((StatusCode::CREATED, Json(sandbox)))
}

async fn runtime_health(State(state): State<AppState>) -> (StatusCode, Json<Health>) {
    let (code, status) = if state.runtime.storage_unavailable() {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            HealthStatus::StorageUnavailable,
        )
    } else {
        (StatusCode::OK, HealthStatus::Ok)
    };
    (
        code,
        Json(Health {
            status,
            recovery: Some(state.runtime.recovery_health()),
        }),
    )
}

async fn health() -> Json<Health> {
    Json(Health {
        status: HealthStatus::Ok,
        recovery: None,
    })
}

async fn not_found() -> HttpError {
    HttpError::not_found("route not found")
}

async fn method_not_allowed() -> HttpError {
    HttpError::new(
        StatusCode::METHOD_NOT_ALLOWED,
        ErrorCode::MethodNotAllowed,
        "method not allowed",
    )
}

async fn create_sandbox(
    State(state): State<AppState>,
    Extension(timing): Extension<RequestTiming>,
    headers: HeaderMap,
    request: Result<Json<CreateSandbox>, JsonRejection>,
) -> Result<Response, HttpError> {
    let handler = Instant::now();
    let Json(request) = request.map_err(|_| {
        HttpError::bad_request("invalid create payload; vCPUs are set by profile_id")
    })?;
    let key = idempotency_key(&headers)?;
    let (sandbox, _publication) = publication(state.clone().create(request, key).await?);
    let id = sandbox.id;
    let serialize = Instant::now();
    let response = (StatusCode::CREATED, Json(sandbox)).into_response();
    state
        .run(move |runtime| runtime.publish_sandbox(id))
        .await?;
    Ok(timing.response(id, "create", handler, serialize, response))
}

async fn create_and_exec(
    State(state): State<AppState>,
    Extension(timing): Extension<RequestTiming>,
    headers: HeaderMap,
    request: Result<Json<CreateAndExecRequest>, JsonRejection>,
) -> Result<Response, HttpError> {
    let handler = Instant::now();
    let Json(request) = request.map_err(|_| {
        HttpError::bad_request(
            "invalid create-and-exec payload; vCPUs are set by sandbox.profile_id",
        )
    })?;
    let key = idempotency_key(&headers)?;
    validate_exec(&request.exec)?;
    let (mut sandbox, publication) = publication(state.clone().create(request.sandbox, key).await?);
    let id = sandbox.id;
    let exec = if publication.is_some() {
        match run_exec(state.clone(), id, request.exec).await {
            Ok(result) => InitialExec::Completed { result },
            Err(error) => {
                let error = error.api_error();
                if error.code == ErrorCode::SandboxDead {
                    sandbox.state = SandboxState::Dead;
                }
                InitialExec::Failed { error }
            }
        }
    } else {
        InitialExec::Replay
    };
    let serialize = Instant::now();
    let response = (
        StatusCode::CREATED,
        Json(CreateAndExecResult { sandbox, exec }),
    )
        .into_response();
    state
        .run(move |runtime| runtime.publish_sandbox(id))
        .await?;
    Ok(timing.response(id, "create_and_exec", handler, serialize, response))
}

fn publication(outcome: CreateOutcome) -> (Sandbox, Option<Arc<std::sync::Mutex<()>>>) {
    match outcome {
        CreateOutcome::Ready(sandbox, lease) => (sandbox, Some(lease)),
        CreateOutcome::Replay(sandbox) => (sandbox, None),
        CreateOutcome::Pending(_) => unreachable!("create resolves pending reservations"),
    }
}

fn idempotency_key(headers: &HeaderMap) -> Result<Option<String>, HttpError> {
    let mut keys = headers.get_all("idempotency-key").iter();
    let Some(key) = keys.next() else {
        return Ok(None);
    };
    let value = key.to_str().ok().filter(|value| {
        (1..=128).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_graphic())
    });
    if let Some(value) = value
        && keys.next().is_none()
    {
        return Ok(Some(value.to_owned()));
    }
    Err(HttpError::bad_request("invalid idempotency key"))
}

async fn list_sandboxes(State(state): State<AppState>) -> Result<Json<List<Sandbox>>, HttpError> {
    let items = state.run(Runtime::list).await?;
    Ok(Json(List { items }))
}

async fn get_sandbox(
    State(state): State<AppState>,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<Json<Sandbox>, HttpError> {
    state.run(move |runtime| runtime.get(id)).await.map(Json)
}

async fn pause_sandbox(
    State(state): State<AppState>,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<Json<Sandbox>, HttpError> {
    state
        .mutate(move |runtime| runtime.set_state(id, SandboxState::Paused))
        .await
        .map(Json)
}

async fn resume_sandbox(
    State(state): State<AppState>,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<Json<Sandbox>, HttpError> {
    state
        .mutate(move |runtime| runtime.set_state(id, SandboxState::Running))
        .await
        .map(Json)
}

async fn sleep_sandbox(
    State(state): State<AppState>,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<Json<pp_api::power::SandboxPower>, HttpError> {
    state
        .mutate(move |runtime| runtime.sleep(id, false))
        .await
        .map(Json)
}

async fn wake_sandbox(
    State(state): State<AppState>,
    ApiPath(id): ApiPath<Uuid>,
    request: Result<Json<pp_api::power::WakeSandbox>, JsonRejection>,
) -> Result<Json<pp_api::power::WakeResult>, HttpError> {
    let Json(request) = request.map_err(|_| HttpError::bad_request("invalid wake payload"))?;
    state
        .mutate(move |runtime| runtime.wake(id, false, request.allow_memory_loss))
        .await
        .map(Json)
}

async fn sandbox_power(
    State(state): State<AppState>,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<Json<pp_api::power::SandboxPower>, HttpError> {
    state
        .run(move |runtime| runtime.standalone_power(id))
        .await
        .map(Json)
}

async fn sandbox_activity(
    State(state): State<AppState>,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<Json<pp_api::power::SandboxActivity>, HttpError> {
    state
        .run(move |runtime| runtime.activity(id))
        .await
        .map(Json)
}

async fn delete_sandbox(
    State(state): State<AppState>,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<StatusCode, HttpError> {
    state.delete(move |runtime| runtime.delete(id)).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn exec(
    State(state): State<AppState>,
    Extension(timing): Extension<RequestTiming>,
    ApiPath(id): ApiPath<Uuid>,
    request: Result<Json<ExecRequest>, JsonRejection>,
) -> Result<Response, HttpError> {
    let handler = Instant::now();
    let Json(request) = request.map_err(|_| HttpError::bad_request("invalid exec payload"))?;
    validate_exec(&request)?;
    let result = run_exec(state, id, request).await;
    let serialize = Instant::now();
    let response = result.map(Json).into_response();
    Ok(timing.response(id, "exec", handler, serialize, response))
}

fn validate_exec(request: &ExecRequest) -> Result<(), HttpError> {
    if request
        .argv
        .first()
        .is_none_or(|program| program.is_empty())
        || request.argv.iter().any(|arg| arg.contains('\0'))
        || request.timeout_ms == Some(0)
    {
        return Err(HttpError::bad_request("invalid argv or timeout_ms"));
    }
    Ok(())
}

async fn run_exec(
    state: AppState,
    id: Uuid,
    request: ExecRequest,
) -> Result<ExecResult, HttpError> {
    match state.guest(id, GuestRequest::exec(request)).await? {
        Reply::Exec(reply) => Ok(reply.result),
        _ => Err(HttpError::internal("unexpected guest exec response")),
    }
}

#[derive(Deserialize)]
struct FileQuery {
    path: String,
}

async fn read_file(
    State(state): State<AppState>,
    ApiPath(id): ApiPath<Uuid>,
    query: Result<Query<FileQuery>, QueryRejection>,
) -> Result<([(axum::http::HeaderName, &'static str); 1], Vec<u8>), HttpError> {
    let path = check_file_path(query)?;
    match state.guest(id, GuestRequest::Read { path }).await? {
        Reply::File(data) => Ok((
            [(header::CONTENT_TYPE, "application/octet-stream")],
            data.decode().map_err(HttpError::internal)?,
        )),
        _ => Err(HttpError::internal("unexpected guest file response")),
    }
}

async fn write_file(
    State(state): State<AppState>,
    ApiPath(id): ApiPath<Uuid>,
    query: Result<Query<FileQuery>, QueryRejection>,
    headers: HeaderMap,
    body: Result<Bytes, axum::extract::rejection::BytesRejection>,
) -> Result<StatusCode, HttpError> {
    let path = check_file_path(query)?;
    if !headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case("application/octet-stream"))
    {
        return Err(HttpError::bad_request(
            "application/octet-stream is required",
        ));
    }
    let body = body.map_err(|_| HttpError::bad_request("file body must be at most 1 MiB"))?;
    let data = FileData::encode(&body);
    match state
        .guest(id, GuestRequest::WriteAtomic { path, data })
        .await?
    {
        Reply::Ok => Ok(StatusCode::NO_CONTENT),
        _ => Err(HttpError::internal("unexpected guest file response")),
    }
}

fn check_file_path(query: Result<Query<FileQuery>, QueryRejection>) -> Result<String, HttpError> {
    let Query(query) = query.map_err(|_| HttpError::bad_request("file path is required"))?;
    if !query.path.starts_with('/') || query.path.contains('\0') {
        return Err(HttpError::bad_request(
            "file path must be an absolute guest path",
        ));
    }
    Ok(query.path)
}

async fn list_templates(State(state): State<AppState>) -> Result<Json<List<Template>>, HttpError> {
    let items = state
        .run(|runtime| Ok(runtime.read_store()?.templates()?))
        .await?;
    Ok(Json(List { items }))
}

async fn get_template(
    State(state): State<AppState>,
    ApiPath(id): ApiPath<String>,
) -> Result<Json<Template>, HttpError> {
    state
        .run(move |runtime| Ok(runtime.read_store()?.template(&id)?))
        .await?
        .map(Json)
        .ok_or_else(|| HttpError::not_found("template not found"))
}

async fn list_profiles(
    State(state): State<AppState>,
) -> Result<Json<List<ProfileInfo>>, HttpError> {
    let items = state
        .run(|runtime| Ok(runtime.read_store()?.profiles()?))
        .await?;
    Ok(Json(List { items }))
}

async fn get_profile(
    State(state): State<AppState>,
    ApiPath(id): ApiPath<String>,
) -> Result<Json<ProfileInfo>, HttpError> {
    state
        .run(move |runtime| Ok(runtime.read_store()?.profile(&id)?))
        .await?
        .map(Json)
        .ok_or_else(|| HttpError::not_found("profile not found"))
}

async fn list_nodes(State(state): State<AppState>) -> Result<Json<List<Node>>, HttpError> {
    let items = state
        .run(|runtime| Ok(runtime.read_store()?.nodes()?))
        .await?;
    Ok(Json(List { items }))
}

async fn get_node(
    State(state): State<AppState>,
    ApiPath(id): ApiPath<String>,
) -> Result<Json<Node>, HttpError> {
    state
        .run(move |runtime| Ok(runtime.read_store()?.node(&id)?))
        .await?
        .map(Json)
        .ok_or_else(|| HttpError::not_found("node not found"))
}

fn machine_boot_id() -> Option<uuid::Uuid> {
    pp_vmm::machine_boot_id().ok()
}
