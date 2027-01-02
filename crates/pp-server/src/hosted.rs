mod data;
mod types;
pub use data::{
    DataTrust, HostedDataCredentials, HostedOptions, HostedRouters, hosted_routers,
    hosted_routers_with_elastic,
};

use super::*;
use axum::routing::put;
use pp_api::hosted as wire;
use runtime::{hosted::identifier, now_ms};
use std::borrow::Cow;

pub struct HostedManagementCredentials {
    pub lifecycle: RuntimeToken,
    pub customer_delete: RuntimeToken,
}

pub struct HostedLifecycle {
    pub standalone: Router,
    pub management: Router,
}

#[derive(Clone)]
struct HostedState {
    app: AppState,
    enrollment: Arc<HostedEnrollment>,
    lifecycle: RuntimeToken,
    customer_delete: RuntimeToken,
    placements: bool,
    /// This process's ID when server retirement is switched on.
    elastic: Option<Uuid>,
}

pub fn hosted_lifecycle(
    store: Store,
    standalone: RuntimeToken,
    profiles: &[Profile],
    node: Option<NodeClient>,
    max_sandboxes: NonZeroU32,
    enrollment: HostedEnrollment,
    credentials: HostedManagementCredentials,
) -> Result<HostedLifecycle, RuntimeError> {
    if standalone.overlaps(&credentials.lifecycle)
        || standalone.overlaps(&credentials.customer_delete)
        || credentials.lifecycle.overlaps(&credentials.customer_delete)
    {
        return Err(RuntimeError::BadRequest(
            "hosted management credentials must be distinct",
        ));
    }
    let state = lifecycle_state(
        store,
        profiles,
        node,
        max_sandboxes,
        enrollment,
        credentials,
    )?;
    Ok(HostedLifecycle {
        standalone: v0_router(state.app.clone(), standalone),
        management: management_router(state),
    })
}

fn lifecycle_state(
    store: Store,
    profiles: &[Profile],
    node: Option<NodeClient>,
    max_sandboxes: NonZeroU32,
    enrollment: HostedEnrollment,
    credentials: HostedManagementCredentials,
) -> Result<HostedState, RuntimeError> {
    let app = new_runtime_state(store, profiles, node, max_sandboxes)?;
    app.runtime.pin_hosted(&enrollment)?;
    if enrollment.release_finished_disks
        || std::env::var("PP_HOSTED_RECLAIM_FINISHED").as_deref() == Ok("1")
    {
        app.runtime.enable_hosted_disk_release()?;
    }
    // Only one sweep owns startup. Background tasks can reconcile after
    // enrollment and its startup pass are finished.
    start_runtime_maintenance(&app, None);
    Ok(HostedState {
        app,
        enrollment: Arc::new(enrollment),
        lifecycle: credentials.lifecycle,
        customer_delete: credentials.customer_delete,
        placements: false,
        elastic: None,
    })
}

fn management_router(state: HostedState) -> Router {
    Router::new()
        .route("/hosted/v1/sandboxes", post(create).patch(patch))
        .route("/hosted/v1/create-status", post(status))
        .route("/hosted/v1/capacity", get(capacity))
        .route("/hosted/v1/features", get(features))
        .route(
            "/hosted/v1/types",
            get(types::list_types).put(types::put_type),
        )
        .route("/hosted/v1/backup-self-test", post(hosted_backup_self_test))
        .route("/hosted/v1/final-backups", post(final_backups))
        .route("/hosted/v1/snapshots/capture", post(capture_snapshot))
        .route("/hosted/v1/snapshots/list", post(list_snapshots))
        .route("/hosted/v1/snapshots/get", post(get_snapshot))
        .route("/hosted/v1/snapshots/restore", post(restore_snapshot))
        .route("/hosted/v1/sandboxes/get", post(get_sandbox))
        .route("/hosted/v1/sandboxes/list", post(list))
        .route("/hosted/v1/sandboxes/sleep", post(sleep))
        .route("/hosted/v1/sandboxes/wake", post(wake))
        .route("/hosted/v1/sleep-policy", put(set_sleep_policy))
        .route("/hosted/v1/sandboxes/delete", post(delete))
        .route("/hosted/v1/drain", put(drain))
        .layer(DefaultBodyLimit::max(64 * 1024))
        .with_state(state)
}

#[derive(Clone, Copy)]
enum HostedFailureCode {
    InvalidRequest,
    PolicyDenied,
    NotFound,
    Capacity,
    ImageNotInstalled,
    Conflict,
    SleepUnavailable,
    SandboxAwake,
    SandboxInUse,
    SandboxNotBackedUp,
    LifecycleBusy,
    BackupUnavailable,
    CreateQueueFull,
    CreateQueueTimeout,
    ServiceUnavailable,
}

