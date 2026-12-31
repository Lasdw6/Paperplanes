//! Length-delimited guest agent protocol over a host-initiated vsock connection.

use base64::{Engine, engine::general_purpose::STANDARD};
use pp_api::{ExecRequest, ExecResult};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::io::{self, Read, Write};

pub const PORT: u32 = 4010;
pub const READY_PORT: u32 = 4011;
pub const CLONE_PROTOCOL: u32 = 4;
pub const CONCURRENT_GUEST_PROTOCOL: u32 = 5;
pub const ATOMIC_UPLOAD_PROTOCOL: u32 = 6;
pub const INTERNET_DNS_PROTOCOL: u32 = 7;
pub const GUEST_PROTOCOL: u32 = INTERNET_DNS_PROTOCOL;
/// Version of the sleep messages, advertised in [`HealthReply`]. Sleep is not
/// part of `GUEST_PROTOCOL`, so hosts can upgrade while older guests exist.
pub const SLEEP_VERSION: u32 = 1;
pub const INTERNET_RESOLV_CONF: &str = "nameserver 1.1.1.1\nnameserver 1.0.0.1\n";
pub const MAX_FILE_BYTES: usize = 1024 * 1024;
pub const MAX_EXEC_OUTPUT: usize = 128 * 1024;
pub const DEFAULT_EXEC_TIMEOUT_MS: u32 = 30_000;
pub const MAX_EXEC_TIMEOUT_MS: u32 = 300_000;
pub const MAX_CONCURRENT_GUEST_OPERATIONS: usize = 16;
pub const MAX_FRAME: usize = 2 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    Health,
    SleepActivity {
        sync_disks: bool,
    },
    Wake {
        unix_ns: u64,
        seed: [u8; 32],
    },
    Exec {
        argv: Vec<String>,
        timeout_ms: Option<u32>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        vm_stats: bool,
    },
    Read {
        path: String,
    },
    Write {
        path: String,
        data: FileData,
    },
    // A distinct operation prevents older nodes and guests from interpreting
    // an atomic upload as the legacy in-place write.
    WriteAtomic {
        path: String,
        data: FileData,
    },
    ReadHostedFile {
        path: String,
    },
    WriteHostedFile {
        path: String,
        data: FileData,
    },
    SetClock {
        unix_ns: u64,
    },
    PrepareClone {
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        prefetch_node: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        recoverable_init: bool,
    },
    InitializeClone {
        machine_id: String,
        seed: [u8; 32],
        unix_ns: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        nonce: Option<String>,
    },
    ConfirmClone {
        machine_id: String,
    },
}

pub fn valid_hosted_file_path(path: &str) -> bool {
    path.starts_with('/')
        && !path.ends_with('/')
        && path.len() < 4096
        && !path.contains('\0')
        && !path.split('/').any(|part| matches!(part, "." | ".."))
}

impl Request {
    pub fn exec(request: ExecRequest) -> Self {
        Self::Exec {
            argv: request.argv,
            timeout_ms: request.timeout_ms,
            vm_stats: false,
        }
    }
}

/// The health reply of a running guest. Older hosts read it as [`Reply::Ok`]
/// and ignore `sleep`. Older guests omit `sleep`.
#[derive(Debug, Deserialize, Serialize)]
pub struct HealthReply {
    status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sleep: Option<u32>,
}

impl HealthReply {
    pub fn ready() -> Self {
        Self {
            status: "ok".into(),
            sleep: Some(SLEEP_VERSION),
        }
    }

    /// Guests drop unknown requests without a reply. Do not send
    /// `SleepActivity` or `Wake` unless this is true for that VM.
    pub fn supports_sleep(&self) -> bool {
        self.status == "ok" && self.sleep == Some(SLEEP_VERSION)
    }
}

/// How long one activity sample can take: the guest's five waits of 150 ms, and
/// more if it was short of CPU time.
pub const ACTIVITY_SAMPLE_MS: std::ops::RangeInclusive<u32> = 750..=3000;

