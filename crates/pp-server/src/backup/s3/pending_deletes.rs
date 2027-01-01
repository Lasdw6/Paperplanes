//! What a cleanup is about to delete, written down with its lock.
//!
//! The process of a cleanup can be gone, but not its last deletes. Such a delete can reach
//! S3 late, and a block that was uploaded again can have the ETag that it asks for. So
//! until no delete can arrive any more, no backup may depend on a block that an unfinished
//! cleanup wanted to delete.
//!
//! How long that can take is known because every delete is signed with the time at which
//! S3 answered just before the lock was taken, also when it is repeated. S3 refuses a
//! request that was signed more than 15 minutes before it arrives, by its own clock. The
//! clock of the cleaner plays no part, so this also holds if its process stands still for
//! days and then goes on.
//!
//! Servers and cleanups ask S3 for the proof: they read a file with the same old signing
//! time. Only if S3 refuses that as too old do they clear the lock of a dead cleanup, and
//! after a whole day forget its list. Every backup looks for its blocks itself, so one that
//! is gone by then is uploaded again.

use super::{BackupError, COORDINATION, Coordination, S3, Uuid, single_attempt};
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
/// S3 refuses the deletes after 15 minutes, and its servers do not have exactly the same
/// time. A cleanup that is alive gives its lock back long before this.
const LOCK_ENDS_AFTER_MS: u64 = 30 * 60 * 1000;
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

    /// Whether the lock or the list of this cleanup is old enough to end.
    fn old_enough(&self, list: &List) -> bool {
        let Some((signed, now)) = list.signed_at_ms.zip(self.storage_now_ms) else {
            return false;
        };
        let holds_lock = self.gc.as_ref().map(super::Registration::holder) == Some(list.cleanup);
        let after = match &list.files {
            // Only a cleanup that said what it deletes signs as described above.
            None if holds_lock => return false,
            _ if holds_lock => LOCK_ENDS_AFTER_MS,
            _ => SETTLED_AFTER_MS,
        };
        signed.saturating_add(after) <= now
    }

    /// The signing time for which the storage has to prove that it refuses deletes, so that
    /// something can end here.
    pub(super) fn needs_proof_for_ms(&self) -> Option<u64> {
        let deletes = self.deletes().ok()?;
        let old = deletes.lists.iter().filter(|list| self.old_enough(list));
        old.filter_map(|list| list.signed_at_ms).max()
    }

    /// The storage refuses every delete that was signed at `refused_ms` or before. Says
    /// whether anything ended.
    fn end_dead_cleanups(&mut self, refused_ms: u64) -> bool {
        let Ok(mut deletes) = self.deletes() else {
            return false;
        };
        let ends = |state: &Self, list: &List| {
            list.signed_at_ms.is_some_and(|signed| signed <= refused_ms) && state.old_enough(list)
        };
        let holder = self.gc.as_ref().map(super::Registration::holder);
        let lock = deletes
            .lists
            .iter()
            .any(|list| Some(list.cleanup) == holder && ends(self, list));
        if lock {
            // The list stays, and ends like any other.
            self.gc = None;
            self.invalidate_inventory();
        }
        let before = deletes.lists.len();
        deletes.lists.retain(|list| !ends(self, list));
        let forgotten = deletes.lists.len() != before;
        if forgotten {
            self.set_deletes(&deletes);
        }
        lock || forgotten
    }

    /// Lists that a cleanup left behind.
    pub(super) fn unfinished_cleanups(&self) -> usize {
        let holder = self.gc.as_ref().map(super::Registration::holder);
        self.deletes().map_or(0, |deletes| {
            let lists = deletes.lists.iter();
            lists.filter(|list| Some(list.cleanup) != holder).count()
        })
    }

    /// From when on every list that is there now can be forgotten.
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
    /// Whether the storage refuses a request because it was signed at this time. This one
    /// only reads, so a server can send it that has no right to delete.
    pub(super) async fn refuses_requests_signed_at(
        &self,
        signed_at_ms: u64,
    ) -> Result<bool, BackupError> {
        let answer = self
            .client
            .get_object()
            .bucket(&self.bucket)
            .key(format!("{}{COORDINATION}", self.prefix))
            .range("bytes=0-0")
            .customize()
            .config_override(signed_at(signed_at_ms))
            .send()
            .await;
        match answer {
            Ok(_) => Ok(false),
            Err(error) if error.code() == Some("RequestTimeTooSkewed") => Ok(true),
            // Any other refusal says nothing about the signing time.
            Err(_) => Err(BackupError::Unavailable),
        }
    }

    /// Clears the lock of a cleanup that cannot delete anything any more, and forgets lists
    /// that are old enough. Several servers can do this at the same time. `false` means that
    /// the storage accepts old requests, as some S3-compatible stores may do it.
    pub(in crate::backup) async fn end_dead_cleanups(&self) -> Result<bool, BackupError> {
        let key = format!("{}{COORDINATION}", self.prefix);
        let (state, _) = self.read_coordination(&key).await?;
        let Some(signed_at_ms) = state.needs_proof_for_ms() else {
            return Ok(true);
        };
        if !self.refuses_requests_signed_at(signed_at_ms).await? {
            tracing::error!(
                "the storage accepts old requests, so the deletes of an unfinished cleanup never expire"
            );
            return Ok(false);
        }
        let ended = self.update_coordination::<BackupError>(|state| {
            state
                .end_dead_cleanups(signed_at_ms)
                .then_some(())
                .ok_or(BackupError::Busy)
        });
        match ended.await {
            Ok(()) => {
                tracing::warn!("cleared what a cleanup left behind that did not finish");
                Ok(true)
            }
            // Another server was first.
            Err(BackupError::Busy) => Ok(true),
            Err(error) => Err(error),
        }
    }
}

#[cfg(test)]
mod tests;
