//! Paperplanes runtime API v0 wire types.

mod backup;
mod contract;
pub mod elastic;
pub mod hosted;
pub mod placement;
pub mod power;

pub use backup::*;
pub use contract::openapi;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::num::NonZeroU32;
use utoipa::ToSchema;
use uuid::Uuid;

pub const API_VERSION: &str = "v0";
pub const NODE_PROTOCOL_VERSION: &str = "v2";
/// Compatibility of the host network and sandbox state across node upgrades.
pub const NODE_PROTOCOL_REATTACH: &str = "v2-reattach-8";

#[derive(Clone, Debug, Eq, PartialEq, Serialize, ToSchema)]
pub struct CreateSandbox {
    /// Selects the installed profile that determines the sandbox's vCPU count.
    pub profile_id: String,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// Runs after every wake. Replaces the profile's command for this sandbox.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_wake: Option<pp_profile::OnWake>,
}

impl<'de> Deserialize<'de> for CreateSandbox {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        fn reject_override<'de, D: serde::Deserializer<'de>>(_: D) -> Result<(), D::Error> {
            Err(serde::de::Error::custom("vCPUs are set by profile_id"))
        }

        #[derive(Deserialize)]
        struct Request {
            profile_id: String,
            #[serde(default)]
            labels: BTreeMap<String, String>,
            #[serde(default)]
            on_wake: Option<pp_profile::OnWake>,
            // Preserve v0's handling of other unrecognized request fields.
            #[serde(default, rename = "vcpu", deserialize_with = "reject_override")]
            _vcpu: (),
            #[serde(default, rename = "vcpu_count", deserialize_with = "reject_override")]
            _vcpu_count: (),
            #[serde(default, rename = "resources", deserialize_with = "reject_override")]
            _resources: (),
        }

        let Request {
            profile_id,
            labels,
            on_wake,
            ..
        } = Request::deserialize(deserializer)?;
        Ok(Self {
            profile_id,
            labels,
            on_wake,
        })
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, ToSchema)]
pub struct Sandbox {
    pub id: Uuid,
    pub profile_id: String,
    pub template_id: String,
    pub node_id: String,
    pub state: SandboxState,
    pub labels: BTreeMap<String, String>,
    /// Unix time in milliseconds.
    pub created_at_ms: u64,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SandboxState {
    Running,
    Paused,
    Dead,
}

#[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
pub struct List<T> {
    pub items: Vec<T>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, ToSchema)]
pub struct Template {
    pub id: String,
    pub image_ref: String,
    pub kernel_ref: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, ToSchema)]
pub struct ProfileInfo {
    pub id: String,
    pub template_id: String,
    pub schema_version: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, ToSchema)]
pub struct Node {
    pub id: String,
    pub state: NodeState,
    pub protocol_version: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum NodeState {
    Ready,
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize, ToSchema)]
pub struct Health {
    pub status: HealthStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery: Option<RecoveryHealth>,
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum HealthStatus {
    Ok,
    StorageUnavailable,
    UpgradeRecoveryDegraded,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxRecordProblem {
    MissingRecord,
    UnreadableRecord,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SandboxRecordIssue {
    pub sandbox_id: Uuid,
    pub instance_id: Option<Uuid>,
    pub problem: SandboxRecordProblem,
    pub disk_mib: Option<u64>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize, ToSchema)]
pub struct RecoveryHealth {
    /// A reconciliation, warm-pool, backup, or reattachment check is degraded.
    pub degraded: bool,
    pub reconciliation: RecoveryCheck<ReconciliationStatus>,
    /// Reattached guests still paused in the hypervisor but running in the catalog.
    #[serde(default)]
    pub unexpected_paused_sandboxes: usize,
    /// Local disks kept because their sandbox records are missing.
    #[serde(default, skip_serializing_if = "record_count_is_zero")]
    pub missing_sandbox_records: usize,
    /// Local disks or jails kept because their sandbox records are unreadable.
    #[serde(default, skip_serializing_if = "record_count_is_zero")]
    pub unreadable_sandbox_records: usize,
    /// Most recent warm-pool health reported by the node, keyed by profile ID.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub warm_pools: BTreeMap<String, RecoveryCheck<WarmPoolStatus>>,
    /// State backup operations on the local node and shared S3 coordination.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup: Option<BackupHealth>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_sleep: Option<power::IdleSleepHealth>,
}

fn record_count_is_zero(count: &usize) -> bool {
    *count == 0
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize, ToSchema)]
pub struct RecoveryCheck<S> {
    pub status: S,
    pub degraded: bool,
    pub consecutive_failures: u32,
    /// Class of the most recent failure in the current streak.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error_class: Option<RecoveryErrorClass>,
    /// The most recent failure in plain words, if the owner can do something about it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// Unix time in milliseconds of the most recent successful check.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_success_at_ms: Option<u64>,
}

impl<S> RecoveryCheck<S> {
    pub fn record_failure(&mut self, status: S, error: RecoveryErrorClass, threshold: NonZeroU32) {
        self.status = status;
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        self.last_error_class = Some(error);
        self.last_error = None;
        self.degraded = self.consecutive_failures >= threshold.get();
    }

