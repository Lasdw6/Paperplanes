//! Wire types for the prospective hosted management and direct-data auth contracts.
//! See contracts/runtime-api/hosted-v1 for wire constraints and lifecycle rules.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

pub const CONTRACT_VERSION: &str = "runtime-hosted-v1";

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub enum DataOperation {
    #[serde(rename = "exec")]
    Exec,
    #[serde(rename = "files:read")]
    FilesRead,
    #[serde(rename = "files:write")]
    FilesWrite,
    #[serde(rename = "ports")]
    Ports,
    #[serde(rename = "pty")]
    Pty,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum SandboxState {
    #[serde(rename = "running")]
    Running,
    #[serde(rename = "expired")]
    Expired,
    #[serde(rename = "stopped")]
    Stopped,
    #[serde(rename = "deleted")]
    Deleted,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum BindingTier {
    #[serde(rename = "hosted")]
    Hosted,
    #[serde(rename = "customer_signed")]
    CustomerSigned,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Target {
    pub account_id: String,
    pub host_id: String,
    pub sandbox_id: Uuid,
    pub generation: u64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Attempt {
    pub account_id: String,
    pub host_id: String,
    pub operation_id: String,
    pub attempt_key: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Budget {
    pub deadline_ms: u64,
    pub remaining_ms: u32,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Resources {
    pub slots: u64,
    pub cpu_millis: u64,
    pub memory_bytes: u64,
    pub disk_bytes: u64,
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AdmissionCapacity {
    pub capacity: Resources,
    pub headroom: Resources,
}

/// After its start, a server reads its sandbox image once. Until that succeeds it
/// takes no new sandboxes. The sandboxes it already has are not affected.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageCheck {
    Ready,
    Checking,
    /// The image is missing, damaged or unreadable. The check is repeated.
    Failed,
    /// The first check does not end. The disk may hang. It keeps running.
    TimedOut,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LeasePolicy {
    pub default_seconds: u32,
    pub maximum_seconds: u32,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Lease {
    pub ready_at: String,
    pub expires_at: String,
    pub maximum_expires_at: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CustomerIntentClaims {
    pub iss: String,
    pub aud: String,
    pub account_id: String,
    pub host_id: String,
    pub create_nonce: String,
    pub profile_id: String,
    pub profile_revision: String,
    pub metadata: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<u32>,
    pub operations: Vec<DataOperation>,
    pub client_key_thumbprint: String,
    pub iat: u64,
    pub exp: u64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BindingRequest {
    pub grant_id: String,
    pub originating_key_id: String,
    pub client_key_thumbprint: String,
    pub operations: Vec<DataOperation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub customer_intent: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ContinuationGrant {
    pub target: Target,
    pub grant_id: String,
    pub originating_key_id: String,
    pub client_key_thumbprint: String,
    pub operations: Vec<DataOperation>,
    pub lease_expires_at: String,
    pub tier: BindingTier,
    pub trust_root_id: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Create {
    pub attempt: Attempt,
    pub budget: Budget,
    pub profile_id: String,
    pub profile_revision: String,
    pub metadata: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub binding: Option<BindingRequest>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CreateStatus {
    pub attempt: Attempt,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fence_if_missing: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Sandbox {
    pub target: Target,
    pub profile_id: String,
    pub profile_revision: String,
    pub revision: u64,
    pub state: SandboxState,
    pub metadata: BTreeMap<String, String>,
    pub lease: Lease,
    pub data_origin: String,
    pub observed_at: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum RejectionReason {
    #[serde(rename = "capacity")]
    Capacity,
    #[serde(rename = "profile_unavailable")]
    ProfileUnavailable,
    #[serde(rename = "policy_denied")]
    PolicyDenied,
    #[serde(rename = "invalid_lease")]
    InvalidLease,
    #[serde(rename = "idempotency_conflict")]
    IdempotencyConflict,
    #[serde(rename = "draining")]
    Draining,
    #[serde(rename = "teardown_draining")]
    TeardownDraining,
    #[serde(rename = "deadline_exceeded")]
    DeadlineExceeded,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "state", deny_unknown_fields)]
pub enum CreateOutcome {
    #[serde(rename = "ready")]
    Ready {
        attempt: Attempt,
        sandbox: Box<Sandbox>,
    },
    #[serde(rename = "pending")]
    Pending { attempt: Attempt },
    #[serde(rename = "rejected")]
    Rejected {
        attempt: Attempt,
        reason: RejectionReason,
    },
    #[serde(rename = "failed")]
    Failed {
        attempt: Attempt,
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        released_at: Option<String>,
    },
    #[serde(rename = "unknown")]
    Unknown { attempt: Attempt },
    #[serde(rename = "fenced_no_effect")]
    FencedNoEffect { attempt: Attempt, fenced_at: String },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Patch {
    pub target: Target,
    pub budget: Budget,
    pub mutation_id: String,
    pub expected_revision: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "state", deny_unknown_fields)]
pub enum PatchOutcome {
    #[serde(rename = "applied")]
    Applied {
        mutation_id: String,
        sandbox: Box<Sandbox>,
    },
    #[serde(rename = "rejected")]
    Rejected { mutation_id: String, reason: String },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Get {
    pub target: Target,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct List {
    pub account_id: String,
    pub host_id: String,
    pub limit: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct InventoryPage {
    pub items: Vec<Sandbox>,
    pub next_cursor: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SetDrain {
    pub account_id: String,
    pub host_id: String,
    pub budget: Budget,
    pub mutation_id: String,
    pub draining: bool,
}

/// Asks for the last backups of deleted sandboxes that are not stored yet, or lost.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FinalBackupsRequest {
    pub account_id: String,
    pub host_id: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DrainState {
    pub account_id: String,
    pub host_id: String,
    pub mutation_id: String,
    pub draining: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DeleteAuthorizationClaims {
    pub iss: String,
    pub aud: String,
    pub account_id: String,
    pub host_id: String,
    pub sandbox_id: Uuid,
    pub generation: u64,
    pub operation_id: String,
    pub key_id: String,
    pub originating_key_id: String,
    pub jti: Uuid,
    pub iat: u64,
    pub exp: u64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Delete {
    pub target: Target,
    pub budget: Budget,
    pub operation_id: String,
    pub originating_key_id: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "state", deny_unknown_fields)]
pub enum DeleteOutcome {
    #[serde(rename = "absent")]
    Absent {
        target: Target,
        operation_id: String,
        observed_at: String,
    },
    #[serde(rename = "rejected")]
    Rejected {
        operation_id: String,
        reason: String,
    },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum RevocationKind {
    #[serde(rename = "grant")]
    Grant,
    #[serde(rename = "account_key")]
    AccountKey,
    #[serde(rename = "signer")]
    Signer,
    #[serde(rename = "binding")]
    Binding,
    #[serde(rename = "trust_root")]
    TrustRoot,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RevokeAccess {
    pub account_id: String,
    pub host_id: String,
    pub sequence: u64,
    pub kind: RevocationKind,
    pub subject_id: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RevocationApplied {
    pub account_id: String,
    pub host_id: String,
    pub sequence: u64,
    pub applied_at: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Signer {
    pub kid: String,
    pub public_jwk: PublicJwk,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SignerSetClaims {
    pub account_id: String,
    pub root_id: String,
    pub version: u64,
    pub signers: Vec<Signer>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct InstallSignerSet {
    pub account_id: String,
    pub host_id: String,
    pub signed_set: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SignerSetApplied {
    pub account_id: String,
    pub host_id: String,
    pub version: u64,
    pub applied_at: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BootstrapHeader {
    pub alg: String,
    pub typ: String,
    pub kid: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SessionHeader {
    pub alg: String,
    pub typ: String,
    pub kid: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Confirmation {
    pub jkt: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TokenClaims {
    pub iss: String,
    pub aud: String,
    pub account_id: String,
    pub sub: Uuid,
    pub host_id: String,
    pub generation: u64,
    pub operations: Vec<DataOperation>,
    pub cnf: Confirmation,
    pub grant_id: String,
    pub jti: String,
    pub iat: u64,
    pub nbf: u64,
    pub exp: u64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PublicJwk {
    pub kty: String,
    pub crv: String,
    pub x: String,
    pub y: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DpopHeader {
    pub typ: String,
    pub alg: String,
    pub jwk: PublicJwk,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DpopClaims {
    pub jti: String,
    pub htm: String,
    pub htu: String,
    pub iat: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ath: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nonce: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SessionChallengeRequest {
    pub grant_id: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SessionChallenge {
    pub nonce: String,
    pub expires_at: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SessionRequest {
    pub grant_id: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Credential {
    pub token_type: String,
    pub access_token: String,
    pub expires_at: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DataError {
    pub code: String,
    pub message: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum LifecycleKind {
    #[serde(rename = "admitted")]
    Admitted,
    #[serde(rename = "ready")]
    Ready,
    #[serde(rename = "lease_changed")]
    LeaseChanged,
    #[serde(rename = "expired")]
    Expired,
    #[serde(rename = "stopped")]
    Stopped,
    #[serde(rename = "deleted")]
    Deleted,
    #[serde(rename = "resources_changed")]
    ResourcesChanged,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct UsageEvent {
    pub target: Target,
    pub incarnation: String,
    pub event_id: String,
    pub event_sequence: u64,
    pub kind: LifecycleKind,
    pub profile_id: String,
    pub profile_revision: String,
    pub occurred_at: String,
    pub resources: Resources,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HostedError {
    pub code: String,
    pub message: String,
    /// Only with the codes `sandbox_in_use` and `sandbox_not_backed_up`: what keeps the
    /// sandbox in use, or why its last changes are in no backup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The disk state that the newest backup has. Only with `sandbox_not_backed_up`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captured_at: Option<String>,
    /// Names the disk as it is now, for `accept_disk_gap`. Only with
    /// `sandbox_not_backed_up`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_state: Option<Uuid>,
}