/// What the guest did during one activity sample. The host decides what counts
/// as busy.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ActivityUsage {
    pub sample_ms: u32,
    /// CPU time used by all vCPUs, plus stolen time if work was waiting.
    pub cpu_ms: u32,
    /// Another task was running or waiting for a CPU at every reading.
    pub always_runnable: bool,
    pub disk_kib: u32,
    /// The sample is split into this many parts.
    pub parts: u8,
    /// The parts in which a disk was used.
    pub disk_parts: u8,
}

#[test]
fn activity_reports_work_between_old_and_new_versions() {
    // The reply as hosts and guests before `usage` knew it.
    #[derive(Debug, Deserialize, Serialize)]
    #[serde(tag = "status", content = "value", rename_all = "snake_case")]
    enum Before {
        SleepActivity {
            background_processes: Option<usize>,
            network_may_be_active: Option<bool>,
            vmgenid: bool,
            cpu_busy_percent: Option<u8>,
        },
    }
    let usage = ActivityUsage {
        sample_ms: 750,
        cpu_ms: 20,
        always_runnable: false,
        disk_kib: 108,
        parts: 5,
        disk_parts: 1,
    };
    let reply = |usage| Reply::SleepActivity {
        background_processes: Some(3),
        network_may_be_active: Some(false),
        vmgenid: true,
        cpu_busy_percent: Some(100),
        usage,
    };
    let sent = serde_json::to_string(&reply(Some(usage))).unwrap();
    let Before::SleepActivity {
        background_processes,
        network_may_be_active,
        vmgenid,
        cpu_busy_percent,
    } = serde_json::from_str(&sent).unwrap();
    assert_eq!(
        (background_processes, network_may_be_active, vmgenid),
        (Some(3), Some(false), true)
    );
    assert_eq!(cpu_busy_percent, Some(100));
    assert!(matches!(
        serde_json::from_str(&sent).unwrap(),
        Reply::SleepActivity { usage: Some(received), .. } if received == usage
    ));

    let old = serde_json::to_string(&Before::SleepActivity {
        background_processes: Some(3),
        network_may_be_active: Some(false),
        vmgenid: true,
        cpu_busy_percent: Some(100),
    })
    .unwrap();
    assert!(matches!(
        serde_json::from_str(&old).unwrap(),
        Reply::SleepActivity { usage: None, .. }
    ));
    assert_eq!(serde_json::to_string(&reply(None)).unwrap(), old);
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "status", content = "value", rename_all = "snake_case")]
pub enum Reply {
    WakeReady,
    Ok,
    SleepActivity {
        background_processes: Option<usize>,
        network_may_be_active: Option<bool>,
        vmgenid: bool,
        /// 100 if either disk was used at all. Hosts that know `usage` use that
        /// instead.
        cpu_busy_percent: Option<u8>,
        /// Older guests omit this and older hosts ignore it. Also absent if the
        /// guest got too little CPU time to tell.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<ActivityUsage>,
    },
    ClonePrepared,
    ClonePreparedWithRecovery,
    CloneInitialized,
    CloneInitConfirmed {
        machine_id: String,
        nonce: String,
    },
    CloneInitFailed(CloneInitStage),
    Exec(ExecReply),
    File(FileData),
    NotFound,
    Invalid,
    Failed,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CloneInitStage {
    Reseed,
    Clock,
    Identity,
    Reexec,
    AgentSpawn,
    AgentListen,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct ExecReply {
    #[serde(flatten)]
    pub result: ExecResult,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timings: Option<ExecTimings>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct ExecTimings {
    pub receive_us: u64,
    pub spawn_us: u64,
    pub run_us: u64,
    pub read_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rx_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tx_bytes: Option<u64>,
    #[serde(
        default,
        deserialize_with = "deserialize_vm_counters",
        skip_serializing_if = "Option::is_none"
    )]
    pub vm: Option<Box<ExecVmCounters>>,
}

#[derive(Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct ExecVmCounters {
    pub major_faults: Option<u64>,
    pub scanned_direct: Option<u64>,
    pub scanned_kswapd: Option<u64>,
    pub reclaimed_direct: Option<u64>,
    pub reclaimed_kswapd: Option<u64>,
}