impl HostedFailureCode {
    const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidRequest => "invalid_request",
            Self::PolicyDenied => "policy_denied",
            Self::NotFound => "not_found",
            Self::Capacity => "capacity",
            Self::ImageNotInstalled => "image_not_installed",
            Self::Conflict => "conflict",
            Self::SleepUnavailable => "sleep_unavailable",
            Self::SandboxAwake => "sandbox_awake",
            Self::SandboxInUse => "sandbox_in_use",
            Self::SandboxNotBackedUp => "sandbox_not_backed_up",
            Self::LifecycleBusy => "lifecycle_busy",
            Self::BackupUnavailable => "backup_unavailable",
            Self::CreateQueueFull => "create_queue_full",
            Self::CreateQueueTimeout => "create_queue_timeout",
            Self::ServiceUnavailable => "service_unavailable",
        }
    }
}

struct HostedFailure(
    StatusCode,
    HostedFailureCode,
    Cow<'static, str>,
    Option<Detail>,
);

#[derive(Default)]
struct Detail {
    reason: &'static str,
    captured_at: Option<String>,
    disk_state: Option<uuid::Uuid>,
}

impl HostedFailure {
    fn new(
        status: StatusCode,
        code: HostedFailureCode,
        message: impl Into<Cow<'static, str>>,
    ) -> Self {
        Self(status, code, message.into(), None)
    }

    fn because(mut self, detail: Detail) -> Self {
        self.3 = Some(detail);
        self
    }

    fn invalid() -> Self {
        Self::new(
            StatusCode::BAD_REQUEST,
            HostedFailureCode::InvalidRequest,
            "invalid hosted request",
        )
    }

    fn denied() -> Self {
        Self::new(
            StatusCode::FORBIDDEN,
            HostedFailureCode::PolicyDenied,
            "hosted credential denied",
        )
    }

    fn hidden() -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            HostedFailureCode::NotFound,
            "sandbox not found",
        )
    }
}

/// A sleep order or policy that this server cannot carry out. Asking again changes nothing.
fn sleep_failure(error: HttpError) -> HostedFailure {
    if *error.code() == ErrorCode::NotImplemented {
        return HostedFailure::new(
            StatusCode::CONFLICT,
            HostedFailureCode::SleepUnavailable,
            error.api_error().message,
        );
    }
    error.into()
}

/// The sandbox still sleeps, and only the storage with its files did not answer.
fn wake_failure(error: HttpError) -> HostedFailure {
    if *error.code() == ErrorCode::BackupUnavailable {
        return HostedFailure::new(
            StatusCode::SERVICE_UNAVAILABLE,
            HostedFailureCode::BackupUnavailable,
            error.api_error().message,
        );
    }
    error.into()
}

impl IntoResponse for HostedFailure {
    fn into_response(self) -> Response {
        let reason = self.3.as_ref().map(|detail| detail.reason.into());
        let detail = self.3.unwrap_or_default();
        let mut response = (
            self.0,
            Json(wire::HostedError {
                code: self.1.as_str().into(),
                message: self.2.into(),
                reason,
                captured_at: detail.captured_at,
                disk_state: detail.disk_state,
            }),
        )
            .into_response();
        if matches!(
            self.1,
            HostedFailureCode::LifecycleBusy
                | HostedFailureCode::CreateQueueFull
                | HostedFailureCode::CreateQueueTimeout
        ) {
            http_error::set_retry_after(&mut response, None);
        }
        response
    }
}

impl From<HttpError> for HostedFailure {
    fn from(error: HttpError) -> Self {
        let error = error.api_error();
        match error.code {
            ErrorCode::BadRequest => Self::new(
                StatusCode::BAD_REQUEST,
                HostedFailureCode::InvalidRequest,
                error.message,
            ),
            ErrorCode::NotFound => Self::hidden(),
            ErrorCode::CapacityExceeded => Self::new(
                StatusCode::CONFLICT,
                HostedFailureCode::Capacity,
                if error
                    .details
                    .is_some_and(|details| details.resource.as_deref() == Some("disk"))
                {
                    "sandbox disk capacity reached".into()
                } else {
                    error.message
                },
            ),
            ErrorCode::ImageNotInstalled => Self::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                HostedFailureCode::ImageNotInstalled,
                error.message,
            ),
            ErrorCode::Conflict => Self::new(
                StatusCode::CONFLICT,
                HostedFailureCode::Conflict,
                "hosted operation conflicts with local state",
            ),
            ErrorCode::LifecycleBusy => Self::new(
                StatusCode::SERVICE_UNAVAILABLE,
                HostedFailureCode::LifecycleBusy,
                error.message,
            ),
            ErrorCode::CreateQueueFull => Self::new(
                StatusCode::TOO_MANY_REQUESTS,
                HostedFailureCode::CreateQueueFull,
                "sandbox create queue is full",
            ),
            ErrorCode::CreateQueueTimeout => Self::new(
                StatusCode::SERVICE_UNAVAILABLE,
                HostedFailureCode::CreateQueueTimeout,
                "sandbox create worker wait expired",
            ),
            _ => Self::new(
                StatusCode::SERVICE_UNAVAILABLE,
                HostedFailureCode::ServiceUnavailable,
                "hosted result unavailable",
            ),
        }
    }
}

