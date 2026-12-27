//! A cleanup batch validates an optimistic inventory against the transfer revision.

use super::{
    retention::{Keep, ManifestKey, SnapshotTime},
    self_test::{SELF_TEST, SELF_TEST_CHUNK, SELF_TEST_LEASE, SELF_TEST_MANIFEST},
    *,
};
use serde::{Deserialize, Serialize};
use std::{
    borrow::Cow,
    collections::VecDeque,
    num::NonZeroU16,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::{
    task::JoinSet,
    time::{Instant, sleep, timeout_at},
};

const SELF_TEST_RETENTION_MS: i64 = 24 * 60 * 60 * 1000;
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
    PreviewTooLarge,
    PreviewDigestMismatch,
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
    #[serde(skip)]
    allow_threshold_override: bool,
}

impl CleanupPreview {
    /// An override applies to the exact bytes the operator reviewed.
    pub fn from_json(bytes: &[u8], digest: Option<&str>) -> Result<Self, CleanupStopReason> {
        let mut preview: Self =
            serde_json::from_slice(bytes).map_err(|_| CleanupStopReason::InvalidPreview)?;
        if let Some(digest) = digest {
            if super::super::checksum(bytes) != digest {
                return Err(CleanupStopReason::PreviewDigestMismatch);
            }
            preview.allow_threshold_override = true;
        }
        Ok(preview)
    }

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
    header: SnapshotHeader,
    sandbox: Uuid,
    references: CachedReferences,
}

enum CachedReferences {
    Inline(Box<[[u8; 32]]>),
    File {
        path: tempfile::TempPath,
        checksum: ring::digest::Digest,
    },
}

impl CachedReferences {
    async fn save(directory: &std::path::Path, manifest: &Manifest) -> Result<Self, BackupError> {
        let digests = manifest
            .chunks
            .iter()
            .map(|chunk| compact_digest(&chunk.sha256).ok_or(BackupError::Corrupt))
            .collect::<Result<Vec<_>, _>>()?;
        // Bound in-memory data per snapshot. Small manifests avoid a file
        // and a blocking filesystem operation on each inventory refresh.
        if digests.len() <= 8 {
            return Ok(Self::Inline(digests.into_boxed_slice()));
        }
        let packed: Vec<_> = digests.into_iter().flatten().collect();
        let checksum = ring::digest::digest(&ring::digest::SHA256, &packed);
        let path = tempfile::NamedTempFile::new_in(directory)
            .map_err(|_| BackupError::Unavailable)?
            .into_temp_path();
        tokio::fs::write(&path, packed)
            .await
            .map_err(|_| BackupError::Unavailable)?;
        Ok(Self::File { path, checksum })
    }

    async fn read(&self) -> Result<Cow<'_, [[u8; 32]]>, BackupError> {
        match self {
            Self::Inline(digests) => Ok(Cow::Borrowed(digests)),
            Self::File { path, checksum } => {
                let packed = tokio::fs::read(path)
                    .await
                    .map_err(|_| BackupError::Unavailable)?;
                if ring::digest::digest(&ring::digest::SHA256, &packed).as_ref()
                    != checksum.as_ref()
                {
                    return Err(BackupError::Corrupt);
                }
                let (digests, remainder) = packed.as_chunks::<32>();
                if !remainder.is_empty() {
                    return Err(BackupError::Corrupt);
                }
                Ok(Cow::Owned(digests.to_vec()))
            }
        }
    }
}

struct ManifestCache {
    directory: tempfile::TempDir,
    entries: HashMap<CleanupObject, Arc<Snapshot>>,
}

impl ManifestCache {
    fn new() -> Result<Self, BackupError> {
        Ok(Self {
            directory: tempfile::tempdir().map_err(|_| BackupError::Unavailable)?,
            entries: HashMap::new(),
        })
    }

