//! The S3 format of a sleeping sandbox.
//!
//! Every copy of a sleep has its own folder, `sleep/<sandbox>/<generation>/<copy>/`.
//! Nothing in it is ever changed, so each file can only be created:
//!
//! - `memory/<number>` and `state`: the saved memory in packs, and the VM state.
//! - `record.json`: written last. A copy without it is not finished.
//! - `released.json`: the server no longer holds this sleep, so S3 has the only copy.
//! - `claim.json`: one server may wake the sandbox from this copy.
//! - `used.json`: the sandbox ran again, so this copy is not needed any more.
//!
//! Changed disk blocks stay in the shared `chunks/` folder. The record lists them and
//! protects them from the cleaner. A reader refuses a version or a field it doesn't know.

use super::{BackupError, CHUNK, MANIFEST_LIMIT, MIB, Manifest, Placement, valid_digest};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::num::NonZeroU64;
use uuid::Uuid;

pub(super) const SLEEP: &str = "sleep/";
pub(super) const VERSION: u32 = 1;
/// The disk part alone may be as large as a backup manifest.
pub(super) const RECORD_LIMIT: usize = MANIFEST_LIMIT + 2 * MIB as usize;
pub(super) const MARK_LIMIT: usize = 4096;
/// Memory is compressed in pieces of this size, each on its own.
pub(super) const PIECE: u64 = CHUNK;
pub(super) const PACK_LIMIT: u64 = 16 * MIB;
/// No instance that can run a sandbox has more.
const MAX_MEMORY: u64 = 1024 * 1024 * MIB;
const MAX_STATE: u64 = 64 * MIB;

/// The folder of one copy.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(super) struct CopyFolder {
    pub(super) sandbox: Uuid,
    pub(super) generation: NonZeroU64,
    pub(super) copy: Uuid,
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(super) enum CopyFile {
    Record,
    Released,
    Claim,
    Used,
    State,
    Pack(u32),
}

impl CopyFolder {
    pub(super) fn new(placement: &Placement, copy: Uuid) -> Self {
        Self {
            sandbox: placement.sandbox_id,
            generation: placement.generation,
            copy,
        }
    }

    /// The key below the account's prefix.
    pub(super) fn key(&self, file: CopyFile) -> String {
        format!(
            "{SLEEP}{}/{}/{}/{}",
            self.sandbox,
            self.generation,
            self.copy,
            file.name()
        )
    }

    /// Only accepts keys that `key` can produce.
    pub(super) fn parse(key: &str) -> Option<(Self, CopyFile)> {
        let mut parts = key.strip_prefix(SLEEP)?.splitn(4, '/');
        let folder = Self {
            sandbox: parts.next()?.parse().ok()?,
            generation: parts.next()?.parse().ok()?,
            copy: parts.next()?.parse().ok()?,
        };
        let file = CopyFile::parse(parts.next()?)?;
        (folder.key(file) == key).then_some((folder, file))
    }
}

impl CopyFile {
    fn name(self) -> String {
        match self {
            Self::Record => "record.json".into(),
            Self::Released => "released.json".into(),
            Self::Claim => "claim.json".into(),
            Self::Used => "used.json".into(),
            Self::State => "state".into(),
            Self::Pack(number) => format!("memory/{number:05}"),
        }
    }

    fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "record.json" => Self::Record,
            "released.json" => Self::Released,
            "claim.json" => Self::Claim,
            "used.json" => Self::Used,
            "state" => Self::State,
            _ => Self::Pack(name.strip_prefix("memory/")?.parse().ok()?),
        })
    }
}

/// What a server needs to wake the sandbox from this copy.
#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(test, derive(Clone))]
pub(super) struct SleepRecord {
    pub(super) version: u32,
    pub(super) copy: Uuid,
    pub(super) generation: NonZeroU64,
    /// The server that made the copy.
    pub(super) host_id: String,
    pub(super) boot: u64,
    /// Rises with every sleep of a sandbox. It puts copies in order.
    pub(super) parked_at_ms: u64,
    /// Account, sandbox, type and every changed disk block, as in a backup.
    pub(super) disk: Manifest,
    /// Missing when the sandbox sleeps without its memory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) memory: Option<SavedMemory>,
}

/// The digests of the pieces cover the whole memory. The server's own digest of its
/// sleep image depends on how the file lies on its disk, so it has no meaning here.
#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(test, derive(Clone))]
pub(super) struct SavedMemory {
    /// Size of the whole memory file. Places without a piece are zero.
    pub(super) bytes: u64,
    pub(super) encoding: Encoding,
    pub(super) packs: Vec<StoredObject>,
    pub(super) pieces: Vec<Piece>,
    pub(super) state: StoredObject,
    pub(super) needs: Needs,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Encoding {
    Zstd,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StoredObject {
    pub(super) bytes: u64,
    pub(super) sha256: String,
}

/// One compressed piece of memory. It can be read without the others.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Piece {
    pub(super) index: u64,
    pub(super) pack: u32,
    pub(super) offset: u64,
    pub(super) bytes: u64,
    /// Of the memory itself, not of its compressed form.
    pub(super) sha256: String,
}

/// What must match before a server may load the memory. Nothing in it depends on the
/// server that saved it, so another server can compare it later.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Needs {
    pub(super) firecracker_version: String,
    pub(super) firecracker_sha256: String,
    pub(super) snapshot_format: String,
    pub(super) checkpoint_format: u32,
    pub(super) guest_kernel_sha256: String,
    pub(super) guest_protocol: u32,
    pub(super) cpu_model: String,
    pub(super) cpu_signature: String,
    pub(super) host_kernel: String,
}