#[test]
fn hosted_error_codes_are_listed_in_the_schema() {
    let schema: serde_json::Value = serde_json::from_str(include_str!(
        "../../../contracts/runtime-api/hosted-v1/schema.json"
    ))
    .unwrap();
    let listed = schema["$defs"]["HostedError"]["properties"]["code"]["enum"]
        .as_array()
        .unwrap();
    for code in [
        HostedFailureCode::InvalidRequest,
        HostedFailureCode::PolicyDenied,
        HostedFailureCode::NotFound,
        HostedFailureCode::Capacity,
        HostedFailureCode::ImageNotInstalled,
        HostedFailureCode::Conflict,
        HostedFailureCode::SandboxAwake,
        HostedFailureCode::SandboxInUse,
        HostedFailureCode::SandboxNotBackedUp,
        HostedFailureCode::LifecycleBusy,
        HostedFailureCode::BackupUnavailable,
        HostedFailureCode::CreateQueueFull,
        HostedFailureCode::CreateQueueTimeout,
        HostedFailureCode::ServiceUnavailable,
    ] {
        assert!(
            listed.iter().any(|item| item == code.as_str()),
            "{}",
            code.as_str()
        );
    }
}

fn published(mut outcome: wire::CreateOutcome) -> wire::CreateOutcome {
    if let wire::CreateOutcome::Failed {
        reason, message, ..
    } = &mut outcome
    {
        let (code, text) = failure_details(reason);
        *reason = code.into();
        *message = Some(text.into());
    }
    outcome
}

fn failure_details(saved: &str) -> (&str, &'static str) {
    let text = match saved {
        "readiness_failed" => "The sandbox could not start.",
        "deadline_exceeded" => "The request ran out of time.",
        "creation_failed" => "The sandbox could not be created.",
        "policy_denied" => "The server policy refused the request.",
        "interrupted_create" | "placement_interrupted" | "deleted_during_placement" => {
            return ("interrupted_create", "The sandbox start was interrupted.");
        }
        "image_unusable" => "The server cannot use this sandbox image.",
        "backups_disabled" => "State backups are disabled on this server.",
        "backup_busy" => "The backup service is busy.",
        "snapshot_not_found" => "The backup could not be found.",
        "backup_storage_unavailable" => "The server could not reach backup storage.",
        "restore_disk_write_failed" => "The server could not write the restored disk.",
        "snapshot_incompatible" => "The backup is incompatible with this sandbox.",
        "snapshot_damaged" => "The backup is damaged.",
        "snapshot_limit_exceeded" => "The backup exceeds the server limit.",
        "restore_disk_size_mismatch" => "The backup does not fit the requested disk.",
        _ if saved.starts_with("newer_snapshot:") => "A newer backup is available.",
        _ if saved.starts_with("unreadable_snapshot:") => "The selected backup could not be read.",
        _ => return ("creation_failed", "The sandbox could not be created."),
    };
    (saved, text)
}

#[test]
fn a_failed_hosted_start_publishes_its_reason_and_explanation() {
    let attempt = wire::Attempt {
        account_id: "test-account".into(),
        host_id: "test-host".into(),
        operation_id: "test-operation".into(),
        attempt_key: "test-attempt".into(),
    };
    let answer = serde_json::to_value(published(wire::CreateOutcome::Failed {
        attempt,
        reason: pp_api::BackupError::Missing.restore_reason().into(),
        message: None,
        released_at: None,
    }))
    .unwrap();
    assert_eq!(answer["state"], "failed");
    assert_eq!(answer["reason"], "snapshot_not_found");
    assert_eq!(answer["message"], "The backup could not be found.");
}

#[test]
fn create_answers_only_have_reasons_that_the_schema_lists() {
    let schema: serde_json::Value = serde_json::from_str(include_str!(
        "../../../contracts/runtime-api/hosted-v1/schema.json"
    ))
    .unwrap();
    let listed = |values: &serde_json::Value, reason: &str| {
        let values = values["enum"].as_array().unwrap();
        values.iter().any(|value| value == reason)
    };
    // Every `fail_hosted` in this workspace, and one that nobody has written yet.
    for saved in [
        "deadline_exceeded",
        "readiness_failed",
        "policy_denied",
        "interrupted_create",
        "deleted_during_placement",
        "placement_interrupted",
        "a_later_reason",
        "image_unusable",
        "backups_disabled",
        "backup_busy",
        "snapshot_not_found",
        "backup_storage_unavailable",
        "restore_disk_write_failed",
        "snapshot_incompatible",
        "snapshot_damaged",
        "snapshot_limit_exceeded",
        "restore_disk_size_mismatch",
    ] {
        let failed = &schema["$defs"]["Failed"]["properties"]["reason"]["oneOf"][0];
        let (reason, text) = failure_details(saved);
        assert!(!text.is_empty());
        assert!(listed(failed, reason), "{saved}: {reason}");
    }
    let types: serde_json::Value = serde_json::from_str(include_str!(
        "../../../contracts/runtime-api/sandbox-types/v1/hosted-types.schema.json"
    ))
    .unwrap();
    assert_eq!(
        types["$defs"]["RestoreDiskSizeMismatchOutcome"]["properties"]["reason"]["const"],
        failure_details("restore_disk_size_mismatch").0
    );
    use wire::RejectionReason::*;
    for reason in [
        Capacity,
        ProfileUnavailable,
        PolicyDenied,
        InvalidLease,
        IdempotencyConflict,
        Draining,
        TeardownDraining,
        DeadlineExceeded,
    ] {
        let reason = serde_json::to_value(reason).unwrap();
        assert!(listed(
            &schema["$defs"]["RejectionReason"],
            reason.as_str().unwrap()
        ));
    }
}

