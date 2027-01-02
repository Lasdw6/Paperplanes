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
    /// The last `on_wake` command. Absent until one was due.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_wake: Option<OnWakeRun>,
    /// Why this sandbox cannot sleep automatically on this server. Absent if it can,
    /// and until that is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cannot_sleep: Option<CannotSleep>,
}

/// A reason that lasts: the sandbox is idle, but this server cannot put it to sleep.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, ToSchema)]
pub struct CannotSleep {
    /// `abort_too_slow` or `unavailable`. More can follow.
    pub reason: String,
    /// The reason in plain words, and what helps.
    pub message: String,
    /// Unix time in milliseconds of the first refusal for this reason.
    pub since_ms: u64,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum WakeSource {
    Memory,
    Disk,
}

impl WakeSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Memory => "memory",
            Self::Disk => "disk",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum OnWakeStatus {
    Pending,
    Running,
    Succeeded,
    /// It returned an error, or could not start.
    Failed,
    TimedOut,
    /// The server stopped while it ran. It may have finished, and is not run again.
    #[serde(other)]
    Interrupted,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, ToSchema)]
pub struct OnWakeRun {
    pub status: OnWakeStatus,
    pub source: WakeSource,
    pub boot: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// The end of the output, at most 4 KiB.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub stdout: String,
    /// The end of the error output, at most 4 KiB.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub stderr: String,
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
    /// How many of `asleep` are only in the backup storage and take no disk space here.
    pub in_storage: usize,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum IdleSleepRefusal {
    ActivityUnknown,
    Background,
    Connections,
    CpuBusy,
    Busy,
    DiskSpace,
    Lease,
    Unavailable,
    Request,
    AlreadyParked,
    AbortTooSlow,
    /// The disk was too slow in a recent save. This passes by itself.
    DiskSlow,
    CaptureFailed,
    Failed,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum IdleSleepStatus {
    #[default]
    Ready,
    Starting,
    Disabled,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize, ToSchema)]
pub struct IdleSleepHealth {
    #[serde(default)]
    pub status: IdleSleepStatus,
    pub sleeps: u64,
    pub wakes: u64,
    pub refusals: std::collections::BTreeMap<String, u64>,
    /// How many sandboxes cannot sleep on this server, by reason.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub cannot_sleep: std::collections::BTreeMap<String, u64>,
}

impl IdleSleepRefusal {
    /// What to tell the owner if this reason stays until the server, its disk or the
    /// sandbox type changes. The other reasons pass by themselves.
    pub fn lasting_message(self) -> Option<&'static str> {
        match self {
            Self::AbortTooSlow => Some(
                "This server's disk is too slow to save this sandbox's memory while a request may arrive, so it does not sleep on its own. A faster disk helps, and so does a type with less memory or one that does not keep memory.",
            ),
            Self::Unavailable => Some(
                "This server cannot save this sandbox's memory, so it does not sleep on its own. Its memory may take over two minutes to save. A faster disk helps, and so does a type with less memory or one that does not keep memory.",
            ),
            _ => None,
        }
    }

    /// What to tell a caller whose sleep order found the sandbox in use. `None` if the
    /// reason is not about what runs in it.
    pub fn in_use_message(self) -> Option<&'static str> {
        match self {
            Self::Background => Some(
                "This sandbox is still working in the background, so it can't sleep now. End the work or try again later.",
            ),
            Self::Connections => Some(
                "This sandbox still has open connections, so it can't sleep now. Close them or try again later.",
            ),
            Self::Busy => Some(
                "A command or file transfer is still running in this sandbox, so it can't sleep now. Try again when it is done.",
            ),
            Self::CpuBusy => {
                Some("This sandbox is still busy, so it can't sleep now. Try again later.")
            }
            Self::ActivityUnknown => Some(
                "The server could not tell whether this sandbox is still working, so it stays awake. Try again later.",
            ),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ActivityUnknown => "activity_unknown",
            Self::Background => "background",
            Self::Connections => "connections",
            Self::CpuBusy => "cpu_busy",
            Self::Busy => "busy",
            Self::DiskSpace => "disk_space",
            Self::Lease => "lease",
            Self::Unavailable => "unavailable",
            Self::Request => "request",
            Self::AlreadyParked => "already_parked",
            Self::AbortTooSlow => "abort_too_slow",
            Self::DiskSlow => "disk_slow",
            Self::CaptureFailed => "capture_failed",
            Self::Failed => "failed",
        }
    }
}

#[test]
fn idle_health_accepts_new_refusal_reasons() {
    let health: IdleSleepHealth =
        serde_json::from_str(r#"{"sleeps":1,"wakes":0,"refusals":{"future_reason":2}}"#).unwrap();
    assert_eq!(health.refusals["future_reason"], 2);
}

#[derive(Debug, Deserialize, Serialize)]
pub struct HostedCapacity {
    #[serde(flatten)]
    pub capacity: crate::hosted::AdmissionCapacity,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub power: Option<PowerCapacity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<crate::hosted::ImageCheck>,
}
