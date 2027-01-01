//! Additive protocol for closing, emptying and retiring one hosted server.
use crate::hosted::{Budget, PublicJwk};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

pub const CAPABILITY: &str = "hosted.elastic.v1";
pub const ORDER_AUDIENCE: &str = "paperplanes-runtime-elastic";
pub const RECEIPT_AUDIENCE: &str = "paperplanes-elastic-receipt";
pub const OPEN: &str = "pp-elastic-open+jwt";
pub const CLOSE: &str = "pp-elastic-close+jwt";
pub const RETIRE: &str = "pp-elastic-retire+jwt";
pub const INVENTORY: &str = "pp-elastic-inventory+jwt";
pub const RECEIPT_SECONDS: u64 = 60;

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
    pub account_id: String,
    pub host_id: String,
    pub boot_id: Uuid,
    pub order: T,
}

/// Opens or closes the server. `epoch` is the epoch the caller last saw.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SetAdmission {
    pub operation_id: String,
    pub epoch: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Retire {
    pub operation_id: String,
    pub epoch: u64,
    pub receipt: ReceiptRef,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReceiptRef {
    pub nonce: String,
    pub sequence: u64,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Admission {
    /// Never opened. Only local checks may create sandboxes.
    Verifying,
    Open,
    /// No new sandboxes. Those already here can still wake, run and end.
    Closed,
    /// Permanent.
    Retiring,
}

/// What this server does with a sandbox's disk once its lease ends.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DiskAtLeaseEnd {
    Deleted,
    /// A failing backup keeps the disk until it succeeds.
    DeletedAfterBackup,
    Kept,
    /// The node did not answer.
    Unknown,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct State {
    pub admission: Admission,
    pub epoch: u64,
    /// No lease here may end later. Set when the server starts.
    pub lease_deadline: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Status {
    pub account_id: String,
    pub host_id: String,
    pub boot_id: Uuid,
    pub runtime_instance: Uuid,
    pub state: State,
    pub disk_at_lease_end: DiskAtLeaseEnd,
    pub receipt_issuer: String,
    pub receipt_key: ReceiptKey,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReceiptKey {
    pub kid: String,
    pub public_jwk: PublicJwk,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "result", rename_all = "snake_case", deny_unknown_fields)]
pub enum Outcome {
    /// The state right after this order. A replay returns the same bytes.
    Applied { operation_id: String, state: State },
    /// Nothing changed. The operation ID can be used again.
    Refused {
        operation_id: String,
        reason: Refusal,
        blockers: Vec<Blocker>,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Refusal {
    OperationConflict,
    EpochChanged,
    WrongState,
    Retiring,
    NotReady,
    NotEmpty,
    ReceiptStale,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct InventoryRequest {
    pub account_id: String,
    pub host_id: String,
    pub boot_id: Uuid,
    pub epoch: u64,
    pub nonce: String,
    pub budget: Budget,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Inventory {
    pub receipt: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    pub iss: String,
    pub aud: String,
    pub iat: u64,
    pub exp: u64,
    pub account_id: String,
    pub host_id: String,
    pub boot_id: Uuid,
    pub runtime_instance: Uuid,
    /// Absent when the node did not answer. Such a receipt is never empty.
    pub node_instance: Option<Uuid>,
    pub admission: Admission,
    pub epoch: u64,
    pub nonce: String,
    pub sequence: u64,
    pub result: ReceiptResult,
    pub blockers: Vec<Blocker>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceiptResult {
    Empty,
    NotEmpty,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Blocker {
    pub reason: BlockReason,
    pub count: u32,
}

/// Why a server is not empty. Reasons carry counts and never sandbox IDs,
/// names or paths.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockReason {
    AdmissionOpen,
    Awake,
    Sleeping,
    Stopped,
    Protected,
    Quarantined,
    UnfinishedCreate,
    UnfinishedMove,
    Deleting,
    Unpublished,
    LocalDisk,
    /// The lease ended and its disk is still here.
    ExpiredDisk,
    BackupUnfinished,
    /// The last backup of a deleted sandbox is not stored yet.
    FinalBackupWaiting,
    LeaseActive,
    AccessActive,
    Unclassified,
    InventoryUnavailable,
    /// A reason from a newer runtime. It still means that something is left.
    #[serde(other)]
    Unknown,
}

/// Counted reasons, in a fixed order. One sandbox can appear under several.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(transparent)]
pub struct Blockers(BTreeMap<BlockReason, u32>);

impl Blockers {
    pub fn add(&mut self, reason: BlockReason, count: u32) {
        if count != 0 {
            let total = self.0.entry(reason).or_default();
            *total = total.saturating_add(count);
        }
    }

    /// Takes back one count.
    pub fn remove(&mut self, reason: BlockReason) {
        if let Some(count) = self.0.get_mut(&reason) {
            *count = count.saturating_sub(1);
        }
    }

    pub fn merge(&mut self, other: &Self) {
        for (reason, count) in &other.0 {
            self.add(*reason, *count);
        }
    }

    pub fn count(&self, reason: BlockReason) -> u32 {
        self.0.get(&reason).copied().unwrap_or_default()
    }

    pub fn is_empty(&self) -> bool {
        self.0.values().all(|count| *count == 0)
    }

    pub fn to_vec(&self) -> Vec<Blocker> {
        self.0
            .iter()
            .filter(|(_, count)| **count != 0)
            .map(|(&reason, &count)| Blocker { reason, count })
            .collect()
    }
}

/// Nonces are chosen by the caller and only ever compared.
pub fn valid_nonce(nonce: &str) -> bool {
    (22..=128).contains(&nonce.len())
        && nonce
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::de::DeserializeOwned;

    fn round_trip<T: DeserializeOwned + Serialize>(name: &str, bytes: &str) {
        let value: T =
            serde_json::from_str(bytes).unwrap_or_else(|error| panic!("{name}: {error}"));
        assert_eq!(serde_json::to_string(&value).unwrap(), bytes, "{name}");
    }

    #[test]
    fn fixtures_keep_their_exact_bytes() {
        let fixtures: serde_json::Value = serde_json::from_str(include_str!(
            "../../../contracts/runtime-api/hosted-elastic-v1/fixtures.json"
        ))
        .unwrap();
        for case in fixtures["exact"].as_array().unwrap() {
            let name = case["name"].as_str().unwrap();
            let bytes = case["bytes"].as_str().unwrap();
            match case["schema"].as_str().unwrap() {
                "OpenClaims" | "CloseClaims" => round_trip::<Claims<SetAdmission>>(name, bytes),
                "RetireClaims" => round_trip::<Claims<Retire>>(name, bytes),
                "Receipt" => round_trip::<Receipt>(name, bytes),
                "Outcome" => round_trip::<Outcome>(name, bytes),
                "Status" => round_trip::<Status>(name, bytes),
                "InventoryRequest" => round_trip::<InventoryRequest>(name, bytes),
                schema => panic!("{name}: no type for {schema}"),
            }
        }
    }

    #[test]
    fn a_reason_from_a_newer_runtime_still_blocks() {
        let blocker: Blocker =
            serde_json::from_str(r#"{"reason":"not_invented_yet","count":3}"#).unwrap();
        assert_eq!(blocker.reason, BlockReason::Unknown);
        let blockers: Blockers =
            serde_json::from_str(r#"{"not_invented_yet":3,"awake":1}"#).unwrap();
        assert!(!blockers.is_empty());
        assert_eq!(blockers.count(BlockReason::Unknown), 3);
    }

    #[test]
    fn blockers_with_no_count_do_not_block() {
        let mut blockers = Blockers::default();
        blockers.add(BlockReason::Awake, 0);
        assert!(blockers.is_empty());
        blockers.add(BlockReason::Sleeping, 1);
        blockers.add(BlockReason::Awake, 2);
        assert_eq!(
            serde_json::to_string(&blockers.to_vec()).unwrap(),
            r#"[{"reason":"awake","count":2},{"reason":"sleeping","count":1}]"#
        );
    }
}
