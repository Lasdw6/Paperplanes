//! What a cleanup is about to delete, written down with its lock.
//!
//! An operator can clear the lock of a cleanup whose process is gone, but not its last
//! deletes. Such a delete can reach S3 late, and a block that was uploaded again can have
//! the ETag that it asks for. So until no delete can arrive any more, no backup may
//! depend on a block that an unfinished cleanup wanted to delete.
//!
//! How long that can take is known because every delete is signed with the time at which
//! S3 answered just before the lock was taken, also when it is repeated. S3 refuses a
//! request that was signed more than 15 minutes before it arrives, by its own clock. The
//! clock of the cleaner plays no part, so this also holds if its process stands still for
//! days and then goes on. A list is forgotten only after a whole day, by the next cleanup,
//! and only if the storage refuses a test delete with the same signing time. Every backup
//! looks for its blocks itself, so one that is gone by then is uploaded again.

use super::{BackupError, Coordination, S3, Uuid, single_attempt};
use aws_sdk_s3::error::ProvideErrorMetadata;
use aws_smithy_async::time::StaticTimeSource;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    time::{Duration, UNIX_EPOCH},
};

const FIELD: &str = "cleanup_deletes";
/// With this many lists left behind, cleanup stops. No list is dropped to make room.
pub(super) const MAX_LISTS: usize = 8;
/// 15 minutes are enough for S3. The rest is a margin for deletes that it accepted in time.
const SETTLED_AFTER_MS: u64 = 24 * 60 * 60 * 1000;

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Deletes {
    /// Whether every cleanup of this bucket so far wrote down what it deletes.
    complete: bool,
    lists: Vec<List>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct List {
    cleanup: Uuid,
    /// The signing time of every delete, by the clock of S3.
    signed_at_ms: Option<u64>,
    /// Short hashes of the keys. `None` stands for every file.
    files: Option<Vec<String>>,
}

/// What a cleanup deletes while it holds the lock once.
pub(super) struct Batch {
    pub(super) keys: Vec<String>,
    /// No cleanup has deleted anything in this bucket before.
    pub(super) first: bool,
    /// The storage refuses deletes that were signed then or before.
    pub(super) refused_ms: Option<u64>,
}

// Short, because two keys with the same hash only make a backup wait.
fn short_hash(key: &str) -> String {
    format!("{:x}", Sha256::digest(key))[..16].to_owned()
}

impl Coordination {
    fn deletes(&self) -> Result<Deletes, BackupError> {
        self.extra.get(FIELD).map_or_else(
            || Ok(Deletes::default()),
            |value| serde_json::from_value(value.clone()).map_err(|_| BackupError::Corrupt),
        )
    }

    fn set_deletes(&mut self, deletes: &Deletes) {
        self.extra
            .insert(FIELD.to_owned(), serde_json::json!(deletes));
    }

    /// Belongs in the same write as the lock. Without a batch it stands for every file.
    pub(super) fn list_deletes(
        &mut self,
        cleanup: Uuid,
        signed_at_ms: Option<u64>,
        batch: Option<&Batch>,
    ) -> Result<(), BackupError> {
        let mut deletes = self.deletes()?;
        if let Some(batch) = batch {
            deletes.complete |= batch.first;
            deletes
                .lists
                .retain(|list| list.signed_at_ms.is_none() || list.signed_at_ms > batch.refused_ms);
        }
        if deletes.lists.len() >= MAX_LISTS {
            return Err(BackupError::Limit);
        }
        let hashes = |batch: &Batch| batch.keys.iter().map(|key| short_hash(key)).collect();
        deletes.lists.push(List {
            cleanup,
            signed_at_ms,
            files: batch.map(hashes),
        });
        self.set_deletes(&deletes);
        Ok(())
    }

    /// Only once S3 answered every delete of this cleanup.
    pub(super) fn deletes_answered(&mut self, cleanup: Uuid) {
        if let Ok(mut deletes) = self.deletes() {
            deletes.lists.retain(|list| list.cleanup != cleanup);
            self.set_deletes(&deletes);
        }
    }

    /// The lock of this cleanup was cleared. Its list stays.
    pub(super) fn leave_deletes(&mut self, cleanup: Uuid) {
        if let Ok(mut deletes) = self.deletes()
            && !deletes.lists.iter().any(|list| list.cleanup == cleanup)
        {
            // An older cleanup did not say what it deletes.
            deletes.complete = false;
            self.set_deletes(&deletes);
        }
    }

    /// The signing time of the latest deletes that are old enough to be forgotten.
    pub(super) fn settled_deletes_ms(&self) -> Option<u64> {
        let now = self.storage_now_ms?;
        let deletes = self.deletes().ok()?;
        let signed = deletes.lists.iter().filter_map(|list| list.signed_at_ms);
        signed
            .filter(|signed| signed.saturating_add(SETTLED_AFTER_MS) <= now)
            .max()
    }

    /// Lists that a cleanup left behind, without those that it may forget.
    pub(super) fn unfinished_cleanups(&self, refused_ms: Option<u64>) -> usize {
        let holder = self.gc.as_ref().map(super::Registration::holder);
        self.deletes().map_or(0, |deletes| {
            deletes
                .lists
                .iter()
                .filter(|list| Some(list.cleanup) != holder)
                .filter(|list| list.signed_at_ms.is_none() || list.signed_at_ms > refused_ms)
                .count()
        })
    }

    /// From when on a cleanup can forget every list that is there now.
    pub(super) fn deletes_settle_at_ms(&self) -> Option<u64> {
        let holder = self.gc.as_ref().map(super::Registration::holder);
        let deletes = self.deletes().ok()?;
        let left = deletes
            .lists
            .iter()
            .filter(|list| Some(list.cleanup) != holder);
        left.filter_map(|list| list.signed_at_ms)
            .max()
            .map(|signed| signed.saturating_add(SETTLED_AFTER_MS))
    }

    /// Only means something while no cleanup holds the lock.
    pub(super) fn pending_deletes(&self) -> PendingDeletes {
        PendingDeletes::new(self.deletes().ok())
    }
}

/// What can still be deleted although no cleanup holds the lock.
#[derive(Default)]
pub(super) struct PendingDeletes {
    /// Every cleanup of this bucket so far wrote down what it deletes.
    pub(super) complete: bool,
    every_file: bool,
    files: HashSet<String>,
}

impl PendingDeletes {
    /// Without `deletes`, a newer version wrote something that this one cannot read.
    fn new(deletes: Option<Deletes>) -> Self {
        let lists = deletes.as_ref().map(|deletes| &deletes.lists);
        Self {
            complete: deletes.as_ref().is_some_and(|deletes| deletes.complete),
            every_file: lists.is_none_or(|lists| lists.iter().any(|list| list.files.is_none())),
            files: deletes
                .into_iter()
                .flat_map(|deletes| deletes.lists)
                .filter_map(|list| list.files)
                .flatten()
                .collect(),
        }
    }

    pub(super) fn include(&self, mut keys: impl Iterator<Item = String>) -> bool {
        self.every_file
            || !self.files.is_empty() && keys.any(|key| self.files.contains(&short_hash(&key)))
    }
}

/// Every request is signed with this time, also if it is repeated.
pub(super) fn signed_at(signed_at_ms: u64) -> aws_sdk_s3::config::Builder {
    single_attempt()
        .time_source(StaticTimeSource::new(
            UNIX_EPOCH + Duration::from_millis(signed_at_ms),
        ))
        .disable_clock_skew_correction(true)
}

impl S3 {
    /// Whether the storage refuses a delete because it was signed at this time. Without
    /// that, as some S3-compatible stores may do it, a list is never forgotten.
    pub(super) async fn refuses_deletes_signed_at(
        &self,
        signed_at_ms: u64,
    ) -> Result<bool, BackupError> {
        let answer = self
            .client
            .delete_object()
            .bucket(&self.bucket)
            // A name that no block has, where a cleanup may delete.
            .key(self.chunk_key("no-such-block"))
            .customize()
            .config_override(signed_at(signed_at_ms))
            .send()
            .await;
        match answer {
            Err(error) if error.code() == Some("RequestTimeTooSkewed") => Ok(true),
            // Without an answer about the request itself, the next cleanup asks again.
            Err(error) if error.as_service_error().is_none() => Err(BackupError::Unavailable),
            _ => Ok(false),
        }
    }
}

#[cfg(test)]
mod tests;
