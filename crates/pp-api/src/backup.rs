use crate::{RecoveryCheck, Sandbox};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum BackupStatus {
    #[default]
    Pending,
    Complete,
    Failed,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum BackupHealthStatus {
    /// Nothing is backed up automatically, and nothing that uses the backup storage failed.
    Off,
    #[default]
    Pending,
    Complete,
    Failed,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum BackupError {
    Disabled,
    Busy,
    Missing,
    Unavailable,
    Capture,
    Incompatible,
    Corrupt,
    Limit,
    /// An interrupted cleanup may still delete a disk block of this backup. The next
    /// backups try again. See `deletes_settle_at_ms`.
    UnfinishedCleanup,
    /// Somebody decided not to wait for this backup any longer.
    GivenUp,
}

/// The last backups of deleted sandboxes that are not stored yet, or lost.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct FinalBackups {
    pub waiting: u32,
    /// Recorded as lost by this request.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub given_up: u32,
    /// The sandboxes that are still waiting.
    pub sandbox_ids: Vec<Uuid>,
    /// The sandboxes whose last backup was lost or given up in the last seven days.
    pub lost_sandbox_ids: Vec<Uuid>,
}

impl BackupError {
    pub fn restore_reason(self) -> &'static str {
        match self {
            Self::Disabled => "backups_disabled",
            Self::Busy => "backup_busy",
            Self::Missing => "snapshot_not_found",
            Self::Capture => "restore_disk_write_failed",
            Self::Incompatible => "snapshot_incompatible",
            Self::Corrupt => "snapshot_damaged",
            Self::Limit => "snapshot_limit_exceeded",
            _ => "backup_storage_unavailable",
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize, ToSchema)]
pub struct BackupHealth {
    #[serde(flatten)]
    pub check: RecoveryCheck<BackupHealthStatus>,
    /// Coordination state from the latest probe, when the read succeeded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coordination: Option<BackupCoordination>,
    /// Error from the most recent probe, if it failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coordination_error: Option<BackupError>,
    /// Effective nonsecret host settings for a configured backup service.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<BackupSettings>,

    /// Whether this node stores hosted snapshots.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hosted: bool,
    /// Deleted sandboxes whose last backup is not stored yet. The server keeps their disks
    /// and tries again.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub final_backups_waiting: u32,
    /// Deleted sandboxes whose last backup could not be made, in the last seven days.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub final_backups_lost: u32,
    /// Sleeping sandboxes that could not be copied to the backup storage for 15 minutes.
    /// The server tries again, and its log has the reason.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub sleepers_not_copied: u32,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, ToSchema)]
pub struct BackupSettings {
    pub interval_seconds: u32,
    pub on_pause: bool,
    pub on_stop: bool,
    pub retention_days: u16,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, ToSchema)]
pub struct BackupCoordination {
    /// Oldest registration at probe time. Registrations of unknown age sort first.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oldest_registration: Option<BackupRegistration>,
    pub gc_blocks_transfers: bool,
    /// The cleaner kept its registration after an unconfirmed storage write.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub gc_unconfirmed_write: bool,
    /// Interrupted cleanups whose last deletes may still arrive. Backups that need a disk
    /// block on their lists wait. At eight, cleanup stops as well.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub unfinished_cleanups: u32,
    /// Unix milliseconds. A server ends the wait soon after this time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deletes_settle_at_ms: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, ToSchema)]
pub struct BackupRegistration {
    /// Unique ID of the registered operation.
    pub holder: Uuid,
    /// Age when observed. Null for registrations created without a timestamp.
    pub age_seconds: Option<u64>,
    /// Identity of the process that registered this operation, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<BackupOwner>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, ToSchema)]
pub struct BackupOwner {
    pub host_id: String,
    pub boot_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process: Option<BackupProcess>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, ToSchema)]
pub struct BackupProcess {
    pub pid: u32,
    pub start_ticks: u64,
    pub pid_namespace: u64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, ToSchema)]
pub struct StateSnapshot {
    pub id: Uuid,
    pub status: BackupStatus,
    pub source: Sandbox,
    /// Unix milliseconds at which the disk was captured.
    pub captured_at_ms: u64,
    /// Latest local check confirming these disk contents, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uploaded_bytes: Option<u64>,
    /// What a restore has to load. Unlike `uploaded_bytes`, it also counts data that an
    /// earlier backup had already stored. Only a complete backup has it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore_bytes: Option<u64>,
    /// The generation of the sandbox that made this backup. An order to place the backup on
    /// another server has to name it. Only hosted backups have it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(minimum = 1)]
    pub generation: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<BackupError>,
}

#[derive(Debug, Deserialize, Serialize, ToSchema)]
pub struct StateSnapshots {
    /// Committed snapshot IDs in object-key order.
    pub items: Vec<Uuid>,
    /// Opaque continuation cursor for the current prefix.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}
