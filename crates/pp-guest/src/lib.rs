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
        unix_ns: u64,
        seed: [u8; 32],
    },
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "status", content = "value", rename_all = "snake_case")]
pub enum Reply {
    Ok,
    Exec(ExecResult),
    File(FileData),
    NotFound,
    Invalid,
    Failed,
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