    fn remember(&mut self, snapshot: Snapshot) -> Arc<Snapshot> {
        let snapshot = Arc::new(snapshot);
        self.entries
            .insert(snapshot.object.clone(), snapshot.clone());
        snapshot
    }
}

#[derive(Default)]
struct Inventory {
    snapshots: Vec<Arc<Snapshot>>,
    chunks: Vec<([u8; 32], CleanupObject)>,
    retired: Retired,
    pins: HashSet<(Uuid, Uuid)>,
    self_tests: Vec<CleanupObject>,
}

struct Selected {
    objects: VecDeque<CleanupEntry>,
    stored: CleanupTotals,
    safety_stop: Option<CleanupStopReason>,
    explained_chunks: HashMap<CleanupObject, CleanupReason>,
}

#[derive(Clone, Copy)]
struct SelectedReference {
    reason: CleanupReason,
    explained: bool,
}

#[derive(Clone, Copy)]
enum ChunkReferences {
    Unreferenced,
    Kept,
    Candidate(SelectedReference),
}

impl CleanupObject {
    pub(super) fn listed(
        object: &aws_sdk_s3::types::Object,
        kind: CleanupKind,
    ) -> Result<Self, BackupError> {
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
    async fn select(
        &self,
        now: i64,
        policy: CleanupPolicy,
        approved: Option<&HashSet<CleanupObject>>,
        explained_chunks: &HashMap<CleanupObject, CleanupReason>,
    ) -> Result<Selected, BackupError> {
        let cutoff = cutoff(now, policy);
        let mut keep = Keep::new(now, cutoff, policy.tiered_retention);
        let mut consider = HashSet::new();
        for snapshot in &self.snapshots {
            let header = &snapshot.header;
            let key = ManifestKey {
                id: header.id,
                source: header.source,
            };
            let live = !self.retired.contains(snapshot.sandbox, header.generation);
            let pinned = header
                .source
                .is_some_and(|source| self.pins.contains(&(source, header.id)));
            if !keep.register(
                key,
                snapshot.sandbox,
                header.generation,
                live,
                SnapshotTime {
                    captured_at: header.captured_at,
                    published_at: Some(header.published_at),
                },
            ) && !pinned
                && approved.is_none_or(|objects| objects.contains(&snapshot.object))
            {
                consider.insert(key);
            }
        }
        let protected = keep.retained();
        let deleting = |snapshot: &Snapshot| {
            let key = ManifestKey {
                id: snapshot.header.id,
                source: snapshot.header.source,
            };
            consider.contains(&key) && !protected.contains(&key)
        };
        let mut newest_kept = HashMap::new();
        for snapshot in self.snapshots.iter().filter(|snapshot| !deleting(snapshot)) {
            let header = &snapshot.header;
            let order = (header.published_at, header.captured_at, header.id);
            newest_kept
                .entry((snapshot.sandbox, header.generation))
                .and_modify(|newest| *newest = std::cmp::max(*newest, order))
                .or_insert(order);
        }
        let mut objects = VecDeque::new();
        let mut refs: HashMap<_, _> = self
            .chunks
            .iter()
            .map(|(digest, _)| (*digest, ChunkReferences::Unreferenced))
            .collect();
        let mut unexplained = CleanupTotals::default();
        let mut undisposed = HashSet::new();
        let mut live_sandboxes = HashSet::new();
        for snapshot in &self.snapshots {
            let header = &snapshot.header;
            let retirement = self.retired.reason(snapshot.sandbox, header.generation);
            if retirement.is_none() {
                live_sandboxes.insert(snapshot.sandbox);
            }
            let reference = if deleting(snapshot) {
                let reason = retirement.unwrap_or(CleanupReason::RetentionSchedule);
                let order = (header.published_at, header.captured_at, header.id);
                let explained = retirement.is_some()
                    || newest_kept
                        .get(&(snapshot.sandbox, header.generation))
                        .is_some_and(|newest| *newest > order);
                if !explained {
                    unexplained.add(&snapshot.object);
                }
                objects.push_back(CleanupEntry {
                    object: snapshot.object.clone(),
                    reason,
                });
                Some(SelectedReference { reason, explained })
            } else {
                undisposed.insert(snapshot.sandbox);
                None
            };
            let digests = snapshot.references.read().await?;
            for &digest in digests.iter() {
                let Some(existing) = refs.get_mut(&digest) else {
                    continue;
                };
                *existing = match (*existing, reference) {
                    (_, None) | (ChunkReferences::Kept, _) => ChunkReferences::Kept,
                    (ChunkReferences::Unreferenced, Some(reference)) => {
                        ChunkReferences::Candidate(reference)
                    }
                    (ChunkReferences::Candidate(a), Some(b)) => {
                        ChunkReferences::Candidate(SelectedReference {
                            reason: combine_reasons(a.reason, b.reason),
                            explained: a.explained && b.explained,
                        })
                    }
                };
            }
        }
        let mut attributed = HashMap::new();
        for (digest, object) in &self.chunks {
            if object.modified_at_ms >= now.saturating_sub(ORPHAN_GRACE_MS)
                || approved.is_some_and(|objects| !objects.contains(object))
            {
                continue;
            }
            let reference = match refs[digest] {
                ChunkReferences::Kept => continue,
                ChunkReferences::Candidate(reference) => reference,
                ChunkReferences::Unreferenced => match explained_chunks.get(object) {
                    Some(&reason) => SelectedReference {
                        reason,
                        explained: true,
                    },
                    None => SelectedReference {
                        reason: CleanupReason::RetentionSchedule,
                        explained: false,
                    },
                },
            };
            if reference.explained {
                attributed.insert(object.clone(), reference.reason);
            } else {
                unexplained.add(object);
            }
            objects.push_back(CleanupEntry {
                object: object.clone(),
                reason: reference.reason,
            });
        }
        for object in &self.self_tests {
            if object.modified_at_ms < now.saturating_sub(SELF_TEST_RETENTION_MS)
                && approved.is_none_or(|objects| objects.contains(object))
            {
                objects.push_back(CleanupEntry {
                    object: object.clone(),
                    reason: CleanupReason::Expired,
                });
            }
        }
        let backup_totals = CleanupTotals::from_objects(
            self.snapshots
                .iter()
                .map(|s| &s.object)
                .chain(self.chunks.iter().map(|(_, object)| object)),
        );
        let mut stored = backup_totals;
        for object in &self.self_tests {
            stored.add(object);
        }
        let safety_stop = cleanup_safety_stop(
            live_sandboxes.is_subset(&undisposed),
            backup_totals,
            unexplained,
        );
        Ok(Selected {
            objects,
            stored,
            safety_stop,
            explained_chunks: attributed,
        })
    }
}

fn cleanup_safety_stop(
    all_live_sandboxes_retained: bool,
    stored: CleanupTotals,
    unexplained: CleanupTotals,
) -> Option<CleanupStopReason> {
    if !all_live_sandboxes_retained {
        Some(CleanupStopReason::LastLiveSnapshot)
    } else if unexplained.snapshots > stored.snapshots / 2 {
        Some(CleanupStopReason::MoreThanHalfOfSnapshots)
    } else if unexplained.bytes > stored.bytes / 2 {
        Some(CleanupStopReason::MoreThanHalfOfBytes)
    } else {
        None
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
    async fn inventory(
        &self,
        now: i64,
        policy: CleanupPolicy,
        cache: &mut ManifestCache,
    ) -> Result<Inventory, BackupError> {
        let mut inventory = Inventory {
            retired: self.retired_placements(cutoff(now, policy)).await?,
            ..Inventory::default()
        };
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
                if let Some(snapshot) = cache.entries.get(&object) {
                    inventory.snapshots.push(snapshot.clone());
                    continue;
                }
                let listed = listed.clone();
                let store = self.clone();
                let directory = cache.directory.path().to_owned();
                tasks.spawn(async move {
                    let (header, manifest) = store.listed_snapshot(&listed).await?;
                    // Keep only one packed manifest per worker in memory. A
                    // changed coordination revision can reuse files whose
                    // exact object versions still appear in the next listing.
                    let references = CachedReferences::save(&directory, &manifest).await?;
                    Ok(Snapshot {
                        object,
                        header,
                        sandbox: manifest.source.id,
                        references,
                    })
                });
                if tasks.len() >= INVENTORY_CONCURRENCY {
                    let snapshot = tasks
                        .join_next()
                        .await
                        .ok_or(BackupError::Unavailable)?
                        .map_err(|_| BackupError::Unavailable)??;
                    inventory.snapshots.push(cache.remember(snapshot));
                }
            }
        }
        while let Some(snapshot) = tasks.join_next().await {
            inventory
                .snapshots
                .push(cache.remember(snapshot.map_err(|_| BackupError::Unavailable)??));
        }
        let observed: HashSet<_> = inventory
            .snapshots
            .iter()
            .map(|snapshot| &snapshot.object)
            .collect();
        cache.entries.retain(|object, _| observed.contains(object));
        if self.account.is_some() {
            for snapshot in &inventory.snapshots {
                inventory.retired.check_upload(&snapshot.header);
            }
            inventory.pins = self.source_pins(&inventory.retired).await?;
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
                    .and_then(compact_digest)
                    .ok_or(BackupError::Corrupt)?;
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
        let selection = self
            .inventory(now, policy, &mut ManifestCache::new()?)
            .await?
            .select(now, policy, None, &HashMap::new())
            .await?;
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
            allow_threshold_override: false,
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
        let Ok(mut cache) = ManifestCache::new() else {
            result.stop(
                CleanupStatus::StorageError,
                CleanupStopReason::StorageUnavailable,
            );
            return result;
        };
        let total_deadline = Instant::now() + timing.run_limit;
        let mut session: Option<(Uuid, Selected)> = None;
        let mut explained_chunks = HashMap::new();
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
                    explained_chunks.insert(entry.object.clone(), entry.reason);
                }
            }
            if !session
                .as_ref()
                .is_some_and(|(expected, _)| *expected == revision)
            {
                let selection = timeout_at(total_deadline, async {
                    let inventory = self.inventory(now, preview.policy, &mut cache).await?;
                    inventory
                        .select(now, preview.policy, Some(&approved), &explained_chunks)
                        .await
                })
                .await;
                session = match selection {
                    Ok(Ok(selection)) => Some((revision, selection)),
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
            let safety_stop = selection.safety_stop.filter(|reason| {
                *reason == CleanupStopReason::LastLiveSnapshot || !preview.allow_threshold_override
            });
            let certify = retirement_digest.as_deref().filter(|_| {
                !retired_attested
                    && safety_stop.is_none()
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

            if let Some(reason) = safety_stop {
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
                explained_chunks.extend(selection.explained_chunks.drain());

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
        None => matches!(path, SELF_TEST_MANIFEST | SELF_TEST_CHUNK | SELF_TEST_LEASE),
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
        let totals = CleanupTotals {
            bytes: 100,
            ..Default::default()
        };
        assert_eq!(
            cleanup_safety_stop(true, totals, totals),
            Some(CleanupStopReason::MoreThanHalfOfBytes)
        );
    }

    #[tokio::test]
    async fn daily_cleanups_keep_a_fleet_on_schedule_after_missed_runs_and_idle_days() {
        const PER_DAY: u64 = 24 * 12;
        const INTERVAL_MS: i64 = 5 * 60 * 1000;
        for (days, tiered_retention) in [(7, true), (7, false), (1, false)] {
            let policy = CleanupPolicy {
                retention_days: NonZeroU16::new(days).unwrap(),
                tiered_retention,
            };
            let sandboxes = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
            let mut inventory = Inventory::default();
            let mut deleted = 0;
            let mut cleanups = 0;
            let mut latest = HashMap::new();
            // Every sandbox becomes idle for longer than the retention
            // period. Two pairs of missed cleanups let snapshots accumulate.
            for day in 0..30u64 {
                let start = (day as i64 + 1) * ORPHAN_GRACE_MS;
                for (index, &sandbox) in sandboxes.iter().enumerate() {
                    if day >= 19 + index as u64 {
                        continue;
                    }
                    for tick in 0..PER_DAY {
                        let timestamp = start + tick as i64 * INTERVAL_MS;
                        let id = Uuid::from_u128(
                            1 + index as u128 * 100_000 + (day * PER_DAY + tick) as u128,
                        );
                        latest.insert(sandbox, id);
                        inventory.snapshots.push(Arc::new(Snapshot {
                            object: CleanupObject {
                                key: format!("manifests/{sandbox}/{id}.json"),
                                etag: id.to_string(),
                                bytes: 100,
                                modified_at_ms: timestamp,
                                kind: CleanupKind::Snapshot,
                            },
                            header: SnapshotHeader {
                                id,
                                source: (index != 0).then_some(sandbox),
                                generation: INITIAL_GENERATION,
                                captured_at: timestamp as u64,
                                published_at: timestamp,
                            },
                            sandbox,
                            references: CachedReferences::Inline(Box::default()),
                        }));
                    }
                }
                if matches!(day, 8 | 9 | 15 | 16) {
                    continue;
                }
                let selected = inventory
                    .select(start + ORPHAN_GRACE_MS, policy, None, &HashMap::new())
                    .await
                    .unwrap();
                assert_eq!(selected.safety_stop, None, "day {day}, {policy:?}");
                let deleting: HashSet<_> =
                    selected.objects.iter().map(|entry| &entry.object).collect();
                deleted += deleting.len();
                inventory
                    .snapshots
                    .retain(|snapshot| !deleting.contains(&snapshot.object));
                for id in latest.values() {
                    assert!(
                        inventory
                            .snapshots
                            .iter()
                            .any(|snapshot| snapshot.header.id == *id)
                    );
                }
                cleanups += 1;
            }
            assert_eq!(cleanups, 26);
            assert!(deleted > 15_000);
            assert_eq!(inventory.snapshots.len(), sandboxes.len());
        }
    }

    #[test]
    fn retirement_proof_requires_an_observed_explanation_for_each_claim() {
        let object = CleanupObject {
            key: "chunks/unattributed".into(),
            etag: "unchanged".into(),
            bytes: 1,
            modified_at_ms: 0,
            kind: CleanupKind::Chunk,
        };
        let entry = CleanupEntry {
            object,
            reason: CleanupReason::Deleted,
        };
        let preview = CleanupPreview {
            version: 1,
            bucket: "fixture".into(),
            prefix: "fixture/".into(),
            policy: CleanupPolicy {
                retention_days: NonZeroU16::MIN,
                tiered_retention: false,
            },
            observed_at_ms: 1,
            totals: CleanupTotals::default(),
            objects: vec![entry.clone()],
            by_reason: CleanupReasonTotals::default(),
            stored: CleanupTotals::default(),
            safety_stop: None,
            registrations: None,
            allow_threshold_override: false,
        };
        let mut selected = Selected {
            objects: VecDeque::from([CleanupEntry {
                reason: CleanupReason::RetentionSchedule,
                ..entry
            }]),
            stored: CleanupTotals::default(),
            safety_stop: None,
            explained_chunks: HashMap::new(),
        };
        assert!(!valid_retirement_claims(&preview, &selected));
        selected.objects[0].reason = CleanupReason::Deleted;
        assert!(valid_retirement_claims(&preview, &selected));
    }
}