/// S3 has the only copy of this sleep.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Released {
    pub(super) version: u32,
    pub(super) copy: Uuid,
    pub(super) host_id: String,
    pub(super) record_sha256: String,
}

/// One server may wake the sandbox from this copy. It saved the claim number before it
/// asked S3, so after a lost answer or a crash it can tell its own claim from another.
/// A claim has no time limit: a server that seems gone may still run the sandbox.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Claim {
    pub(super) version: u32,
    pub(super) copy: Uuid,
    pub(super) host_id: String,
    pub(super) claim: Uuid,
}

/// The sandbox ran again after this sleep.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Used {
    pub(super) version: u32,
    pub(super) copy: Uuid,
    pub(super) host_id: String,
    /// Missing when the server still had its own copy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) claim: Option<Uuid>,
}

/// A small file that says what happened to a copy.
pub(super) trait Mark: DeserializeOwned + Serialize {
    const FILE: CopyFile;
    fn identity(&self) -> (u32, Uuid, &str);

    fn decode(folder: &CopyFolder, data: &[u8]) -> Result<Self, BackupError> {
        let mark: Self = serde_json::from_slice(data).map_err(|_| BackupError::Corrupt)?;
        let (version, copy, host) = mark.identity();
        if version != VERSION || copy != folder.copy || !crate::runtime::hosted::identifier(host) {
            return Err(BackupError::Corrupt);
        }
        Ok(mark)
    }
}

impl Mark for Released {
    const FILE: CopyFile = CopyFile::Released;
    fn identity(&self) -> (u32, Uuid, &str) {
        (self.version, self.copy, &self.host_id)
    }
}

impl Mark for Claim {
    const FILE: CopyFile = CopyFile::Claim;
    fn identity(&self) -> (u32, Uuid, &str) {
        (self.version, self.copy, &self.host_id)
    }
}

impl Mark for Used {
    const FILE: CopyFile = CopyFile::Used;
    fn identity(&self) -> (u32, Uuid, &str) {
        (self.version, self.copy, &self.host_id)
    }
}

impl SleepRecord {
    pub(super) fn decode(
        folder: &CopyFolder,
        account: &str,
        data: &[u8],
    ) -> Result<Self, BackupError> {
        let record: Self = serde_json::from_slice(data).map_err(|_| BackupError::Corrupt)?;
        record.validate(folder, account)?;
        Ok(record)
    }

    pub(super) fn encode(
        &self,
        folder: &CopyFolder,
        account: &str,
    ) -> Result<Vec<u8>, BackupError> {
        self.validate(folder, account)?;
        let data = serde_json::to_vec(self).map_err(|_| BackupError::Corrupt)?;
        if data.len() > RECORD_LIMIT {
            return Err(BackupError::Limit);
        }
        Ok(data)
    }

    fn validate(&self, folder: &CopyFolder, account: &str) -> Result<(), BackupError> {
        self.disk.validate(self.disk.id)?;
        if self.version != VERSION
            || self.copy != folder.copy
            || self.generation != folder.generation
            || self.disk.source.id != folder.sandbox
            || self.disk.account_id.as_deref() != Some(account)
            || !crate::runtime::hosted::identifier(&self.host_id)
            || self.parked_at_ms == 0
        {
            return Err(BackupError::Corrupt);
        }
        self.memory.as_ref().map_or(Ok(()), SavedMemory::validate)
    }
}

impl SavedMemory {
    /// Every pack must consist of its pieces, one after the other, and nothing else.
    fn validate(&self) -> Result<(), BackupError> {
        let sizes = self.bytes > 0
            && self.bytes <= MAX_MEMORY
            && self.state.bytes > 0
            && self.state.bytes <= MAX_STATE
            && self
                .packs
                .iter()
                .all(|pack| pack.bytes > 0 && pack.bytes <= PACK_LIMIT);
        let digests = [
            &self.state.sha256,
            &self.needs.firecracker_sha256,
            &self.needs.guest_kernel_sha256,
            &self.needs.cpu_signature,
        ]
        .into_iter()
        .chain(self.packs.iter().map(|pack| &pack.sha256))
        .chain(self.pieces.iter().map(|piece| &piece.sha256))
        .all(|digest| valid_digest(digest));
        if !sizes || !digests {
            return Err(BackupError::Corrupt);
        }
        let mut pack = 0_usize;
        let mut end = 0;
        let mut next_index = 0;
        for piece in &self.pieces {
            if self.packs.get(pack).is_some_and(|pack| pack.bytes == end) {
                pack += 1;
                end = 0;
            }
            if piece.index < next_index
                || piece.index >= self.bytes.div_ceil(PIECE)
                || piece.pack as usize != pack
                || piece.offset != end
                || piece.bytes == 0
                || piece.bytes > PACK_LIMIT
            {
                return Err(BackupError::Corrupt);
            }
            next_index = piece.index + 1;
            end += piece.bytes;
            if self.packs.get(pack).is_none_or(|pack| end > pack.bytes) {
                return Err(BackupError::Corrupt);
            }
        }
        let complete = match self.packs.len() {
            0 => self.pieces.is_empty(),
            packs => pack + 1 == packs && self.packs[pack].bytes == end,
        };
        complete.then_some(()).ok_or(BackupError::Corrupt)
    }
}

#[cfg(test)]
pub(super) mod fixtures;
#[cfg(test)]
mod tests;
