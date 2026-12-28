//! Additive hosted placement management protocol.
use crate::hosted::{BindingRequest, Budget, Target};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

pub const CAPABILITY: &str = "hosted.placement.v1";
pub const AUDIENCE: &str = "paperplanes-runtime-placement";
pub const PLACE: &str = "pp-placement-place+jwt";
pub const CONFIRM: &str = "pp-placement-confirm+jwt";
pub const SUPERSEDE: &str = "pp-placement-supersede+jwt";

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub signed_order: String,
    pub budget: Budget,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Claims<T> {
    pub iss: String,
    pub aud: String,
    pub iat: u64,
    pub exp: u64,
    pub target: Target,
    pub boot_id: Uuid,
    pub order: T,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Place {
    pub operation_id: String,
    pub profile_id: String,
    pub profile_revision: String,
    pub source: Source,
    pub predecessor: Target,
    pub fence: Fence,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback: Option<SnapshotFallback>,
    pub revision_floor: u64,
    pub lease_expires_at: String,
    pub lease_maximum_at: String,
    pub metadata: BTreeMap<String, String>,
    pub binding: Option<BindingRequest>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Origin {
    Snapshot { snapshot_id: Uuid },
    RetainedDisk,
}

impl Origin {
    pub fn valid(self) -> bool {
        match self {
            Self::Snapshot { snapshot_id } => !snapshot_id.is_nil(),
            Self::RetainedDisk => true,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Source {
    Snapshot { snapshot_id: Uuid, generation: u64 },
    RetainedDisk,
}

impl Source {
    pub fn origin(&self) -> Origin {
        match self {
            Self::Snapshot { snapshot_id, .. } => Origin::Snapshot {
                snapshot_id: *snapshot_id,
            },
            Self::RetainedDisk => Origin::RetainedDisk,
        }
    }
}

/// The authority fences the snapshot's generation and each intervening
/// placement before attesting to the latest confirmed snapshot.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotFallback {
    pub latest_confirmed_snapshot_id: Uuid,
    pub snapshot_release: SnapshotRelease,
    pub superseded: Vec<SupersededSource>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SupersededSource {
    pub target: Target,
    pub started_from: Origin,
    pub fence: Fence,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotRelease {
    pub target: Target,
    pub fence: Fence,
}

/// Evidence was recorded by the placement authority. The runtime does not stop
/// remote machines or infer their state from connectivity.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Fence {
    InstanceStopped { evidence_id: String },
    InstanceTerminated { evidence_id: String },
    RuntimeReleased { evidence_id: String },
    OwnerDestroyed { evidence_id: String },
    LocalRetainedDisk,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Confirm {}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Supersede {
    pub successor: Target,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Acknowledged {
    pub target: Target,
    pub boot_id: Uuid,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Superseded {
    pub target: Target,
    pub boot_id: Uuid,
    pub final_snapshot: FinalSnapshot,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum FinalSnapshot {
    Known { snapshot_id: Uuid, generation: u64 },
    None,
    Unknown { reason: String },
}

impl Fence {
    pub fn remote_evidence(&self) -> Option<&str> {
        match self {
            Self::InstanceStopped { evidence_id }
            | Self::InstanceTerminated { evidence_id }
            | Self::RuntimeReleased { evidence_id }
            | Self::OwnerDestroyed { evidence_id } => Some(evidence_id),
            Self::LocalRetainedDisk => None,
        }
    }
}
