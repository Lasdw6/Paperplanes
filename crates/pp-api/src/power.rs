//! Standalone extensions to the pinned runtime contracts.
use crate::Sandbox;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SleepState {
    Awake,
    #[serde(rename = "falling_asleep")]
    Sleeping,
    Asleep,
    Waking,
    #[serde(rename = "wake_failed")]
    Failed,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct WakeSandbox {
    #[serde(default)]
    pub allow_memory_loss: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, ToSchema)]
pub struct WakeResult {
    pub sandbox: Sandbox,
    pub memory_restored: bool,
    pub boot: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, ToSchema)]
pub struct SandboxActivity {
    /// Active host-to-guest requests, including command execution and file I/O.
    pub guest_operations: usize,
    /// Live guest processes other than the agent. Absent when unobservable.
    pub background_processes: Option<usize>,
    /// An active TCP connection exists. Absent when the connection state is unavailable.
    pub network_may_be_active: Option<bool>,
    pub vmgenid: bool,
    pub cpu_busy_percent: Option<u8>,
    pub changing_state: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, ToSchema)]
pub struct SandboxPower {
    pub generation: u64,
    pub boot: u64,
    pub power: SleepState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake_reason: Option<String>,
    pub snapshot_bytes: u64,
    pub pause_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parked_at_ms: Option<u64>,
    pub waiting_for_boot_confirmation: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HostedWake {
    pub target: crate::hosted::Target,
    #[serde(default)]
    pub allow_memory_loss: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, ToSchema)]
pub struct PowerCapacity {
    pub active: usize,
    pub asleep: usize,
    pub wake_reserve: usize,
}

#[derive(Debug, Serialize)]
pub struct HostedCapacity {
    #[serde(flatten)]
    pub capacity: crate::hosted::AdmissionCapacity,
    pub power: PowerCapacity,
}