fn deserialize_vm_counters<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Box<ExecVmCounters>>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum VmPayload {
        Counters(Box<ExecVmCounters>),
        Invalid(serde::de::IgnoredAny),
    }
    match VmPayload::deserialize(deserializer)? {
        VmPayload::Counters(counters) => Ok(Some(counters)),
        VmPayload::Invalid(_) => Ok(None),
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(transparent)]
pub struct FileData(String);

impl FileData {
    pub fn encode(bytes: &[u8]) -> Self {
        Self(STANDARD.encode(bytes))
    }

    pub fn decode(&self) -> io::Result<Vec<u8>> {
        let bytes = STANDARD.decode(&self.0).map_err(io::Error::other)?;
        if bytes.len() > MAX_FILE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "guest file exceeds limit",
            ));
        }
        Ok(bytes)
    }
}

pub fn write_frame(writer: &mut impl Write, value: &impl Serialize) -> io::Result<()> {
    let bytes = serde_json::to_vec(value)?;
    if bytes.len() > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "guest frame exceeds limit",
        ));
    }
    writer.write_all(&(bytes.len() as u32).to_be_bytes())?;
    writer.write_all(&bytes)?;
    writer.flush()
}

pub fn read_frame<T: DeserializeOwned>(reader: &mut impl Read) -> io::Result<T> {
    let mut length = [0; 4];
    reader.read_exact(&mut length)?;
    let length = u32::from_be_bytes(length) as usize;
    if length > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "guest frame exceeds limit",
        ));
    }
    let mut bytes = vec![0; length];
    reader.read_exact(&mut bytes)?;
    Ok(serde_json::from_slice(&bytes)?)
}