type Payload<T> = Result<Json<T>, JsonRejection>;
type HostedResponse<T> = Result<Json<T>, HostedFailure>;

fn payload<T>(
    token: &RuntimeToken,
    headers: &HeaderMap,
    input: Payload<T>,
) -> Result<T, HostedFailure> {
    if !token.permits_admin(headers) {
        return Err(HostedFailure::denied());
    }
    input
        .map(|Json(input)| input)
        .map_err(|_| HostedFailure::invalid())
}

fn cap_budget(budget: &mut wire::Budget) -> Result<Instant, HostedFailure> {
    if budget.remaining_ms == 0 || !(1..=9_007_199_254_740_991).contains(&budget.deadline_ms) {
        return Err(HostedFailure::invalid());
    }
    let now = now_ms().map_err(HttpError::from)?;
    budget.deadline_ms = budget
        .deadline_ms
        .min(now.saturating_add(budget.remaining_ms.into()));
    Ok(Instant::now() + Duration::from_millis(budget.deadline_ms.saturating_sub(now)))
}

fn valid_target(target: &wire::Target) -> bool {
    identifier(&target.account_id) && identifier(&target.host_id) && target.generation != 0
}

fn valid_attempt(attempt: &wire::Attempt) -> bool {
    identifier(&attempt.account_id)
        && identifier(&attempt.host_id)
        && identifier(&attempt.attempt_key)
        && identifier(&attempt.operation_id)
}

