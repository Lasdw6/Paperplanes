//! A cleanup batch validates an optimistic inventory against the transfer revision.

use super::{
    retention::{Keep, ManifestKey, SnapshotTime},
    self_test::{SELF_TEST, SELF_TEST_CHUNK, SELF_TEST_MANIFEST},
    *,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    num::NonZeroU16,
    sync::atomic::{AtomicBool, Ordering},
};
use tokio::{
    task::JoinSet,
    time::{Instant, sleep, timeout_at},
};

const INVENTORY_CONCURRENCY: usize = 16;
const BATCH_OBJECTS: usize = 128;
const PROOF_FIELD: &str = "cleanup_retirement_proofs";
const PROOF_LIMIT: usize = 8;
const TRANSFER_WINDOW: Duration = Duration::from_millis(150);

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CleanupReason {
    RetentionSchedule,
    Deleted,
    Expired,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CleanupKind {
    Snapshot,
    Chunk,
    SelfTest,
}

#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CleanupObject {
    pub key: String,
    pub etag: String,
    pub bytes: u64,
    pub modified_at_ms: i64,
    pub kind: CleanupKind,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CleanupEntry {
    pub object: CleanupObject,
    pub reason: CleanupReason,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CleanupTotals {
    pub snapshots: u64,
    pub chunks: u64,
    #[serde(default)]
    pub self_test_objects: u64,
    pub bytes: u64,
}

impl CleanupTotals {
    fn add(&mut self, object: &CleanupObject) {
        match object.kind {
            CleanupKind::Snapshot => self.snapshots += 1,
            CleanupKind::Chunk => self.chunks += 1,
            CleanupKind::SelfTest => self.self_test_objects += 1,
        }
        self.bytes = self.bytes.saturating_add(object.bytes);
    }

    fn remove(&mut self, object: &CleanupObject) {
        match object.kind {
            CleanupKind::Snapshot => self.snapshots -= 1,
            CleanupKind::Chunk => self.chunks -= 1,
            CleanupKind::SelfTest => self.self_test_objects -= 1,
        }
        self.bytes = self.bytes.saturating_sub(object.bytes);
    }

    fn from_objects<'a>(objects: impl Iterator<Item = &'a CleanupObject>) -> Self {
        let mut totals = Self::default();
        for object in objects {
            totals.add(object);
        }
        totals
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CleanupReasonTotals {
    pub retention_schedule: CleanupTotals,
    pub deleted: CleanupTotals,
    pub expired: CleanupTotals,
}

impl CleanupReasonTotals {
    fn add(&mut self, entry: &CleanupEntry) {
        match entry.reason {
            CleanupReason::RetentionSchedule => &mut self.retention_schedule,
            CleanupReason::Deleted => &mut self.deleted,
            CleanupReason::Expired => &mut self.expired,
        }
        .add(&entry.object);
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CleanupPolicy {
    pub retention_days: NonZeroU16,
    pub tiered_retention: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CleanupStatus {
    Complete,
    Blocked,
    TimeLimit,
    Cancelled,
    SafetyStop,
    InvalidPreview,
    StorageError,
    Unconfirmed,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CleanupStopReason {
    LastLiveSnapshot,
    MoreThanHalfOfSnapshots,
    MoreThanHalfOfBytes,
    CoordinationBusy,
    DeadlineReached,
    Interrupted,
    InvalidPreview,
    StorageUnavailable,
    ConcurrentObjectChange,
    UnconfirmedLock,
    UnconfirmedDelete,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CleanupPreview {
    pub version: u8,
    pub bucket: String,
    pub prefix: String,
    pub policy: CleanupPolicy,
    pub observed_at_ms: i64,
    pub objects: Vec<CleanupEntry>,
    pub totals: CleanupTotals,
    pub by_reason: CleanupReasonTotals,
    pub stored: CleanupTotals,
    pub safety_stop: Option<CleanupStopReason>,
    pub(super) registrations: Option<Registrations>,
}

impl CleanupPreview {
    pub(super) fn retirement_digest(&self) -> Result<Option<String>, serde_json::Error> {
        self.objects
            .iter()
            .any(is_retired_chunk)
            .then(|| {
                serde_json::to_vec(&(&self.bucket, &self.prefix, self.policy, &self.objects))
                    .map(|encoded| super::super::checksum(&encoded))
            })
            .transpose()
    }
}

#[derive(Serialize)]
pub struct CleanupResult {
    pub status: CleanupStatus,
    pub reason: Option<CleanupStopReason>,
    pub deleted: CleanupTotals,
    pub by_reason: CleanupReasonTotals,
    pub remaining: CleanupTotals,
    pub skipped: CleanupTotals,
    pub(super) registrations: Option<Registrations>,
}

impl CleanupResult {
    pub fn stopped(status: CleanupStatus, reason: CleanupStopReason) -> Self {
        let mut result = Self::new(CleanupTotals::default());
        result.stop(status, reason);
        result
    }

    fn new(remaining: CleanupTotals) -> Self {
        Self {
            status: CleanupStatus::Complete,
            reason: None,
            deleted: CleanupTotals::default(),
            by_reason: CleanupReasonTotals::default(),
            remaining,
            skipped: CleanupTotals::default(),
            registrations: None,
        }
    }

    fn stop(&mut self, status: CleanupStatus, reason: CleanupStopReason) {
        self.status = status;
        self.reason = Some(reason);
    }

    pub fn exit_code(&self) -> i32 {
        match self.status {
            CleanupStatus::Complete => 0,
            CleanupStatus::SafetyStop => 3,
            CleanupStatus::Blocked => 4,
            CleanupStatus::TimeLimit => 5,
            CleanupStatus::Cancelled => 6,
            CleanupStatus::InvalidPreview => 2,
            CleanupStatus::StorageError | CleanupStatus::Unconfirmed => 1,
        }
    }
}

#[derive(Clone, Copy)]
pub struct CleanupTiming {
    pub lock_limit: Duration,
    pub run_limit: Duration,
}

impl Default for CleanupTiming {
    fn default() -> Self {
        Self {
            lock_limit: Duration::from_secs(60),
            run_limit: Duration::from_secs(30 * 60),
        }
    }
}

struct Snapshot {
    object: CleanupObject,
    key: ManifestKey,
    sandbox: Uuid,
    generation: NonZeroU64,
    captured_at_ms: u64,
    chunks: Vec<String>,
}

#[derive(Default)]
struct Inventory {
    snapshots: Vec<Snapshot>,
    chunks: Vec<(String, CleanupObject)>,
    retired: Retired,
    pins: HashSet<(Uuid, Uuid)>,
    self_tests: Vec<CleanupObject>,
}

struct Selected {
    objects: VecDeque<CleanupEntry>,
    stored: CleanupTotals,
    safety_stop: Option<CleanupStopReason>,
}

impl CleanupObject {
    fn listed(object: &aws_sdk_s3::types::Object, kind: CleanupKind) -> Result<Self, BackupError> {
        Ok(Self {
            key: object.key().ok_or(BackupError::Corrupt)?.to_owned(),
            etag: object
                .e_tag()
                .filter(|tag| !tag.is_empty())
                .ok_or(BackupError::Corrupt)?
                .to_owned(),
            bytes: object
                .size()
                .and_then(|size| size.try_into().ok())
                .ok_or(BackupError::Corrupt)?,
            modified_at_ms: object
                .last_modified()
                .and_then(|at| at.to_millis().ok())
                .ok_or(BackupError::Corrupt)?,
            kind,
        })
    }
}

fn cutoff(now: i64, policy: CleanupPolicy) -> i64 {
    now.saturating_sub(i64::from(policy.retention_days.get()) * ORPHAN_GRACE_MS)
}

impl Inventory {
    fn select(
        &self,
        now: i64,
        policy: CleanupPolicy,
        approved: Option<&HashSet<CleanupObject>>,
        retired_chunks: &HashMap<CleanupObject, CleanupReason>,
    ) -> Selected {
        let cutoff = cutoff(now, policy);
        let mut keep = Keep::new(now, cutoff, policy.tiered_retention);
        let mut consider = HashSet::new();
        for snapshot in &self.snapshots {
            let live = snapshot.key.source.map_or(policy.tiered_retention, |_| {
                !self.retired.contains(snapshot.sandbox, snapshot.generation)
            });
            let pinned = snapshot
                .key
                .source
                .is_some_and(|source| self.pins.contains(&(source, snapshot.key.id)));
            if !keep.register(
                snapshot.key,
                snapshot.sandbox,
                snapshot.generation,
                live,
                SnapshotTime {
                    captured_at: snapshot.captured_at_ms,
                    published_at: Some(snapshot.object.modified_at_ms),
                },
            ) && !pinned
                && approved.is_none_or(|objects| objects.contains(&snapshot.object))
            {
                consider.insert(snapshot.key);
            }
        }
        let protected = keep.retained();
        let mut objects = VecDeque::new();
        let mut refs = HashMap::<&str, Option<CleanupReason>>::new();
        let mut undisposed = HashSet::new();
        let mut live_sandboxes = HashSet::new();
        for snapshot in &self.snapshots {
            let retirement = self.retired.reason(snapshot.sandbox, snapshot.generation);
            if retirement.is_none() {
                live_sandboxes.insert(snapshot.sandbox);
            }
            let reason = if consider.contains(&snapshot.key) && !protected.contains(&snapshot.key) {
                let reason = retirement.unwrap_or(CleanupReason::RetentionSchedule);
                objects.push_back(CleanupEntry {
                    object: snapshot.object.clone(),
                    reason,
                });
                Some(reason)
            } else {
                undisposed.insert(snapshot.sandbox);
                None
            };
            for digest in &snapshot.chunks {
                refs.entry(digest.as_str())
                    .and_modify(|existing| {
                        *existing = match (*existing, reason) {
                            (Some(a), Some(b)) => Some(combine_reasons(a, b)),
                            _ => None,
                        };
                    })
                    .or_insert(reason);
            }
        }
        for (digest, object) in &self.chunks {
            if object.modified_at_ms >= now.saturating_sub(ORPHAN_GRACE_MS)
                || approved.is_some_and(|objects| !objects.contains(object))
            {
                continue;
            }
            let reason = match refs.get(digest.as_str()) {
                Some(None) => continue,
                Some(Some(reason)) => *reason,
                None => retired_chunks
                    .get(object)
                    .copied()
                    .unwrap_or(CleanupReason::RetentionSchedule),
            };
            objects.push_back(CleanupEntry {
                object: object.clone(),
                reason,
            });
        }
        for object in &self.self_tests {
            if object.modified_at_ms < cutoff
                && approved.is_none_or(|objects| objects.contains(object))
            {
                objects.push_back(CleanupEntry {
                    object: object.clone(),
                    reason: CleanupReason::Expired,
                });
            }
        }
        let stored = CleanupTotals::from_objects(
            self.snapshots
                .iter()
                .map(|s| &s.object)
                .chain(self.chunks.iter().map(|(_, object)| object))
                .chain(&self.self_tests),
        );
        let unexplained = CleanupTotals::from_objects(
            objects
                .iter()
                .filter(|entry| entry.reason == CleanupReason::RetentionSchedule)
                .map(|entry| &entry.object),
        );
        let safety_stop = if !live_sandboxes.is_subset(&undisposed) {
            Some(CleanupStopReason::LastLiveSnapshot)
        } else if unexplained.snapshots > stored.snapshots / 2 {
            Some(CleanupStopReason::MoreThanHalfOfSnapshots)
        } else if unexplained.bytes > stored.bytes / 2 {
            Some(CleanupStopReason::MoreThanHalfOfBytes)
        } else {
            None
        };
        Selected {
            objects,
            stored,
            safety_stop,
        }
    }
}

fn combine_reasons(a: CleanupReason, b: CleanupReason) -> CleanupReason {
    use CleanupReason::*;
    match (a, b) {
        (RetentionSchedule, _) | (_, RetentionSchedule) => RetentionSchedule,
        (Expired, _) | (_, Expired) => Expired,
        _ => Deleted,
    }
}

impl S3 {
    async fn inventory(&self, now: i64, policy: CleanupPolicy) -> Result<Inventory, BackupError> {
        let mut inventory = Inventory::default();
        if self.account.is_some() {
            inventory.retired = self.retired_placements(cutoff(now, policy)).await?;
            inventory.pins = self.source_pins(&inventory.retired).await?;
        }
        let mut pages = self
            .client
            .list_objects_v2()
            .bucket(&self.bucket)
            .prefix(self.manifest_prefix(None))
            .into_paginator()
            .send();
        let mut tasks = JoinSet::new();
        while let Some(page) = pages.next().await {
            let page = page.map_err(|_| BackupError::Unavailable)?;
            for listed in page.contents() {
                let object = CleanupObject::listed(listed, CleanupKind::Snapshot)?;
                let (id, source) = self
                    .parse_manifest_key(&object.key)
                    .ok_or(BackupError::Corrupt)?;
                let store = self.clone();
                tasks.spawn(async move {
                    let (manifest, read) = store.read_manifest(id, source).await?;
                    if read.etag.as_deref() != Some(&object.etag) {
                        return Err(BackupError::Busy);
                    }
                    Ok(Snapshot {
                        object,
                        key: ManifestKey { id, source },
                        sandbox: manifest.source.id,
                        generation: read.generation()?,
                        captured_at_ms: manifest.captured_at_ms,
                        chunks: manifest
                            .chunks
                            .into_iter()
                            .map(|chunk| chunk.sha256)
                            .collect(),
                    })
                });
                if tasks.len() >= INVENTORY_CONCURRENCY {
                    inventory.snapshots.push(
                        tasks
                            .join_next()
                            .await
                            .ok_or(BackupError::Unavailable)?
                            .map_err(|_| BackupError::Unavailable)??,
                    );
                }
            }
        }
        while let Some(snapshot) = tasks.join_next().await {
            inventory
                .snapshots
                .push(snapshot.map_err(|_| BackupError::Unavailable)??);
        }
        // Inventory GETs finish concurrently. Keep preview and apply ordering stable.
        inventory
            .snapshots
            .sort_unstable_by(|a, b| a.object.key.cmp(&b.object.key));
        let prefix = format!("{}{CHUNKS}", self.prefix);
        let mut pages = self
            .client
            .list_objects_v2()
            .bucket(&self.bucket)
            .prefix(&prefix)
            .into_paginator()
            .send();
        while let Some(page) = pages.next().await {
            let page = page.map_err(|_| BackupError::Unavailable)?;
            for listed in page.contents() {
                let object = CleanupObject::listed(listed, CleanupKind::Chunk)?;
                let digest = object
                    .key
                    .strip_prefix(&prefix)
                    .filter(|digest| super::super::valid_digest(digest))
                    .ok_or(BackupError::Corrupt)?
                    .to_owned();
                inventory.chunks.push((digest, object));
            }
        }
        if self.account.is_some() {
            let prefix = format!("{}{SELF_TEST}", self.prefix);
            let mut pages = self
                .client
                .list_objects_v2()
                .bucket(&self.bucket)
                .prefix(&prefix)
                .into_paginator()
                .send();
            while let Some(page) = pages.next().await {
                let page = page.map_err(|_| BackupError::Unavailable)?;
                for object in page.contents() {
                    if object
                        .key()
                        .and_then(|key| key.strip_prefix(&prefix))
                        .is_some_and(diagnostic_key)
                    {
                        inventory
                            .self_tests
                            .push(CleanupObject::listed(object, CleanupKind::SelfTest)?);
                    }
                }
            }
        }
        Ok(inventory)
    }

    pub(in crate::backup) async fn preview_gc(
        &self,
        now: i64,
        policy: CleanupPolicy,
    ) -> Result<CleanupPreview, BackupError> {
        let selection =
            self.inventory(now, policy)
                .await?
                .select(now, policy, None, &HashMap::new());
        let mut by_reason = CleanupReasonTotals::default();
        for entry in &selection.objects {
            by_reason.add(entry);
        }
        Ok(CleanupPreview {
            version: 1,
            bucket: self.bucket.clone(),
            prefix: self.prefix.clone(),
            policy,
            observed_at_ms: now,
            totals: CleanupTotals::from_objects(
                selection.objects.iter().map(|entry| &entry.object),
            ),
            objects: selection.objects.into(),
            by_reason,
            stored: selection.stored,
            safety_stop: selection.safety_stop,
            registrations: Some(self.registrations().await?),
        })
    }

    #[cfg(test)]
    pub(super) async fn apply_gc(
        &self,
        now: i64,
        preview: CleanupPreview,
        timing: CleanupTiming,
    ) -> CleanupResult {
        self.apply_gc_until(now, preview, timing, &AtomicBool::new(false))
            .await
    }

    pub(in crate::backup) async fn apply_gc_until(
        &self,
        now: i64,
        preview: CleanupPreview,
        timing: CleanupTiming,
        cancelled: &AtomicBool,
    ) -> CleanupResult {
        let mut approved: HashSet<_> = preview
            .objects
            .iter()
            .map(|entry| entry.object.clone())
            .collect();
        let mut result = CleanupResult::new(CleanupTotals::from_objects(approved.iter()));
        if preview.version != 1
            || preview.bucket != self.bucket
            || preview.prefix != self.prefix
            || preview.observed_at_ms > now
            || approved.len() != preview.objects.len()
            || preview
                .objects
                .iter()
                .map(|entry| &entry.object.key)
                .collect::<HashSet<_>>()
                .len()
                != approved.len()
            || timing.lock_limit < Duration::from_secs(3)
            || timing.run_limit.is_zero()
        {
            result.stop(
                CleanupStatus::InvalidPreview,
                CleanupStopReason::InvalidPreview,
            );
            return result;
        }

        let retirement_digest = match preview.retirement_digest() {
            Ok(digest) => digest,
            Err(_) => {
                result.stop(
                    CleanupStatus::InvalidPreview,
                    CleanupStopReason::InvalidPreview,
                );
                return result;
            }
        };
        let total_deadline = Instant::now() + timing.run_limit;
        let mut session: Option<(Uuid, Selected)> = None;
        let mut retired_chunks = HashMap::new();
        let key = format!("{}{COORDINATION}", self.prefix);
        while !approved.is_empty()
            && Instant::now() < total_deadline
            && !cancelled.load(Ordering::Acquire)
        {
            let (coordination, _) =
                match timeout_at(total_deadline, self.read_coordination(&key)).await {
                    Ok(Ok(observed)) => observed,
                    Ok(Err(_)) => {
                        result.stop(
                            CleanupStatus::StorageError,
                            CleanupStopReason::StorageUnavailable,
                        );
                        return result;
                    }
                    Err(_) => break,
                };
            if coordination.gc.is_some() || !coordination.transfers.is_empty() {
                result.registrations = Some(coordination.observed(now as u64));
                sleep_until_next_batch(total_deadline).await;
                continue;
            }
            result.registrations = None;
            let revision = coordination.revision;
            let retired_attested = retirement_digest
                .as_ref()
                .is_some_and(|digest| coordination.has_cleanup_proof(digest));
            if retired_attested {
                for entry in preview
                    .objects
                    .iter()
                    .filter(|entry| is_retired_chunk(entry) && approved.contains(&entry.object))
                {
                    retired_chunks.insert(entry.object.clone(), entry.reason);
                }
            }
            if !session
                .as_ref()
                .is_some_and(|(expected, _)| *expected == revision)
            {
                let inventory =
                    match timeout_at(total_deadline, self.inventory(now, preview.policy)).await {
                        Ok(Ok(inventory)) => inventory,
                        Ok(Err(BackupError::Busy)) => continue,
                        Ok(Err(_)) => {
                            result.stop(
                                CleanupStatus::StorageError,
                                CleanupStopReason::StorageUnavailable,
                            );
                            return result;
                        }
                        Err(_) => break,
                    };
                session = Some((
                    revision,
                    inventory.select(now, preview.policy, Some(&approved), &retired_chunks),
                ));
            }
            let (_, selection) = session.as_mut().expect("inventory selected");
            let start = Instant::now();
            let end = (start + timing.lock_limit).min(total_deadline);
            let window = end.saturating_duration_since(start);
            let release_margin = (window / 3).min(OP_TIMEOUT);
            let work_end = end - release_margin;
            if work_end <= Instant::now() || cancelled.load(Ordering::Acquire) {
                break;
            }
            // Persist only explanations recomputed from live manifests. A later
            // replay may find those manifests already deleted and their chunks
            // orphaned. The exact preview digest binds that prior proof.
            let certify = retirement_digest.as_deref().filter(|_| {
                !retired_attested
                    && selection.safety_stop.is_none()
                    && valid_retirement_claims(&preview, selection)
            });
            let acquired = timeout_at(
                work_end,
                self.acquire_at(true, None, Some(revision), certify),
            )
            .await;
            let mut guard = match acquired {
                Ok(Ok(guard)) => guard,
                Ok(Err(BackupError::Busy)) => {
                    session = None;
                    sleep_until_next_batch(total_deadline).await;
                    continue;
                }
                _ => {
                    result.stop(
                        CleanupStatus::Unconfirmed,
                        CleanupStopReason::UnconfirmedLock,
                    );
                    return result;
                }
            };

            if let Some(reason) = selection.safety_stop {
                result.stop(CleanupStatus::SafetyStop, reason);
            } else {
                // Only after the revision has been verified under the lock can
                // we discard stale approvals and remember retired chunk provenance.
                let selected: HashSet<_> = selection
                    .objects
                    .iter()
                    .map(|entry| &entry.object)
                    .collect();
                approved.retain(|object| {
                    if selected.contains(object) {
                        true
                    } else {
                        result.remaining.remove(object);
                        result.skipped.add(object);
                        false
                    }
                });
                for entry in &selection.objects {
                    if entry.object.kind == CleanupKind::Chunk
                        && entry.reason != CleanupReason::RetentionSchedule
                    {
                        retired_chunks.insert(entry.object.clone(), entry.reason);
                    }
                }

                let operation_window = (window / 4).min(Duration::from_secs(5));
                for _ in 0..BATCH_OBJECTS {
                    let Some(entry) = selection.objects.front() else {
                        break;
                    };
                    let deadline = Instant::now() + operation_window;
                    if deadline >= work_end || cancelled.load(Ordering::Acquire) {
                        break;
                    }
                    match timeout_at(deadline, guard.delete_approved(&entry.object)).await {
                        Ok(Ok(true)) => {
                            approved.remove(&entry.object);
                            result.remaining.remove(&entry.object);
                            result.deleted.add(&entry.object);
                            result.by_reason.add(entry);
                            selection.objects.pop_front();
                        }
                        Ok(Ok(false)) => {
                            result.stop(
                                CleanupStatus::StorageError,
                                CleanupStopReason::ConcurrentObjectChange,
                            );
                            break;
                        }
                        Ok(Err(error)) => {
                            result.stop(
                                if guard.unresolved_write {
                                    CleanupStatus::Unconfirmed
                                } else {
                                    CleanupStatus::StorageError
                                },
                                if guard.unresolved_write {
                                    CleanupStopReason::UnconfirmedDelete
                                } else {
                                    CleanupStopReason::StorageUnavailable
                                },
                            );
                            tracing::warn!(?error, "backup cleanup delete failed");
                            break;
                        }
                        Err(_) => {
                            guard.unresolved_write = true;
                            result.stop(
                                CleanupStatus::Unconfirmed,
                                CleanupStopReason::UnconfirmedDelete,
                            );
                            break;
                        }
                    }
                }
            }

            match timeout_at(end, guard.release_revision()).await {
                Ok(Ok(released)) => {
                    if let Some((expected, _)) = &mut session {
                        *expected = released;
                    }
                }
                _ if result.status == CleanupStatus::Unconfirmed
                    || result.status == CleanupStatus::SafetyStop => {}
                _ => result.stop(
                    CleanupStatus::Unconfirmed,
                    CleanupStopReason::UnconfirmedLock,
                ),
            }
            if result.status != CleanupStatus::Complete || approved.is_empty() {
                return result;
            }
            sleep_until_next_batch(total_deadline).await;
        }
        if !approved.is_empty() {
            if cancelled.load(Ordering::Acquire) {
                result.stop(CleanupStatus::Cancelled, CleanupStopReason::Interrupted);
            } else if result.registrations.is_some() {
                result.stop(CleanupStatus::Blocked, CleanupStopReason::CoordinationBusy);
            } else {
                result.stop(CleanupStatus::TimeLimit, CleanupStopReason::DeadlineReached);
            }
        }
        result
    }
}

fn diagnostic_key(key: &str) -> bool {
    let Some((host, path)) = key.split_once('/') else {
        return false;
    };
    if !crate::runtime::hosted::identifier(host) {
        return false;
    }
    match path.split_once('/') {
        None => matches!(path, SELF_TEST_MANIFEST | SELF_TEST_CHUNK),
        Some((attempt, name)) => {
            canonical::<Uuid>(attempt).is_some()
                && matches!(name, SELF_TEST_MANIFEST | SELF_TEST_CHUNK | "pending")
        }
    }
}

fn is_retired_chunk(entry: &CleanupEntry) -> bool {
    entry.object.kind == CleanupKind::Chunk && entry.reason != CleanupReason::RetentionSchedule
}

fn valid_retirement_claims(preview: &CleanupPreview, selection: &Selected) -> bool {
    let verified: HashMap<_, _> = selection
        .objects
        .iter()
        .filter(|entry| is_retired_chunk(entry))
        .map(|entry| (&entry.object, entry.reason))
        .collect();
    preview
        .objects
        .iter()
        .filter(|entry| is_retired_chunk(entry))
        .all(|entry| verified.get(&entry.object) == Some(&entry.reason))
}

impl Coordination {
    fn has_cleanup_proof(&self, digest: &str) -> bool {
        self.extra
            .get(PROOF_FIELD)
            .and_then(serde_json::Value::as_array)
            .is_some_and(|entries| entries.iter().any(|entry| entry.as_str() == Some(digest)))
    }

    pub(super) fn remember_cleanup_proof(&mut self, digest: &str) {
        let entries = self
            .extra
            .entry(PROOF_FIELD.to_owned())
            .or_insert_with(|| serde_json::json!([]));
        if let Some(entries) = entries.as_array_mut() {
            entries.retain(|entry| entry.as_str() != Some(digest));
            entries.push(serde_json::json!(digest));
            if entries.len() > PROOF_LIMIT {
                entries.drain(..entries.len() - PROOF_LIMIT);
            }
        }
    }

    fn observed(self, now: u64) -> Registrations {
        Registrations {
            gc: self.gc.map(|entry| entry.observed(now)),
            transfers: self
                .transfers
                .into_iter()
                .map(|entry| entry.observed(now))
                .collect(),
        }
    }
}

impl Guard<'_> {
    pub(super) async fn delete_approved(
        &mut self,
        object: &CleanupObject,
    ) -> Result<bool, BackupError> {
        let request = self
            .store
            .client
            .delete_object()
            .bucket(&self.store.bucket)
            .key(&object.key)
            .if_match(&object.etag)
            .customize()
            .config_override(single_attempt());
        let result = match request.send().await {
            Ok(_) => Ok(true),
            Err(error)
                if error
                    .raw_response()
                    .is_some_and(|response| response.status().as_u16() == 412) =>
            {
                Ok(false)
            }
            Err(error) => Err(MutationError::from_response(
                error
                    .as_service_error()
                    .and_then(|_| error.raw_response())
                    .map(|response| response.status().as_u16()),
            )),
        };
        self.finish_mutation(result)
    }
}

async fn sleep_until_next_batch(deadline: Instant) {
    let _ = timeout_at(deadline, sleep(TRANSFER_WINDOW)).await;
}

#[cfg(test)]
pub(super) struct TestGcReport {
    pub(super) expired_manifests: u64,
    pub(super) unreferenced_chunks: u64,
    pub(super) registrations: Option<Registrations>,
    pub(super) status: CleanupStatus,
}

#[cfg(test)]
impl S3 {
    pub(super) async fn gc(
        &self,
        now: i64,
        retention_days: u16,
        apply: bool,
    ) -> Result<TestGcReport, BackupError> {
        let policy = CleanupPolicy {
            retention_days: NonZeroU16::new(retention_days).unwrap(),
            tiered_retention: false,
        };
        let preview = self.preview_gc(now, policy).await?;
        if !apply {
            return Ok(TestGcReport {
                expired_manifests: preview.totals.snapshots,
                unreferenced_chunks: preview.totals.chunks,
                registrations: preview.registrations,
                status: CleanupStatus::Complete,
            });
        }
        if preview
            .registrations
            .as_ref()
            .is_some_and(|r| r.gc.is_some() || !r.transfers.is_empty())
        {
            return Err(BackupError::Busy);
        }
        let report = self.apply_gc(now, preview, CleanupTiming::default()).await;
        assert!(matches!(
            report.status,
            CleanupStatus::Complete | CleanupStatus::SafetyStop
        ));
        Ok(TestGcReport {
            expired_manifests: report.deleted.snapshots,
            unreferenced_chunks: report.deleted.chunks,
            registrations: report.registrations,
            status: report.status,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_unattributed_orphans_trip_the_byte_stop_without_snapshot_deletions() {
        let digest = "a".repeat(64);
        let inventory = Inventory {
            chunks: vec![(
                digest.clone(),
                CleanupObject {
                    key: format!("backup/v1/chunks/{digest}"),
                    etag: "object".into(),
                    bytes: 100,
                    modified_at_ms: 1,
                    kind: CleanupKind::Chunk,
                },
            )],
            ..Default::default()
        };
        let policy = CleanupPolicy {
            retention_days: NonZeroU16::MIN,
            tiered_retention: false,
        };
        let selected = inventory.select(2 * ORPHAN_GRACE_MS, policy, None, &HashMap::new());
        assert_eq!(
            selected.safety_stop,
            Some(CleanupStopReason::MoreThanHalfOfBytes)
        );
    }
}