pub fn exec_timeout(timeout_ms: Option<u32>) -> u32 {
    timeout_ms
        .unwrap_or(DEFAULT_EXEC_TIMEOUT_MS)
        .min(MAX_EXEC_TIMEOUT_MS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{from_value, json, to_value};

    #[test]
    fn health_advertises_sleep_without_breaking_older_peers() {
        assert_eq!(GUEST_PROTOCOL, 7);
        let ready = to_value(HealthReply::ready()).unwrap();
        assert_eq!(ready, json!({"status": "ok", "sleep": 1}));
        assert!(matches!(from_value(ready.clone()).unwrap(), Reply::Ok));
        assert!(from_value::<HealthReply>(ready).unwrap().supports_sleep());
        for unsupported in [
            to_value(Reply::Ok).unwrap(),
            json!({"status": "ok", "sleep": null}),
            json!({"status": "ok", "sleep": 2}),
            json!({"status": "failed", "sleep": 1}),
        ] {
            assert!(
                !from_value::<HealthReply>(unsupported)
                    .unwrap()
                    .supports_sleep()
            );
        }
        assert!(from_value::<HealthReply>(json!({"status": "ok", "sleep": "yes"})).is_err());
    }

    #[test]
    fn clone_initialization_requires_a_clock_and_explicit_acknowledgement() {
        let seed = [7; 32];
        let machine_id = "9a75af19f0c94b62a63e879f73242ab3";
        let legacy = json!({"op": "initialize_clone", "machine_id": machine_id, "seed": seed});
        assert!(from_value::<Request>(legacy).is_err());
        let current = to_value(Request::InitializeClone {
            machine_id: machine_id.to_owned(),
            seed,
            unix_ns: 123,
            nonce: None,
        })
        .unwrap();
        assert!(matches!(
            from_value(current).unwrap(),
            Request::InitializeClone { unix_ns: 123, .. }
        ));
        assert_eq!(
            to_value(Reply::ClonePrepared).unwrap(),
            json!({"status":"clone_prepared"})
        );
        assert_eq!(
            to_value(Reply::CloneInitialized).unwrap(),
            json!({"status":"clone_initialized"})
        );
    }

    #[test]
    fn template_options_are_compatible_with_protocol_four() {
        #[derive(Deserialize)]
        #[serde(tag = "op", rename_all = "snake_case")]
        enum LegacyRequest {
            PrepareClone,
        }

        let legacy = json!({"op":"prepare_clone"});
        let request: Request = from_value(legacy.clone()).unwrap();
        assert!(matches!(
            request,
            Request::PrepareClone {
                prefetch_node: false,
                recoverable_init: false
            }
        ));
        assert_eq!(to_value(request).unwrap(), legacy);

        let request = Request::PrepareClone {
            prefetch_node: true,
            recoverable_init: true,
        };
        let prefetch = to_value(request).unwrap();
        let LegacyRequest::PrepareClone = from_value(prefetch.clone()).unwrap();
        assert!(matches!(
            from_value(prefetch).unwrap(),
            Request::PrepareClone {
                prefetch_node: true,
                recoverable_init: true
            }
        ));
    }

    #[test]
    fn exec_sampling_requires_an_explicit_request() {
        #[derive(Deserialize)]
        #[serde(tag = "op", rename_all = "snake_case")]
        enum LegacyRequest {
            Exec(ExecRequest),
        }
        let legacy = json!({"op": "exec", "argv": ["true"], "timeout_ms": null});
        let request: Request = from_value(legacy.clone()).unwrap();
        assert!(matches!(
            request,
            Request::Exec {
                vm_stats: false,
                ..
            }
        ));
        assert_eq!(to_value(request).unwrap(), legacy);
        let enabled = json!({"op": "exec", "argv": ["true"], "timeout_ms": null, "vm_stats": true});
        let request: Request = from_value(enabled.clone()).unwrap();
        assert!(matches!(request, Request::Exec { vm_stats: true, .. }));
        let LegacyRequest::Exec(request) = from_value(enabled).unwrap();
        assert_eq!(request.argv, ["true"]);
    }

    #[test]
    fn exec_reply_remains_compatible_with_guests_and_nodes_without_timings() {
        #[derive(Deserialize)]
        struct LegacyResult {
            exit_code: i32,
            stdout: String,
            stderr: String,
        }
        let legacy = json!({"status": "exec", "value": {"exit_code": 0, "stdout": "v24.23.0", "stderr": ""}});
        let Reply::Exec(mut reply) = from_value(legacy.clone()).unwrap() else {
            panic!("expected a legacy exec reply");
        };
        assert!(reply.timings.is_none());
        assert!(reply.result.guest_oom_kills.is_none());
        reply.result.guest_oom_kills = Some(1);
        reply.result.exit_code = 1;
        reply.timings = Some(ExecTimings {
            receive_us: 5,
            spawn_us: 20,
            run_us: 200,
            read_bytes: Some(512),
            write_bytes: Some(1024),
            rx_bytes: Some(1500),
            tx_bytes: None,
            vm: Some(Box::new(ExecVmCounters {
                scanned_direct: Some(20),
                ..ExecVmCounters::default()
            })),
        });
        let value = to_value(Reply::Exec(reply)).unwrap();
        assert_eq!(value["value"]["guest_oom_kills"], 1);
        assert_eq!(value["value"]["timings"]["vm"]["scanned_direct"], 20);
        let old_result: LegacyResult = from_value(value["value"].clone()).unwrap();
        assert_eq!(old_result.exit_code, 1);
        assert_eq!(
            old_result.stdout,
            legacy["value"]["stdout"].as_str().unwrap()
        );
        assert!(old_result.stderr.is_empty());
        let Reply::Exec(reply) = from_value(value).unwrap() else {
            panic!("expected an exec reply");
        };
        assert_eq!(reply.result.exit_code, 1);
        assert_eq!(reply.result.guest_oom_kills, Some(1));
    }

    #[test]
    fn invalid_optional_diagnostics_preserve_the_exit_status() {
        for invalid_count in [
            json!(0),
            json!(-1),
            json!(u64::MAX),
            json!("1"),
            json!(null),
        ] {
            let fixture = json!({
                "status": "exec",
                "value": {
                    "exit_code": 137, "stdout": "", "stderr": "",
                    "guest_oom_kills": invalid_count,
                    "timings": {
                        "receive_us": 1, "spawn_us": 2, "run_us": 3,
                        "vm": {"major_faults": -1}
                    }
                }
            });
            let Reply::Exec(reply) = from_value(fixture).unwrap() else {
                panic!("expected an exec reply");
            };
            assert_eq!(reply.result.exit_code, 137);
            assert!(reply.result.guest_oom_kills.is_none());
            assert!(reply.timings.unwrap().vm.is_none());
        }
    }
}