    pub fn record_success(&mut self, status: S, now_ms: Option<u64>) {
        self.status = status;
        self.consecutive_failures = 0;
        self.last_error_class = None;
        self.last_error = None;
        self.degraded = false;
        if now_ms.is_some() {
            self.last_success_at_ms = now_ms;
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReconciliationStatus {
    #[default]
    Pending,
    Ok,
    Failing,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum WarmPoolStatus {
    #[default]
    Preparing,
    Ready,
    Failing,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryErrorClass {
    Storage,
    Node,
    Capacity,
    Configuration,
    Internal,
    WarmTemplate,
    WarmRefill,
    Backup,
}

#[derive(Debug, Deserialize, Serialize, ToSchema)]
pub struct ExecRequest {
    #[schema(min_items = 1)]
    pub argv: Vec<String>,
    #[schema(minimum = 1)]
    pub timeout_ms: Option<u32>,
}

/// Upper bound for a guest's reported count over a single exec.
pub const MAX_GUEST_OOM_KILLS: u64 = 1_000_000;

#[derive(Debug, Deserialize, Serialize, ToSchema)]
pub struct ExecResult {
    pub exit_code: i32,
    /// Whether the guest enforced the exec timeout. Reported for exit code 124 by guests that distinguish it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timed_out: Option<bool>,
    /// UTF-8 output, with invalid bytes replaced.
    pub stdout: String,
    /// UTF-8 output, with invalid bytes replaced.
    pub stderr: String,
    /// Guest-wide OOM kills observed during exec. Omitted if none were reported.
    #[schema(minimum = 1, maximum = 1_000_000)]
    #[serde(
        default,
        deserialize_with = "deserialize_guest_oom_kills",
        skip_serializing_if = "Option::is_none"
    )]
    pub guest_oom_kills: Option<u64>,
}

fn deserialize_guest_oom_kills<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<u64>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum GuestCount {
        Count(u64),
        Invalid(serde::de::IgnoredAny),
    }
    match GuestCount::deserialize(deserializer)? {
        GuestCount::Count(count) if (1..=MAX_GUEST_OOM_KILLS).contains(&count) => Ok(Some(count)),
        _ => Ok(None),
    }
}

#[derive(Debug, Deserialize, Serialize, ToSchema)]
pub struct CreateAndExecRequest {
    pub sandbox: CreateSandbox,
    pub exec: ExecRequest,
}

#[derive(Debug, Deserialize, Serialize, ToSchema)]
pub struct CreateAndExecResult {
    pub sandbox: Sandbox,
    pub exec: InitialExec,
}

#[derive(Debug, Deserialize, Serialize, ToSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum InitialExec {
    Completed { result: ExecResult },
    Failed { error: ApiError },
    Replay,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, ToSchema)]
pub struct TeardownFenceAcquire {
    pub operation_id: String,
    pub lease_ms: u32,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, ToSchema)]
pub struct TeardownFenceToken {
    pub fence_token: String,
    pub lease_ms: u32,
}

#[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
pub struct TeardownFenceView {
    pub fence_token: String,
    pub operation_id: String,
    pub expires_at_ms: u64,
    pub destroy_started: bool,
    pub inventory: List<Sandbox>,
}

#[derive(Debug, Deserialize, Serialize, ToSchema)]
pub struct ErrorEnvelope {
    pub error: ApiError,
}

#[derive(Debug, Deserialize, Serialize, ToSchema)]
pub struct ApiError {
    pub code: ErrorCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<CapacityDetails>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, ToSchema)]
pub struct CapacityDetails {
    pub scope: CapacityScope,
    pub limit: u32,
    pub current: u32,
    /// Binding host resource, omitted when unknown. Common values are memory,
    /// disk, file descriptors, network slots and warm profile slots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CapacityScope {
    Host,
    Node,
    Server,
    Profile,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    SandboxDead,
    StorageUnavailable,
    BadRequest,
    Unauthorized,
    Forbidden,
    NotFound,
    MethodNotAllowed,
    Conflict,
    CapacityExceeded,
    ImageNotInstalled,
    ImageUnusable,
    LifecycleBusy,
    CreateQueueFull,
    CreateQueueTimeout,
    GuestQueueFull,
    GuestQueueTimeout,
    NotImplemented,
    BackupUnavailable,
    BackupBusy,
    SnapshotInvalid,
    Internal,
    TeardownDraining,
}