async fn create(
    State(state): State<HostedState>,
    headers: HeaderMap,
    input: Payload<wire::Create>,
) -> HostedResponse<wire::CreateOutcome> {
    let request = payload(&state.lifecycle, &headers, input)?;
    admit_create(state, request, None).await
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RestoreSnapshot {
    create: wire::Create,
    source: crate::runtime::backup::SnapshotSource,
}

async fn restore_snapshot(
    State(state): State<HostedState>,
    headers: HeaderMap,
    input: Payload<RestoreSnapshot>,
) -> HostedResponse<wire::CreateOutcome> {
    let request = payload(&state.lifecycle, &headers, input)?;
    admit_create(state, request.create, Some(request.source)).await
}

async fn admit_create(
    state: HostedState,
    mut request: wire::Create,
    snapshot: Option<crate::runtime::backup::SnapshotSource>,
) -> HostedResponse<wire::CreateOutcome> {
    if !valid_attempt(&request.attempt)
        || !identifier(&request.profile_id)
        || !identifier(&request.profile_revision)
    {
        return Err(HostedFailure::invalid());
    }
    if !state
        .enrollment
        .owns(&request.attempt.account_id, &request.attempt.host_id)
    {
        return Err(HostedFailure::denied());
    }
    let deadline = cap_budget(&mut request.budget)?;
    if snapshot.is_some() {
        return Ok(Json(published(
            state
                .app
                .backup(move |runtime| {
                    runtime.hosted_create(&state.enrollment, request, snapshot, deadline)
                })
                .await?,
        )));
    }
    // The short guard caps local queuing. The caller's bounded operation deadline
    // includes that time and remains authoritative for actual provisioning.
    let permit = state
        .app
        .create_worker(deadline.min(std::time::Instant::now() + crate::CREATE_QUEUE_WAIT))
        .await?;
    // Unlike the standalone create handler, a disconnected caller does not cancel
    // this blocking worker. The durable attempt remains available for lookup.
    Ok(Json(published(
        state
            .app
            .run(move |runtime| {
                let _permit = permit;
                runtime.hosted_create(&state.enrollment, request, None, deadline)
            })
            .await?,
    )))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SnapshotQuery {
    account_id: String,
    host_id: String,
    sandbox_id: uuid::Uuid,
    snapshot_id: Option<uuid::Uuid>,
    cursor: Option<String>,
}

impl SnapshotQuery {
    fn authorized_source(
        &self,
        state: &HostedState,
    ) -> Result<crate::backup::HostedSource, HostedFailure> {
        if !state.enrollment.owns(&self.account_id, &self.host_id) {
            return Err(HostedFailure::denied());
        }
        Ok(crate::backup::HostedSource {
            account_id: state.enrollment.account_id.clone(),
            sandbox_id: self.sandbox_id,
            revision_switch: None,
            sandbox_type: None,
            host_id: None,
        })
    }
}

async fn final_backups(
    State(state): State<HostedState>,
    headers: HeaderMap,
    input: Payload<wire::FinalBackupsRequest>,
) -> HostedResponse<pp_api::FinalBackups> {
    let request = payload(&state.lifecycle, &headers, input)?;
    if !state.enrollment.owns(&request.account_id, &request.host_id) {
        return Err(HostedFailure::denied());
    }
    let finals = state
        .app
        .backup(move |runtime| runtime.final_backups(request.account_id, request.host_id))
        .await?;
    Ok(Json(finals))
}

async fn capture_snapshot(
    State(state): State<HostedState>,
    headers: HeaderMap,
    input: Payload<SnapshotQuery>,
) -> HostedResponse<pp_api::StateSnapshot> {
    let request = payload(&state.lifecycle, &headers, input)?;
    let source = request.authorized_source(&state)?;
    if request.snapshot_id.is_some() || request.cursor.is_some() {
        return Err(HostedFailure::invalid());
    }
    let _activity = state
        .app
        .runtime
        .track_idle_request(source.sandbox_id, true);
    Ok(Json(
        state
            .app
            .backup(move |runtime| {
                runtime.capture_scoped(source.sandbox_id, Some(source.account_id))
            })
            .await?,
    ))
}

async fn list_snapshots(
    State(state): State<HostedState>,
    headers: HeaderMap,
    input: Payload<SnapshotQuery>,
) -> HostedResponse<pp_api::StateSnapshots> {
    let request = payload(&state.lifecycle, &headers, input)?;
    let source = request.authorized_source(&state)?;
    if request.snapshot_id.is_some()
        || request
            .cursor
            .as_ref()
            .is_some_and(|cursor| cursor.is_empty() || cursor.len() > 4096)
    {
        return Err(HostedFailure::invalid());
    }
    Ok(Json(
        state
            .app
            .backup(move |runtime| runtime.list_scoped_snapshots(request.cursor, Some(source)))
            .await?,
    ))
}

async fn get_snapshot(
    State(state): State<HostedState>,
    headers: HeaderMap,
    input: Payload<SnapshotQuery>,
) -> HostedResponse<pp_api::StateSnapshot> {
    let request = payload(&state.lifecycle, &headers, input)?;
    let source = request.authorized_source(&state)?;
    let id = request
        .snapshot_id
        .filter(|_| request.cursor.is_none())
        .ok_or_else(HostedFailure::invalid)?;
    Ok(Json(
        state
            .app
            .backup(move |runtime| runtime.get_scoped_snapshot(id, Some(source)))
            .await?,
    ))
}

async fn status(
    State(state): State<HostedState>,
    headers: HeaderMap,
    input: Payload<wire::CreateStatus>,
) -> HostedResponse<wire::CreateOutcome> {
    let request = payload(&state.lifecycle, &headers, input)?;
    if !valid_attempt(&request.attempt) {
        return Err(HostedFailure::invalid());
    }
    if !state
        .enrollment
        .owns(&request.attempt.account_id, &request.attempt.host_id)
    {
        return Ok(Json(wire::CreateOutcome::Unknown {
            attempt: request.attempt,
        }));
    }
    if request.fence_if_missing {
        return Ok(Json(published(
            state
                .app
                .mutate(move |runtime| {
                    Ok(runtime.store()?.fence_missing_hosted_attempt(
                        &request.attempt,
                        runtime::hosted::from_ms(now_ms()?)?,
                    )?)
                })
                .await?,
        )));
    }
    Ok(Json(published(
        state
            .app
            .run(move |runtime| Ok(runtime.read_store()?.hosted_attempt(&request.attempt)?))
            .await?,
    )))
}

async fn get_sandbox(
    State(state): State<HostedState>,
    headers: HeaderMap,
    input: Payload<wire::Get>,
) -> HostedResponse<wire::Sandbox> {
    let request = payload(&state.lifecycle, &headers, input)?;
    if !valid_target(&request.target) {
        return Err(HostedFailure::invalid());
    }
    if !state
        .enrollment
        .owns(&request.target.account_id, &request.target.host_id)
    {
        return Err(HostedFailure::hidden());
    }
    Ok(Json(
        state
            .app
            .run(move |runtime| runtime.hosted_get(&request.target))
            .await?,
    ))
}

#[derive(serde::Serialize)]
struct Features {
    capabilities: Vec<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    boot_id: Option<Uuid>,
    sandbox_types: SandboxTypeFeatures,
    // Released Pilots refuse a reply with a field they do not know, so this is only
    // for callers that ask.
    #[serde(skip_serializing_if = "Option::is_none")]
    placement: Option<PlacementFeatures>,
}

#[derive(serde::Serialize)]
struct PlacementFeatures {
    boot_id: Uuid,
    waits_for_confirmation: bool,
}

#[derive(serde::Serialize)]
struct SandboxTypeFeatures {
    restore_source_revision: bool,
}

async fn features(
    State(state): State<HostedState>,
    headers: HeaderMap,
    axum::extract::RawQuery(query): axum::extract::RawQuery,
) -> HostedResponse<Features> {
    if !state.lifecycle.permits_admin(&headers) {
        return Err(HostedFailure::denied());
    }
    let placements = state.placements;
    let include_placement = query_flag(query.as_deref(), "placement=1");
    let ((understood, offered, from_storage), boot_id, placement) = state
        .app
        .run(move |runtime| {
            let boot_id = placements.then(|| runtime.placement_boot_id()).flatten();
            let placement = match boot_id.filter(|_| include_placement) {
                Some(boot_id) => {
                    let store = runtime.read_store()?;
                    Some(PlacementFeatures {
                        boot_id,
                        waits_for_confirmation: store.boot_confirmation_required(
                            &state.enrollment.account_id,
                            &state.enrollment.host_id,
                        )?,
                    })
                }
                None => None,
            };
            let sleep = (
                runtime.understands_sleep(),
                runtime.offers_sleep(),
                runtime.wakes_from_storage()?,
            );
            Ok((sleep, boot_id, placement))
        })
        .await?;
    let mut capabilities = vec!["backup_self_test", "sandbox_types"];
    // What this version understands. Sleeping sandboxes stay visible and can wake with
    // sleep off.
    if understood {
        capabilities.insert(1, "sandbox_sleep_wake");
        capabilities.push("sandbox_on_wake");
        capabilities.push("sandbox_cannot_sleep");
    }
    // What the configuration allows: orders, policies and types that make them sleep.
    if offered {
        capabilities.push("sandbox_type_sleep");
        capabilities.push("sandbox_sleep_enabled");
    }
    if from_storage {
        capabilities.push("sandbox_sleep_storage");
    }
    if boot_id.is_some() {
        capabilities.push(pp_api::placement::CAPABILITY);
    }
    if state.elastic.is_some() {
        capabilities.push(pp_api::elastic::CAPABILITY);
    }
    Ok(Json(Features {
        capabilities,
        boot_id,
        sandbox_types: SandboxTypeFeatures {
            restore_source_revision: true,
        },
        placement,
    }))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SetSleepPolicy {
    account_id: String,
    host_id: String,
    profile_id: String,
    policy: pp_profile::SleepPolicy,
}

async fn set_sleep_policy(
    State(state): State<HostedState>,
    headers: HeaderMap,
    input: Payload<SetSleepPolicy>,
) -> HostedResponse<pp_profile::SleepPolicy> {
    let request = payload(&state.lifecycle, &headers, input)?;
    if !state.enrollment.owns(&request.account_id, &request.host_id)
        || !state.enrollment.profiles.contains_key(&request.profile_id)
    {
        return Err(HostedFailure::hidden());
    }
    Ok(Json(
        state
            .app
            .mutate(move |runtime| {
                if !runtime.offers_sleep() {
                    return Err(pp_vmm::VmmError::SleepUnavailable.into());
                }
                runtime.set_hosted_baseline_sleep_policy(
                    &request.account_id,
                    &request.profile_id,
                    request.policy,
                )?;
                Ok(request.policy)
            })
            .await
            .map_err(sleep_failure)?,
    ))
}

async fn sleep(
    State(state): State<HostedState>,
    headers: HeaderMap,
    input: Payload<wire::Get>,
) -> HostedResponse<pp_api::power::SandboxPower> {
    let request = payload(&state.lifecycle, &headers, input)?;
    check_power_target(&state, &request.target)?;
    let _activity = state
        .app
        .runtime
        .track_idle_request(request.target.sandbox_id, true);
    Ok(Json(
        state
            .app
            .mutate(move |runtime| {
                runtime.hosted_get(&request.target)?;
                match runtime.sleep(request.target.sandbox_id, true) {
                    Ok(mut power) => {
                        // Only the list reports it, to clients that ask.
                        power.on_wake = None;
                        Ok(Ok(power))
                    }
                    Err(RuntimeError::Driver(pp_vmm::VmmError::IdleSleepRefused(reason)))
                        if let Some(message) = reason.in_use_message() =>
                    {
                        Ok(Err((reason, message)))
                    }
                    Err(error) => Err(error),
                }
            })
            .await
            .map_err(sleep_failure)?
            .map_err(|(reason, message)| {
                HostedFailure::new(
                    StatusCode::CONFLICT,
                    HostedFailureCode::SandboxInUse,
                    message,
                )
                .because(Detail {
                    reason: reason.as_str(),
                    ..Detail::default()
                })
            })?,
    ))
}

async fn wake(
    State(state): State<HostedState>,
    headers: HeaderMap,
    input: Payload<pp_api::power::HostedWake>,
) -> HostedResponse<pp_api::power::WakeResult> {
    let request = payload(&state.lifecycle, &headers, input)?;
    check_power_target(&state, &request.target)?;
    if pp_vmm::retained_cutover_held() {
        return Err(HostedFailure::new(
            StatusCode::SERVICE_UNAVAILABLE,
            HostedFailureCode::LifecycleBusy,
            "runtime upgrade in progress",
        ));
    }
    let _activity = state
        .app
        .runtime
        .track_idle_request(request.target.sandbox_id, true);
    Ok(Json(
        state
            .app
            .mutate(move |runtime| runtime.wake_hosted(&request.target, request.allow_memory_loss))
            .await
            .map_err(wake_failure)?,
    ))
}

fn check_power_target(state: &HostedState, target: &wire::Target) -> Result<(), HostedFailure> {
    if !valid_target(target) {
        return Err(HostedFailure::invalid());
    }
    if !state.enrollment.owns(&target.account_id, &target.host_id) {
        return Err(HostedFailure::hidden());
    }
    Ok(())
}

async fn hosted_backup_self_test(
    State(state): State<HostedState>,
    headers: HeaderMap,
) -> HostedResponse<crate::backup::BackupSelfTest> {
    if !state.lifecycle.permits_admin(&headers) {
        return Err(HostedFailure::denied());
    }
    let account = state.enrollment.account_id.clone();
    Ok(Json(
        state
            .app
            .run(move |runtime| Ok(runtime.hosted_backup_self_test(account)))
            .await?,
    ))
}

fn load_opt_in_power<T, E>(
    requested: bool,
    supported: impl FnOnce() -> bool,
    power: impl FnOnce() -> Result<T, E>,
) -> Result<Option<T>, E> {
    if requested && supported() {
        power().map(Some)
    } else {
        Ok(None)
    }
}

#[test]
fn capacity_never_queries_power_without_opt_in() {
    let result = load_opt_in_power(false, || true, || Ok::<_, ()>(5));
    assert_eq!(result, Ok(None));
    assert_eq!(
        load_opt_in_power(true, || true, || Ok::<_, ()>(5)),
        Ok(Some(5))
    );
}

async fn capacity(
    State(state): State<HostedState>,
    headers: HeaderMap,
    axum::extract::RawQuery(query): axum::extract::RawQuery,
) -> Result<axum::response::Response, HostedFailure> {
    if !state.lifecycle.permits_admin(&headers) {
        return Err(HostedFailure::denied());
    }
    let profiles = &state.enrollment.profiles;
    let profile_id = if profiles.len() == 1 {
        profiles.keys().next().cloned()
    } else {
        profiles.contains_key("default").then(|| "default".into())
    }
    .ok_or_else(|| HostedFailure::new(
        StatusCode::SERVICE_UNAVAILABLE,
        HostedFailureCode::ServiceUnavailable,
        "host capacity requires an enrolled profile named 'default' when multiple profiles are enrolled",
    ))?;
    let include_power = query_flag(query.as_deref(), "power=1");
    let include_image = query_flag(query.as_deref(), "image=1");
    let (capacity, power, image) = state
        .app
        .run(move |runtime| {
            // First, so that a check which ends now cannot leave "0 free" as the last word.
            let image = if include_image {
                runtime.hosted_image_check(&profile_id)?
            } else {
                None
            };
            let capacity = runtime.hosted_capacity(&state.enrollment, &profile_id)?;
            let power = load_opt_in_power(
                include_power,
                || runtime.reports_power(),
                || runtime.power_capacity(),
            )?;
            Ok((capacity, power, image))
        })
        .await?;
    let capacity = capacity.ok_or(HostedFailure::new(
        StatusCode::SERVICE_UNAVAILABLE,
        HostedFailureCode::ServiceUnavailable,
        "host capacity unavailable",
    ))?;
    Ok(Json(pp_api::power::HostedCapacity {
        capacity,
        power,
        image,
    })
    .into_response())
}

fn query_flag(query: Option<&str>, flag: &str) -> bool {
    query.is_some_and(|query| query.split('&').any(|part| part == flag))
}

async fn list(
    State(state): State<HostedState>,
    headers: HeaderMap,
    axum::extract::RawQuery(query): axum::extract::RawQuery,
    input: Payload<wire::List>,
) -> HostedResponse<serde_json::Value> {
    let include_power = query_flag(query.as_deref(), "power=1");
    let include_on_wake = include_power && query_flag(query.as_deref(), "on_wake=1");
    let include_cannot_sleep = include_power && query_flag(query.as_deref(), "cannot_sleep=1");
    let include_release = query.as_deref() == Some("disk_released=1")
        || (include_power && query_flag(query.as_deref(), "disk_released=1"));
    let request = payload(&state.lifecycle, &headers, input)?;
    let cursor = request
        .cursor
        .as_deref()
        .map(Uuid::parse_str)
        .transpose()
        .map_err(|_| HostedFailure::invalid())?
        .unwrap_or_default();
    if !identifier(&request.account_id)
        || !identifier(&request.host_id)
        || !(1..=100).contains(&request.limit)
    {
        return Err(HostedFailure::invalid());
    }
    if !state.enrollment.owns(&request.account_id, &request.host_id) {
        return Err(HostedFailure::hidden());
    }
    Ok(Json(
        state
            .app
            .run(move |runtime| {
                let ids = runtime.read_store()?.hosted_ids(
                    &request.account_id,
                    &request.host_id,
                    cursor,
                    request.limit + 1,
                )?;
                let mut items = Vec::new();
                // Reserve enough space for the page envelope and a UUID cursor.
                const PAGE_BYTES: usize = 261_632;
                let mut bytes = 128;
                let mut last = None;
                let mut has_more = false;
                for (index, id) in ids.iter().enumerate() {
                    if index >= request.limit as usize {
                        has_more = true;
                        break;
                    }
                    let target = {
                        let store = runtime.read_store()?;
                        state.enrollment.stored_target(&store, *id)?
                    };
                    match runtime.hosted_get(&target) {
                        Ok(item) => {
                            let mut item =
                                serde_json::to_value(item).map_err(pp_store::StoreError::from)?;
                            if include_release
                                && runtime.read_store()?.hosted_disk(&target)?.is_released()
                            {
                                item["disk_released"] = true.into();
                            }
                            if include_power && runtime.reports_power() {
                                match runtime.power(*id) {
                                    Ok(mut power) => {
                                        if !include_on_wake {
                                            power.on_wake = None;
                                        }
                                        if !include_cannot_sleep {
                                            power.cannot_sleep = None;
                                        }
                                        let value = serde_json::to_value(power)
                                            .map_err(pp_store::StoreError::from)?;
                                        if let (Some(item), serde_json::Value::Object(power)) =
                                            (item.as_object_mut(), value)
                                        {
                                            item.extend(power);
                                        }
                                    }
                                    Err(RuntimeError::SandboxDead) => {}
                                    Err(error) => return Err(error),
                                }
                            }
                            bytes += serde_json::to_vec(&item)
                                .map_err(pp_store::StoreError::from)?
                                .len()
                                + 1;
                            if bytes > PAGE_BYTES && last.is_some() {
                                has_more = true;
                                break;
                            }
                            items.push(item);
                        }
                        Err(RuntimeError::NotFound(_)) => {}
                        Err(error) => return Err(error),
                    }
                    last = Some(*id);
                }
                let next_cursor = last.filter(|_| has_more);
                Ok(serde_json::json!({ "items": items, "next_cursor": next_cursor }))
            })
            .await?,
    ))
}

async fn patch(
    State(state): State<HostedState>,
    headers: HeaderMap,
    input: Payload<wire::Patch>,
) -> HostedResponse<wire::PatchOutcome> {
    let mut request = payload(&state.lifecycle, &headers, input)?;
    if !valid_target(&request.target)
        || !identifier(&request.mutation_id)
        || request.expected_revision == 0
        || (request.metadata.is_none() && request.expires_at.is_none())
    {
        return Err(HostedFailure::invalid());
    }
    if !state
        .enrollment
        .owns(&request.target.account_id, &request.target.host_id)
    {
        return Ok(Json(wire::PatchOutcome::Rejected {
            mutation_id: request.mutation_id,
            reason: "not_found".into(),
        }));
    }
    cap_budget(&mut request.budget)?;
    let _activity = if request.metadata.is_some() {
        state
            .app
            .runtime
            .track_idle_request(request.target.sandbox_id, true)
    } else {
        None
    };
    Ok(Json(
        state
            .app
            .run(move |runtime| runtime.hosted_patch(request))
            .await?,
    ))
}

async fn delete(
    State(state): State<HostedState>,
    headers: HeaderMap,
    input: Payload<wire::Delete>,
) -> HostedResponse<wire::DeleteOutcome> {
    let mut request = payload(&state.customer_delete, &headers, input)?;
    if !valid_target(&request.target)
        || !identifier(&request.operation_id)
        || !identifier(&request.originating_key_id)
    {
        return Err(HostedFailure::invalid());
    }
    if !state
        .enrollment
        .owns(&request.target.account_id, &request.target.host_id)
    {
        return Ok(Json(wire::DeleteOutcome::Rejected {
            operation_id: request.operation_id,
            reason: "not_found".into(),
        }));
    }
    cap_budget(&mut request.budget)?;
    let _activity = if pp_vmm::retained_cutover_held() {
        None
    } else {
        state
            .app
            .runtime
            .track_idle_request(request.target.sandbox_id, true)
    };
    Ok(Json(
        state
            .app
            .delete(move |runtime| runtime.hosted_delete(request))
            .await?,
    ))
}

async fn drain(
    State(state): State<HostedState>,
    headers: HeaderMap,
    input: Payload<wire::SetDrain>,
) -> HostedResponse<wire::DrainState> {
    let mut request = payload(&state.lifecycle, &headers, input)?;
    if !identifier(&request.mutation_id) {
        return Err(HostedFailure::invalid());
    }
    if !state.enrollment.owns(&request.account_id, &request.host_id) {
        return Err(HostedFailure::denied());
    }
    cap_budget(&mut request.budget)?;
    Ok(Json(
        state
            .app
            .run(move |runtime| runtime.hosted_drain(request))
            .await?,
    ))
}
