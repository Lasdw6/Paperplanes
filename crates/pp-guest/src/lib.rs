//! Length-delimited guest agent protocol over a host-initiated vsock connection.

use base64::{Engine, engine::general_purpose::STANDARD};
use pp_api::{ExecRequest, ExecResult};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::io::{self, Read, Write};

pub const PORT: u32 = 4010;
pub const READY_PORT: u32 = 4011;
pub const MAX_FILE_BYTES: usize = 1024 * 1024;
pub const MAX_EXEC_OUTPUT: usize = 128 * 1024;
pub const DEFAULT_EXEC_TIMEOUT_MS: u32 = 30_000;
pub const MAX_EXEC_TIMEOUT_MS: u32 = 300_000;
pub const MAX_FRAME: usize = 2 * 1024 * 1024;

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    Health,
    Exec(ExecRequest),
    Read {
        path: String,
    },
    Write {
        path: String,
        data: FileData,
    },
    SetClock {
        unix_ns: u64,
    },
    SyncForSnapshot,
    InitializeClone {
        machine_id: String,
        seed: [u8; 32],
        #[serde(default, skip_serializing_if = "Option::is_none")]
        unix_ns: Option<u64>,
    },
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "status", content = "value", rename_all = "snake_case")]
pub enum Reply {
    Ok,
    CloneInitialized,
    Exec(ExecReply),
    File(FileData),
    NotFound,
    Invalid,
    Failed,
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
}

#[derive(Debug, Deserialize, Serialize)]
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

pub fn exec_timeout(request: &ExecRequest) -> u32 {
    request
        .timeout_ms
        .unwrap_or(DEFAULT_EXEC_TIMEOUT_MS)
        .min(MAX_EXEC_TIMEOUT_MS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{from_value, json, to_value};

    #[test]
    fn clone_clock_extension_preserves_legacy_requests_and_replies() {
        #[derive(Deserialize)]
        #[serde(tag = "op", rename_all = "snake_case")]
        enum LegacyRequest {
            InitializeClone { machine_id: String, seed: [u8; 32] },
        }
        let machine_id = "9a75af19f0c94b62a63e879f73242ab3".to_owned();
        let seed = [7; 32];
        let legacy = json!({"op": "initialize_clone", "machine_id": machine_id, "seed": seed});
        assert!(matches!(
            from_value(legacy).unwrap(),
            Request::InitializeClone { unix_ns: None, .. }
        ));
        let extension = to_value(Request::InitializeClone {
            machine_id: machine_id.clone(),
            seed,
            unix_ns: Some(123),
        })
        .unwrap();
        let LegacyRequest::InitializeClone {
            machine_id: old_id,
            seed: old_seed,
        } = from_value(extension).unwrap();
        assert_eq!((old_id, old_seed), (machine_id, seed));
        assert!(matches!(
            from_value(json!({"status": "ok"})).unwrap(),
            Reply::Ok
        ));
        assert!(matches!(
            from_value(json!({"status": "clone_initialized"})).unwrap(),
            Reply::CloneInitialized
        ));
    }

    #[test]
    fn exec_reply_remains_compatible_with_guests_and_nodes_without_timings() {
        let legacy = json!({"status": "exec", "value": {"exit_code": 0, "stdout": "v24.23.0", "stderr": ""}});
        let Reply::Exec(mut reply) = from_value(legacy.clone()).unwrap() else {
            panic!("expected a legacy exec reply");
        };
        assert!(reply.timings.is_none());
        reply.timings = Some(ExecTimings {
            receive_us: 5,
            spawn_us: 20,
            run_us: 200,
            read_bytes: Some(512),
            write_bytes: Some(1024),
            rx_bytes: Some(1500),
            tx_bytes: None,
        });
        let value = to_value(Reply::Exec(reply)).unwrap();
        let old_result: ExecResult = from_value(value["value"].clone()).unwrap();
        assert_eq!(
            old_result.stdout,
            legacy["value"]["stdout"].as_str().unwrap()
        );
    }
}
