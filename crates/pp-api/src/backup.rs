use crate::Sandbox;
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
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, ToSchema)]
pub struct StateSnapshot {
    pub id: Uuid,
    pub status: BackupStatus,
    pub source: Sandbox,
    /// Unix milliseconds at which the disk was captured.
    pub captured_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uploaded_bytes: Option<u64>,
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
