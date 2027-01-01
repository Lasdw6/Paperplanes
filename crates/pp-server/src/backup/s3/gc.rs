//! A cleanup batch validates an optimistic inventory against the transfer revision.

use super::{
    retention::{Keep, ManifestKey, SnapshotTime},
    self_test::{SELF_TEST, SELF_TEST_CHUNK, SELF_TEST_LEASE, SELF_TEST_MANIFEST},
    *,
};
use serde::{Deserialize, Serialize};
use sleep_copies::{Removal, SleepCopy, SleepFile};
use std::{
    borrow::Cow,
    collections::VecDeque,
    fs::{self, File},
    num::NonZeroU16,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::{
    task::JoinSet,
    time::{Instant, sleep, timeout_at},
};

mod sleep_copies;
pub use sleep_copies::SLEEP_STORAGE_VERSION;

const SELF_TEST_RETENTION_MS: i64 = 24 * 60 * 60 * 1000;
const INVENTORY_CONCURRENCY: usize = 16;
pub(super) const BATCH_OBJECTS: usize = 128;
const DELETE_CONCURRENCY: usize = 8;
const PROOF_FIELD: &str = "cleanup_retirement_proofs";
const PROOF_LIMIT: usize = 8;
const WAITING_FIELD: &str = "cleanup_waiting_until_ms";
const WAITING_MS: u64 = 5_000;
const WAITING_CLOCK_SKEW_MS: u64 = 30_000;
const FORCE_AFTER: usize = 3;
use super::publication_history::Watermark;
const LEGACY_POLICY_FIELD: &str = "last_cleanup_policy";
const POLICY_KEY: &str = "maintenance/cleanup-policy.json";
pub(super) const CLEANUP_STARTED: &str = "maintenance/cleanup-started";
const CHUNK_JOURNAL: &str = "maintenance/cleanup-chunks-v1.json";
const CHUNK_JOURNAL_LIMIT: usize = 32 * 1024 * 1024;
const MAX_PREVIEW_OBJECTS: usize = 65_536;
const MAX_PREVIEW_ORPHANS: usize = 8_192;
/// S3 refuses deletes 15 minutes after the lock was taken.
const LONGEST_LOCK: Duration = Duration::from_secs(10 * 60);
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
    Sleep,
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
    /// Left out without sleeping sandboxes, so an older manager can read the rest.
    #[serde(default, skip_serializing_if = "none")]
    pub sleep_objects: u64,
    pub bytes: u64,
}

fn none(count: &u64) -> bool {
    *count == 0
}

impl CleanupTotals {
    fn add(&mut self, object: &CleanupObject) {
        match object.kind {
            CleanupKind::Snapshot => self.snapshots += 1,
            CleanupKind::Chunk => self.chunks += 1,
            CleanupKind::SelfTest => self.self_test_objects += 1,
            CleanupKind::Sleep => self.sleep_objects += 1,
        }
        self.bytes = self.bytes.saturating_add(object.bytes);
    }

    fn remove(&mut self, object: &CleanupObject) {
        match object.kind {
            CleanupKind::Snapshot => self.snapshots -= 1,
            CleanupKind::Chunk => self.chunks -= 1,
            CleanupKind::SelfTest => self.self_test_objects -= 1,
            CleanupKind::Sleep => self.sleep_objects -= 1,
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
    RetentionPolicyChanged,
    CoordinationBusy,
    DeadlineReached,
    InventoryScanTimeout,
    Interrupted,
    InvalidPreview,
    PreviewTooLarge,
    PreviewDigestMismatch,
    StorageUnavailable,
    ConcurrentObjectChange,
    UnconfirmedLock,
    UnconfirmedDelete,
    /// Eight interrupted cleanups may still delete something. Their deletes expire after
    /// 24 hours, and then cleanup goes on.
    TooManyUnfinishedCleanups,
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
    #[serde(default)]
    pub more_remaining: bool,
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
    pub more_remaining: bool,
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
            more_remaining: remaining != CleanupTotals::default(),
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
    _lease: File,
    directory: tempfile::TempDir,
    entries: HashMap<CleanupObject, Arc<Snapshot>>,
    sleep_files: HashMap<CleanupObject, Arc<SleepFile>>,
}

impl ManifestCache {
    fn new() -> Result<Self, BackupError> {
        let data = std::env::var_os("PP_BACKUP_DATA_DIR")
            .map(PathBuf::from)
            .map_or_else(std::env::current_dir, Ok)
            .map_err(|_| BackupError::Unavailable)?;
        Self::in_data_dir(data).map_err(|error| {
            tracing::error!(%error, "could not open backup manifest cache");
            BackupError::Unavailable
        })
    }

    fn in_data_dir(data: PathBuf) -> std::io::Result<Self> {
        let root = data.join(".paperplanes-backup-cache");
        fs::create_dir_all(&root)?;
        let allocator = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(root.join("allocator.lock"))?;
        allocator.lock()?;
        for entry in fs::read_dir(&root)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir()
                || !entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("inventory-")
            {
                continue;
            }
            let path = entry.path();
            match File::options()
                .read(true)
                .write(true)
                .open(path.join("lease"))
            {
                Ok(lease) => match lease.try_lock() {
                    Ok(()) => {
                        drop(lease);
                        remove_cache_directory(&path)?;
                    }
                    Err(std::fs::TryLockError::WouldBlock) => {}
                    Err(std::fs::TryLockError::Error(error)) => return Err(error),
                },
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    remove_cache_directory(&path)?
                }
                Err(error) => return Err(error),
            }
        }
        let directory = tempfile::Builder::new()
            .prefix("inventory-")
            .tempdir_in(&root)?;
        let lease = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(directory.path().join("lease"))?;
        lease.lock()?;
        Ok(Self {
            _lease: lease,
            directory,
            entries: HashMap::new(),
            sleep_files: HashMap::new(),
        })
    }

    fn cached(&self, object: &CleanupObject) -> Option<Arc<Snapshot>> {
        self.entries.get(object).cloned()
    }

    fn remember(&mut self, snapshot: Snapshot) -> Arc<Snapshot> {
        let snapshot = Arc::new(snapshot);
        self.entries
            .insert(snapshot.object.clone(), snapshot.clone());
        snapshot
    }
}

fn remove_cache_directory(path: &std::path::Path) -> std::io::Result<()> {
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

#[derive(Default)]
struct Inventory {
    snapshots: Vec<Arc<Snapshot>>,
    chunks: Vec<([u8; 32], CleanupObject)>,
    retired: Retired,
    pins: HashSet<(Uuid, Uuid)>,
    self_tests: Vec<CleanupObject>,
    sleep: Vec<SleepCopy>,
    /// Like `retired`, without the days that backups are kept after a delete.
    ended: Retired,
}

struct CleanupSession {
    revision: Uuid,
    watermark: Option<Watermark>,
    selection: Selected,
    retired: Retired,
    ended: Retired,
    needs_prune: bool,
}

struct Selected {
    objects: VecDeque<CleanupEntry>,
    stored: CleanupTotals,
    safety_stop: Option<CleanupStopReason>,
    more_remaining: bool,
    explained_chunks: HashMap<CleanupObject, CleanupReason>,
}

#[derive(Clone, Copy)]
struct SelectedReference {
    reason: CleanupReason,
    explained: bool,
    last: usize,
}

#[derive(Clone, Copy)]
enum ChunkReferences {
    Unreferenced,
    Kept,
    /// Only a sleeping sandbox needs it.
    Asleep,
    Candidate(SelectedReference),
}

#[derive(Clone, Copy, Default)]
struct RunCost {
    objects: usize,
    journal_bytes: usize,
}

impl RunCost {
    fn admit(&mut self, group: Self) -> bool {
        let objects = self.objects + group.objects;
        let journal_bytes = self.journal_bytes + group.journal_bytes;
        // Allow for the JSON array delimiters. Each record includes a comma.
        if objects > MAX_PREVIEW_OBJECTS || journal_bytes > CHUNK_JOURNAL_LIMIT - 2 {
            return false;
        }
        *self = Self {
            objects,
            journal_bytes,
        };
        true
    }

    fn add_chunk(
        &mut self,
        object: &CleanupObject,
        reference: SelectedReference,
    ) -> Result<(), BackupError> {
        self.objects += 1;
        if reference.explained {
            self.journal_bytes += journal_size(object, reference.reason)?;
        }
        Ok(())
    }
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

impl CleanupObject {
    /// Objects of one step are all gone before the next step begins.
    fn delete_step(&self) -> u8 {
        match self.kind {
            CleanupKind::Snapshot => 0,
            CleanupKind::Sleep => sleep_copies::delete_step(&self.key),
            CleanupKind::Chunk | CleanupKind::SelfTest => 1,
        }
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
        trusted_policy: bool,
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
            {
                consider.insert(key);
            }
        }
        let protected = keep.retained();
        consider.retain(|key| !protected.contains(key));
        let untrusted_snapshots = if trusted_policy {
            0
        } else {
            self.snapshots
                .iter()
                .filter(|snapshot| {
                    consider.contains(&ManifestKey {
                        id: snapshot.header.id,
                        source: snapshot.header.source,
                    }) && self
                        .retired
                        .reason(snapshot.sandbox, snapshot.header.generation)
                        .is_none()
                })
                .count() as u64
        };
        let mut candidates = self
            .snapshots
            .iter()
            .filter(|snapshot| {
                consider.contains(&ManifestKey {
                    id: snapshot.header.id,
                    source: snapshot.header.source,
                }) && approved.is_none_or(|objects| objects.contains(&snapshot.object))
            })
            .collect::<Vec<_>>();
        candidates.sort_unstable_by(|a, b| object_age(&a.object, &b.object));
        let candidate_index: HashMap<_, _> = candidates
            .iter()
            .enumerate()
            .map(|(index, snapshot)| (&snapshot.object, index))
            .collect();
        let mut newest_kept = HashMap::new();
        for snapshot in self
            .snapshots
            .iter()
            .filter(|snapshot| !candidate_index.contains_key(&snapshot.object))
        {
            let header = &snapshot.header;
            let order = (header.published_at, header.captured_at, header.id);
            newest_kept
                .entry((snapshot.sandbox, header.generation))
                .and_modify(|newest| *newest = std::cmp::max(*newest, order))
                .or_insert(order);
        }
        let mut refs: HashMap<_, _> = self
            .chunks
            .iter()
            .map(|(digest, _)| (*digest, ChunkReferences::Unreferenced))
            .collect();
        let mut unexplained = CleanupTotals::default();
        let mut reasons = vec![CleanupReason::RetentionSchedule; candidates.len()];
        for snapshot in &self.snapshots {
            let reference = candidate_index.get(&snapshot.object).copied().map(|last| {
                let header = &snapshot.header;
                let retirement = self.retired.reason(snapshot.sandbox, header.generation);
                let reason = retirement.unwrap_or(CleanupReason::RetentionSchedule);
                let order = (header.published_at, header.captured_at, header.id);
                let explained = retirement.is_some()
                    || newest_kept
                        .get(&(snapshot.sandbox, header.generation))
                        .is_some_and(|newest| *newest > order);
                if !explained {
                    unexplained.add(&snapshot.object);
                }
                reasons[last] = reason;
                SelectedReference {
                    reason,
                    explained,
                    last,
                }
            });
            let digests = snapshot.references.read().await?;
            for digest in digests.iter() {
                let Some(existing) = refs.get_mut(digest) else {
                    continue;
                };
                *existing = match (*existing, reference) {
                    (_, None) | (ChunkReferences::Kept, _) => ChunkReferences::Kept,
                    (ChunkReferences::Unreferenced | ChunkReferences::Asleep, Some(reference)) => {
                        ChunkReferences::Candidate(reference)
                    }
                    (ChunkReferences::Candidate(a), Some(b)) => {
                        ChunkReferences::Candidate(SelectedReference {
                            reason: combine_reasons(a.reason, b.reason),
                            explained: a.explained && b.explained,
                            last: a.last.max(b.last),
                        })
                    }
                };
            }
        }

        // A copy protects its disk blocks until its record is gone. A later run then
        // finds them without a reference.
        for copy in &self.sleep {
            for digest in copy.chunks().await?.iter() {
                if let Some(existing) = refs.get_mut(digest) {
                    *existing = match *existing {
                        ChunkReferences::Unreferenced | ChunkReferences::Asleep => {
                            ChunkReferences::Asleep
                        }
                        ChunkReferences::Kept | ChunkReferences::Candidate(_) => {
                            ChunkReferences::Kept
                        }
                    };
                }
            }
        }

        let old_enough =
            |object: &CleanupObject| object.modified_at_ms < now.saturating_sub(ORPHAN_GRACE_MS);
        let allowed =
            |object: &CleanupObject| approved.is_none_or(|objects| objects.contains(object));
        // Keep the last manifest for a chunk still within the grace period or
        // not in the approved preview. Its other live references also win.
        let mut held = HashSet::new();
        for (digest, object) in &self.chunks {
            if let ChunkReferences::Candidate(reference) = refs[digest]
                && (!old_enough(object) || !allowed(object))
            {
                held.insert(reference.last);
            }
        }
        for &index in &held {
            for digest in candidates[index].references.read().await?.iter() {
                if let Some(reference) = refs.get_mut(digest) {
                    *reference = ChunkReferences::Kept;
                }
            }
        }

        // A chunk shared by several candidates retires with its last manifest.
        // Taking a prefix of these groups means manifests beyond the budget
        // keep all their chunks, even when an earlier manifest references them.
        let mut groups = vec![
            RunCost {
                objects: 1,
                journal_bytes: 0
            };
            candidates.len()
        ];
        for (digest, object) in &self.chunks {
            if let ChunkReferences::Candidate(reference) = refs[digest] {
                groups[reference.last].add_chunk(object, reference)?;
                if !reference.explained {
                    unexplained.add(object);
                }
            }
        }
        let mut budget = RunCost::default();
        let mut objects = VecDeque::new();
        let mut more_remaining = false;
        let mut selected = vec![false; candidates.len()];
        for (index, snapshot) in candidates.iter().enumerate() {
            if held.contains(&index) {
                continue;
            }
            if !budget.admit(groups[index]) {
                more_remaining = true;
                break;
            }
            selected[index] = true;
            objects.push_back(CleanupEntry {
                object: snapshot.object.clone(),
                reason: reasons[index],
            });
        }

        let mut attributed = HashMap::new();
        let mut extras = Vec::new();
        let mut orphans = CleanupTotals::default();
        let mut asleep = CleanupTotals::default();
        for (digest, object) in &self.chunks {
            match refs[digest] {
                ChunkReferences::Candidate(reference) if selected[reference.last] => {
                    if reference.explained {
                        attributed.insert(object.clone(), reference.reason);
                    }
                    objects.push_back(CleanupEntry {
                        object: object.clone(),
                        reason: reference.reason,
                    });
                }
                ChunkReferences::Unreferenced if old_enough(object) => {
                    orphans.add(object);
                    if allowed(object) {
                        extras.push((object, explained_chunks.get(object).copied()));
                    }
                }
                ChunkReferences::Asleep => asleep.add(object),
                _ => {}
            }
        }
        for object in &self.self_tests {
            if object.modified_at_ms < now.saturating_sub(SELF_TEST_RETENTION_MS) && allowed(object)
            {
                extras.push((object, Some(CleanupReason::Expired)));
            }
        }
        extras.sort_unstable_by(|(a, _), (b, _)| object_age(a, b));
        let mut orphan_count = 0;
        for (object, reason) in extras {
            // Apply may encounter the chunk after its approved manifest was
            // deleted. Orphan throttling is for new, unexplained preview work.
            let orphan =
                object.kind == CleanupKind::Chunk && reason.is_none() && approved.is_none();
            if orphan && orphan_count == MAX_PREVIEW_ORPHANS {
                more_remaining = true;
                continue;
            }
            if !budget.admit(RunCost {
                objects: 1,
                journal_bytes: 0,
            }) {
                more_remaining = true;
                break;
            }
            orphan_count += usize::from(orphan);
            objects.push_back(CleanupEntry {
                object: object.clone(),
                reason: reason.unwrap_or(CleanupReason::RetentionSchedule),
            });
        }
        for Removal {
            objects: copy,
            reason,
        } in sleep_copies::removals(&self.sleep, &self.ended, &self.retired, now)?
        {
            // A copy goes as a whole. An object that the preview did not show waits.
            if !copy.iter().all(|object| allowed(object)) {
                continue;
            }
            if !budget.admit(RunCost {
                objects: copy.len(),
                journal_bytes: 0,
            }) {
                more_remaining = true;
                break;
            }
            objects.extend(copy.into_iter().map(|object| CleanupEntry {
                object: object.clone(),
                reason,
            }));
        }
        // Delete manifests before chunks. Every last reference must be
        // acknowledged gone before a chunk can be deleted.
        objects.make_contiguous().sort_unstable_by(|a, b| {
            a.object
                .delete_step()
                .cmp(&b.object.delete_step())
                .then_with(|| object_age(&a.object, &b.object))
        });
        let mut backup_totals = CleanupTotals::from_objects(
            self.snapshots
                .iter()
                .map(|s| &s.object)
                .chain(self.chunks.iter().map(|(_, object)| object)),
        );
        let mut stored = backup_totals;
        for object in self
            .self_tests
            .iter()
            .chain(self.sleep.iter().flat_map(SleepCopy::objects))
        {
            stored.add(object);
        }
        // An interrupted first upload can dominate the bucket. Unreferenced
        // chunks past the grace period have their own cap and do not affect
        // the percentage guard for backups or their referenced data.
        backup_totals.bytes = backup_totals.bytes.saturating_sub(orphans.bytes);
        backup_totals.chunks -= orphans.chunks;
        backup_totals.bytes = backup_totals.bytes.saturating_sub(asleep.bytes);
        backup_totals.chunks -= asleep.chunks;
        unexplained.snapshots = unexplained.snapshots.max(untrusted_snapshots);
        let safety_stop = cleanup_safety_stop(backup_totals, unexplained);
        Ok(Selected {
            objects,
            stored,
            safety_stop,
            more_remaining,
            explained_chunks: attributed,
        })
    }
}

fn object_age(a: &CleanupObject, b: &CleanupObject) -> std::cmp::Ordering {
    (a.modified_at_ms, &a.key).cmp(&(b.modified_at_ms, &b.key))
}

fn cleanup_safety_stop(
    stored: CleanupTotals,
    unexplained: CleanupTotals,
) -> Option<CleanupStopReason> {
    if unexplained.snapshots > stored.snapshots / 2 {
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
        sleep_copies: bool,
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
                if self.empty_folder(listed, MANIFESTS) {
                    continue;
                }
                // Keep the immutable fence at its manifest key. It has no
                // chunk references and a delayed PUT must still lose to it.
                if self.listed_tombstone(listed).await? {
                    continue;
                }
                let object = CleanupObject::listed(listed, CleanupKind::Snapshot)?;
                if let Some(snapshot) = cache.cached(&object) {
                    inventory.snapshots.push(snapshot);
                    continue;
                }
                let listed = listed.clone();
                let store = self.clone();
                let directory = cache.directory.path().to_owned();
                tasks.spawn(async move {
                    let (header, manifest) = match store.listed_snapshot(&listed).await {
                        Ok(snapshot) => snapshot,
                        // A cleaner may retire the listed object before GET.
                        // Restart the unlocked scan so the new inventory and
                        // coordination revision can be validated together.
                        Err(BackupError::Missing) => return Err(BackupError::Busy),
                        Err(error) => {
                            tracing::error!(key = %object.key, ?error, "backup cleanup could not read manifest");
                            return Err(error);
                        }
                    };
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
        if sleep_copies {
            inventory.ended = self.retired_placements(now).await?;
            inventory.sleep = self.sleep_copies(cache).await?;
        }
        for snapshot in &inventory.snapshots {
            for retired in [&mut inventory.retired, &mut inventory.ended] {
                retired.check_upload(snapshot.sandbox, &snapshot.header);
            }
        }
        for copy in &inventory.sleep {
            for retired in [&mut inventory.retired, &mut inventory.ended] {
                copy.check_expiry(retired);
            }
        }
        if self.account.is_some() {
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
                if self.empty_folder(listed, CHUNKS) {
                    continue;
                }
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

    async fn reconcile_inventory_changes(
        &self,
        session: &mut CleanupSession,
        changes: Vec<InventoryChange>,
    ) -> Result<bool, BackupError> {
        let mut live_manifests = HashSet::new();
        let mut live_chunks = HashSet::new();
        for change in changes {
            let (id, source, published) = match change {
                // A hosted deletion makes more objects eligible. Keep the
                // existing delete set until another preview can approve them.
                InventoryChange::HostedDeletion => continue,
                InventoryChange::Expiration {
                    sandbox,
                    generation,
                } => {
                    // A newer marker can postpone clearance of an expiry the
                    // plan already used. An otherwise new expiry only removes
                    // protection, so the existing approvals remain conservative.
                    if [&session.retired, &session.ended]
                        .into_iter()
                        .any(|retired| {
                            retired.reason(sandbox, generation) == Some(CleanupReason::Expired)
                        })
                    {
                        return Ok(false);
                    }
                    continue;
                }
                InventoryChange::Pin { id, source } => {
                    if !live_manifests.insert(self.manifest_key(id, Some(source))) {
                        continue;
                    }
                    (id, Some(source), false)
                }
                InventoryChange::Published { id, source } => (id, source, true),
            };
            let (manifest, object) = self.read_manifest(id, source).await?;
            if published {
                let header = SnapshotHeader {
                    id,
                    source,
                    generation: object.generation()?,
                    sequence: None,
                    captured_at: manifest.captured_at_ms,
                    // GET timestamps have second precision. Use the end of
                    // that second when checking against a LIST timestamp.
                    published_at: object
                        .modified_ms
                        .and_then(|ms| i64::try_from(ms).ok())
                        .ok_or(BackupError::Corrupt)?
                        .saturating_add(999),
                };
                if [&mut session.retired, &mut session.ended]
                    .into_iter()
                    .any(|retired| retired.check_upload(manifest.source.id, &header))
                {
                    // Canceling a retirement can revive a placement's older
                    // snapshots or source pins. A fresh scan is required.
                    return Ok(false);
                }
            }
            live_chunks.extend(manifest.chunks.into_iter().map(|chunk| chunk.sha256));
        }
        if live_manifests.is_empty() && live_chunks.is_empty() {
            return Ok(true);
        }
        // Within the same policy and retirement state a publication cannot
        // turn a previously eligible manifest into a retention winner. Its
        // chunk references, and a pin's manifest and references, can only
        // subtract from the approved deletes.
        let prefix = format!("{}{CHUNKS}", self.prefix);
        let keep = |object: &CleanupObject| match object.kind {
            CleanupKind::Snapshot => !live_manifests.contains(&object.key),
            CleanupKind::Chunk => !object
                .key
                .strip_prefix(&prefix)
                .is_some_and(|digest| live_chunks.contains(digest)),
            CleanupKind::SelfTest | CleanupKind::Sleep => true,
        };
        let count = session.selection.objects.len();
        session
            .selection
            .objects
            .retain(|entry| keep(&entry.object));
        session
            .selection
            .explained_chunks
            .retain(|object, _| keep(object));
        session.needs_prune |= count != session.selection.objects.len();
        Ok(true)
    }

    pub(in crate::backup) async fn preview_gc(
        &self,
        now: i64,
        policy: CleanupPolicy,
    ) -> Result<CleanupPreview, BackupError> {
        let key = format!("{}{COORDINATION}", self.prefix);
        let (coordination, _) = self.read_coordination(&key).await?;
        let previous = self.observe_cleanup_policy(&coordination).await?;
        let explained = self.read_chunk_journal().await?.0;
        let sleep_copies = coordination.has_sleep_copies()?;
        let mut cache = ManifestCache::new()?;
        let mut inventory = self.inventory(now, policy, &mut cache, sleep_copies).await;
        for _ in 0..2 {
            if !matches!(inventory, Err(BackupError::Busy)) {
                break;
            }
            inventory = self.inventory(now, policy, &mut cache, sleep_copies).await;
        }
        let selection = inventory?
            .select(
                now,
                policy,
                None,
                &explained,
                policy_is_established(policy, previous.approved),
            )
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
            more_remaining: selection.more_remaining,
            safety_stop: previous.needs_approval(policy).or(selection.safety_stop),
            registrations: Some(coordination.observed(now as u64)),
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
        result.more_remaining |= preview.more_remaining;
        if preview.version != 1
            || preview.bucket != self.bucket
            || preview.prefix != self.prefix
            || preview.observed_at_ms > now
            || approved.len() > MAX_PREVIEW_OBJECTS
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
        let timing = CleanupTiming {
            lock_limit: timing.lock_limit.min(LONGEST_LOCK),
            ..timing
        };
        let total_deadline = Instant::now() + timing.run_limit;
        let mut session: Option<CleanupSession> = None;
        let mut explained_chunks = HashMap::new();
        let key = format!("{}{COORDINATION}", self.prefix);
        let mut policy_committed = false;
        let mut started_recorded = false;
        let mut started_before = false;
        let mut ended_dead = false;
        let mut journal_committed = false;
        let mut blocked_since = None;
        let mut attempts = 0;
        let mut slowdown = 0;
        while (!approved.is_empty() || !policy_committed || !started_recorded || journal_committed)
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
            if !ended_dead && coordination.needs_proof_for_ms().is_some() {
                ended_dead = true;
                match timeout_at(total_deadline, self.end_dead_cleanups()).await {
                    Ok(Ok(_)) => continue,
                    _ => {
                        result.stop(
                            CleanupStatus::StorageError,
                            CleanupStopReason::StorageUnavailable,
                        );
                        return result;
                    }
                }
            }
            if coordination.gc.is_some() {
                let blocked = *blocked_since.get_or_insert_with(Instant::now);
                let until = (blocked + timing.lock_limit).min(total_deadline);
                attempts += 1;
                if Instant::now() >= until {
                    result.registrations = Some(coordination.observed(now as u64));
                    result.stop(CleanupStatus::Blocked, CleanupStopReason::CoordinationBusy);
                    return result;
                }
                result.registrations = Some(coordination.observed(now as u64));
                sleep_until_next_batch(until).await;
                continue;
            }
            result.registrations = None;
            if coordination.unfinished_cleanups() >= MAX_LISTS {
                result.stop(
                    CleanupStatus::Blocked,
                    CleanupStopReason::TooManyUnfinishedCleanups,
                );
                return result;
            }
            let previous = match timeout_at(
                total_deadline,
                self.observe_cleanup_policy(&coordination),
            )
            .await
            {
                Ok(Ok(previous)) => previous,
                Err(_) => break,
                Ok(Err(_)) => {
                    result.stop(
                        CleanupStatus::StorageError,
                        CleanupStopReason::StorageUnavailable,
                    );
                    return result;
                }
            };
            let policy_stop = previous.needs_approval(preview.policy);
            if policy_stop.is_some() && !preview.allow_threshold_override {
                result.stop(
                    CleanupStatus::SafetyStop,
                    CleanupStopReason::RetentionPolicyChanged,
                );
                return result;
            }
            policy_committed = previous.approved == Some(preview.policy);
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
            let history = coordination.history();
            let watermark = history
                .as_ref()
                .map(super::publication_history::History::watermark);
            let mut verified = false;
            if let Some(existing) = session.as_mut() {
                if existing.revision == revision {
                    existing.watermark = watermark;
                    verified = true;
                } else if let Some(changes) = existing
                    .watermark
                    .and_then(|old| history.as_ref()?.since(old))
                {
                    match timeout_at(
                        total_deadline,
                        self.reconcile_inventory_changes(existing, changes),
                    )
                    .await
                    {
                        Ok(Ok(true)) => {
                            existing.revision = revision;
                            existing.watermark = watermark;
                            verified = true;
                        }
                        Ok(Ok(false) | Err(_)) => {}
                        Err(_) => {
                            result.stop(
                                CleanupStatus::TimeLimit,
                                CleanupStopReason::InventoryScanTimeout,
                            );
                            return result;
                        }
                    }
                }
            }
            if !verified {
                blocked_since = None;
                attempts = 0;
                let selection = timeout_at(total_deadline, async {
                    explained_chunks.extend(self.read_chunk_journal().await?.0);
                    let inventory = self
                        .inventory(
                            now,
                            preview.policy,
                            &mut cache,
                            coordination.has_sleep_copies()?,
                        )
                        .await?;
                    let selected = inventory
                        .select(
                            now,
                            preview.policy,
                            Some(&approved),
                            &explained_chunks,
                            policy_is_established(preview.policy, previous.approved),
                        )
                        .await?;
                    Ok::<_, BackupError>((selected, inventory.retired, inventory.ended))
                })
                .await;
                match selection {
                    Ok(Ok((selection, retired, ended))) => {
                        session = Some(CleanupSession {
                            revision,
                            watermark,
                            selection,
                            retired,
                            ended,
                            needs_prune: true,
                        });
                        journal_committed = false;
                    }
                    Ok(Err(BackupError::Busy)) => continue,
                    Ok(Err(_)) => {
                        result.stop(
                            CleanupStatus::StorageError,
                            CleanupStopReason::StorageUnavailable,
                        );
                        return result;
                    }
                    Err(_) => {
                        result.stop(
                            CleanupStatus::TimeLimit,
                            CleanupStopReason::InventoryScanTimeout,
                        );
                        return result;
                    }
                }
            }
            if !coordination.transfers.is_empty() {
                let blocked = *blocked_since.get_or_insert_with(Instant::now);
                let until = (blocked + timing.lock_limit).min(total_deadline);
                attempts += 1;
                result.registrations = Some(coordination.observed(now as u64));
                if Instant::now() >= until {
                    result.stop(CleanupStatus::Blocked, CleanupStopReason::CoordinationBusy);
                    return result;
                }
                if attempts >= FORCE_AFTER {
                    let _ = timeout_at(until, self.signal_cleanup_waiting()).await;
                }
                sleep_until_next_batch(until).await;
                continue;
            }

            let session = session.as_mut().expect("inventory selected");
            let selection = &mut session.selection;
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
            let safety_stop = selection
                .safety_stop
                .filter(|_| !preview.allow_threshold_override);
            let certify = retirement_digest.as_deref().filter(|_| {
                policy_committed
                    && !retired_attested
                    && safety_stop.is_none()
                    && valid_retirement_claims(&preview, selection)
            });
            let mut batch = Batch {
                keys: selection
                    .objects
                    .iter()
                    .take(BATCH_OBJECTS)
                    .map(|entry| entry.object.key.clone())
                    .collect(),
                first: false,
            };
            // Nobody else can have started since, or the revision of the lock is new.
            if !started_before {
                let marker = format!("{}{CLEANUP_STARTED}", self.prefix);
                match timeout_at(work_end, self.cleanup_object_exists(&marker)).await {
                    Ok(Ok(exists)) => started_before = exists,
                    _ => {
                        result.stop(
                            CleanupStatus::StorageError,
                            CleanupStopReason::StorageUnavailable,
                        );
                        return result;
                    }
                }
                batch.first = !started_before;
            }
            let acquired = timeout_at(
                work_end,
                self.acquire_with_deadline(
                    true,
                    None,
                    Some(revision),
                    certify,
                    Some(window),
                    Some(&batch),
                ),
            )
            .await;
            let mut guard = match acquired {
                Ok(Ok(guard)) => guard,
                Ok(Err(BackupError::Busy)) => {
                    let blocked = *blocked_since.get_or_insert_with(Instant::now);
                    let until = (blocked + timing.lock_limit).min(total_deadline);
                    attempts += 1;
                    if Instant::now() >= until {
                        result.stop(CleanupStatus::Blocked, CleanupStopReason::CoordinationBusy);
                        return result;
                    }
                    if attempts >= FORCE_AFTER {
                        let _ = timeout_at(until, self.signal_cleanup_waiting()).await;
                    }
                    sleep_until_next_batch(until).await;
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

            #[cfg(test)]
            cleanup_checkpoint("locked", Some(guard.id)).await;
            blocked_since = None;
            attempts = 0;
            let mut saw_slowdown = false;
            let cleanup_id = guard.id;
            let signature = signed_at(guard.signed_at_ms.expect("checked with the batch"));
            if let Some(reason) = safety_stop {
                result.stop(CleanupStatus::SafetyStop, reason);
            } else {
                if !policy_committed {
                    match timeout_at(
                        work_end,
                        guard.save_cleanup_policy(preview.policy, previous.etag.as_deref()),
                    )
                    .await
                    {
                        Ok(Ok(())) => policy_committed = true,
                        Ok(Err(BackupError::Busy)) => saw_slowdown = true,
                        Ok(Err(_)) if !guard.unresolved_write => result.stop(
                            CleanupStatus::StorageError,
                            CleanupStopReason::StorageUnavailable,
                        ),
                        _ => {
                            guard.unresolved_write = true;
                            result.stop(
                                CleanupStatus::Unconfirmed,
                                CleanupStopReason::UnconfirmedLock,
                            );
                        }
                    }
                }
                if policy_committed && !started_recorded && result.status == CleanupStatus::Complete
                {
                    match timeout_at(work_end, guard.save_cleanup_started()).await {
                        Ok(Ok(())) => started_recorded = true,
                        Ok(Err(BackupError::Busy)) => saw_slowdown = true,
                        Ok(Err(_)) if !guard.unresolved_write => result.stop(
                            CleanupStatus::StorageError,
                            CleanupStopReason::StorageUnavailable,
                        ),
                        _ => {
                            guard.unresolved_write = true;
                            result.stop(
                                CleanupStatus::Unconfirmed,
                                CleanupStopReason::UnconfirmedLock,
                            );
                        }
                    }
                }
                // Only after the revision has been verified under the lock can
                // we discard stale approvals and remember retired chunk provenance.
                if session.needs_prune {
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

                    session.needs_prune = false;
                }
                result.more_remaining = preview.more_remaining
                    || !approved.is_empty()
                    || selection.more_remaining
                    || result.skipped != CleanupTotals::default();
                // Commit the explanations before a manifest can disappear. Exact
                // object versions are revalidated and kept references always win.
                if result.status == CleanupStatus::Complete && !saw_slowdown && !journal_committed {
                    match timeout_at(
                        work_end,
                        guard.save_chunk_journal(&selection.explained_chunks),
                    )
                    .await
                    {
                        Ok(Ok(())) => journal_committed = true,
                        Ok(Err(BackupError::Busy)) => saw_slowdown = true,
                        Ok(Err(_)) => result.stop(
                            if guard.unresolved_write {
                                CleanupStatus::Unconfirmed
                            } else {
                                CleanupStatus::StorageError
                            },
                            if guard.unresolved_write {
                                CleanupStopReason::UnconfirmedLock
                            } else {
                                CleanupStopReason::StorageUnavailable
                            },
                        ),
                        Err(_) => {
                            guard.unresolved_write = true;
                            result.stop(
                                CleanupStatus::Unconfirmed,
                                CleanupStopReason::UnconfirmedLock,
                            );
                        }
                    }
                }

                #[cfg(test)]
                if result.status == CleanupStatus::Complete {
                    cleanup_checkpoint("journaled", Some(guard.id)).await;
                }

                let operation_window = (window / 4).min(Duration::from_secs(5));
                for _ in 0..BATCH_OBJECTS.div_ceil(DELETE_CONCURRENCY) {
                    let deadline = Instant::now() + operation_window;
                    if result.status != CleanupStatus::Complete
                        || saw_slowdown
                        || deadline >= work_end
                        || cancelled.load(Ordering::Acquire)
                    {
                        break;
                    }
                    let Some(first) = selection.objects.front() else {
                        break;
                    };
                    let step = first.object.delete_step();
                    let mut requests = JoinSet::new();
                    while requests.len() < DELETE_CONCURRENCY
                        && selection.objects.front().is_some_and(|entry| {
                            entry.object.delete_step() == step
                                && batch.keys.contains(&entry.object.key)
                        })
                    {
                        let entry = selection.objects.pop_front().expect("checked queue");
                        let store = self.clone();
                        let signature = signature.clone();
                        requests.spawn(async move {
                            let deleted = timeout_at(
                                deadline,
                                store.conditional_delete(
                                    &entry.object.key,
                                    Some(&entry.object.etag),
                                    signature,
                                ),
                            )
                            .await
                            .unwrap_or(Err(MutationError::Unconfirmed));
                            (entry, deleted)
                        });
                    }
                    let mut retry = Vec::new();
                    while let Some(deleted) = requests.join_next().await {
                        let Ok((entry, deleted)) = deleted else {
                            guard.unresolved_write = true;
                            result.stop(
                                CleanupStatus::Unconfirmed,
                                CleanupStopReason::UnconfirmedDelete,
                            );
                            continue;
                        };
                        match guard.finish_mutation(deleted) {
                            Ok(true) => {
                                approved.remove(&entry.object);
                                result.remaining.remove(&entry.object);
                                result.deleted.add(&entry.object);
                                result.by_reason.add(&entry);
                                selection.explained_chunks.remove(&entry.object);
                                explained_chunks.remove(&entry.object);
                                #[cfg(test)]
                                if entry.object.kind == CleanupKind::Snapshot {
                                    cleanup_checkpoint("manifest", Some(guard.id)).await;
                                } else if entry.object.kind == CleanupKind::Chunk {
                                    cleanup_checkpoint("chunk", Some(guard.id)).await;
                                }
                            }
                            Err(BackupError::Busy) => {
                                saw_slowdown = true;
                                retry.push(entry);
                            }
                            failure if guard.unresolved_write => {
                                result.stop(
                                    CleanupStatus::Unconfirmed,
                                    CleanupStopReason::UnconfirmedDelete,
                                );
                                tracing::warn!(?failure, "backup cleanup delete not confirmed");
                            }
                            Ok(false) => {
                                result.stop(
                                    CleanupStatus::StorageError,
                                    CleanupStopReason::ConcurrentObjectChange,
                                );
                            }
                            Err(error) => {
                                result.stop(
                                    CleanupStatus::StorageError,
                                    CleanupStopReason::StorageUnavailable,
                                );
                                tracing::warn!(?error, "backup cleanup delete failed");
                            }
                        }
                    }
                    retry.sort_unstable_by(|a, b| object_age(&b.object, &a.object));
                    for entry in retry {
                        selection.objects.push_front(entry);
                    }
                    result.more_remaining = preview.more_remaining
                        || !approved.is_empty()
                        || selection.more_remaining
                        || result.skipped != CleanupTotals::default();
                }
            }

            if approved.is_empty()
                && policy_committed
                && !saw_slowdown
                && result.status == CleanupStatus::Complete
            {
                match timeout_at(work_end, guard.save_chunk_journal(&HashMap::new())).await {
                    Ok(Ok(())) => journal_committed = false,
                    Ok(Err(BackupError::Busy)) => saw_slowdown = true,
                    Ok(Err(_)) if !guard.unresolved_write => {
                        result.stop(
                            CleanupStatus::StorageError,
                            CleanupStopReason::StorageUnavailable,
                        );
                    }
                    _ => {
                        guard.unresolved_write = true;
                        result.stop(
                            CleanupStatus::Unconfirmed,
                            CleanupStopReason::UnconfirmedLock,
                        );
                    }
                }
            }

            match guard.release_revision_until(end).await {
                Ok(released) => {
                    #[cfg(test)]
                    cleanup_checkpoint("released", None).await;
                    session.revision = released;
                    if let Some(watermark) = &mut session.watermark {
                        watermark.last_cleanup = Some(cleanup_id);
                    }
                }
                _ if result.status == CleanupStatus::Unconfirmed => {}
                _ => result.stop(
                    CleanupStatus::Unconfirmed,
                    CleanupStopReason::UnconfirmedLock,
                ),
            }
            if result.status != CleanupStatus::Complete
                || (approved.is_empty() && policy_committed && started_recorded && !saw_slowdown)
            {
                return result;
            }
            if saw_slowdown {
                slowdown = usize::min(slowdown + 1, 5);
                let delay = TRANSFER_WINDOW * (1 << slowdown);
                let _ = timeout_at(total_deadline, sleep(delay)).await;
            } else {
                slowdown = 0;
                sleep_until_next_batch(total_deadline).await;
            }
        }
        if !approved.is_empty() || !policy_committed || !started_recorded || journal_committed {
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

fn journal_entry(object: &CleanupObject, reason: CleanupReason) -> CleanupEntry {
    let mut object = object.clone();
    object.key = object.key.rsplit('/').next().expect("chunk key").to_owned();
    CleanupEntry { object, reason }
}

fn journal_size(object: &CleanupObject, reason: CleanupReason) -> Result<usize, BackupError> {
    serde_json::to_vec(&journal_entry(object, reason))
        .map(|bytes| bytes.len() + 1)
        .map_err(|_| BackupError::Corrupt)
}

fn diagnostic_key(key: &str) -> bool {
    let Some((host, path)) = key.split_once('/') else {
        return false;
    };
    crate::runtime::hosted::identifier(host)
        && matches!(path, SELF_TEST_MANIFEST | SELF_TEST_CHUNK | SELF_TEST_LEASE)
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

struct PolicyObservation {
    approved: Option<CleanupPolicy>,
    etag: Option<String>,
    previous_cleanup: bool,
}

impl PolicyObservation {
    fn needs_approval(&self, policy: CleanupPolicy) -> Option<CleanupStopReason> {
        let requires_approval = self.approved.map_or(self.previous_cleanup, |previous| {
            policy.retention_days < previous.retention_days
                || (policy.tiered_retention && !previous.tiered_retention)
        });
        requires_approval.then_some(CleanupStopReason::RetentionPolicyChanged)
    }
}

// The manager's environment states the policy the operator configured. It can
// establish a first policy, but never replace one an earlier apply recorded.
fn policy_is_established(policy: CleanupPolicy, previous: Option<CleanupPolicy>) -> bool {
    previous.is_some()
        || configured_policy(
            std::env::var("PP_BACKUP_RETENTION_DAYS").ok().as_deref(),
            std::env::var("PP_BACKUP_TIERED_RETENTION").ok().as_deref(),
        ) == Some(policy)
}

fn configured_policy(days: Option<&str>, tiered: Option<&str>) -> Option<CleanupPolicy> {
    Some(CleanupPolicy {
        retention_days: days?.parse().ok()?,
        tiered_retention: match tiered {
            Some("1" | "true") => true,
            Some("0" | "false") | None => false,
            Some(_) => return None,
        },
    })
}

impl Coordination {
    pub(super) fn cleanup_waiting(&self, now: u64) -> bool {
        self.extra
            .get(WAITING_FIELD)
            .and_then(serde_json::Value::as_u64)
            .is_some_and(|until| now < until && until - now <= WAITING_MS + WAITING_CLOCK_SKEW_MS)
    }

    pub(super) fn clear_cleanup_waiting(&mut self) {
        self.extra.remove(WAITING_FIELD);
    }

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

    pub(super) fn observed(self, now: u64) -> Registrations {
        // Registration ages use the existing local clock. Cleanup deadlines are
        // recorded and checked against the storage clock.
        let lease_clock = self.storage_now_ms.unwrap_or(now);
        Registrations {
            unfinished_cleanups: self.unfinished_cleanups(),
            deletes_settle_at_ms: self.deletes_settle_at_ms(),
            unconfirmed_gc: self
                .gc
                .as_ref()
                .is_some_and(|entry| entry.unconfirmed_cleanup(lease_clock)),
            gc: self.gc.map(|entry| entry.observed(now)),
            transfers: self
                .transfers
                .into_iter()
                .map(|entry| entry.observed(now))
                .collect(),
        }
    }
}

impl S3 {
    async fn observe_cleanup_policy(
        &self,
        coordination: &Coordination,
    ) -> Result<PolicyObservation, BackupError> {
        let key = format!("{}{POLICY_KEY}", self.prefix);
        match self.get_object(&key, 1024).await {
            Ok(object) => Ok(PolicyObservation {
                approved: Some(
                    serde_json::from_slice(&object.data).map_err(|_| BackupError::Corrupt)?,
                ),
                etag: Some(object.etag.ok_or(BackupError::Corrupt)?),
                previous_cleanup: true,
            }),
            Err(BackupError::Missing) => {
                let marker = format!("{}{CLEANUP_STARTED}", self.prefix);
                let previous_cleanup = coordination.extra.contains_key(LEGACY_POLICY_FIELD)
                    || coordination.extra.contains_key(PROOF_FIELD)
                    || self.cleanup_object_exists(&marker).await?
                    || self
                        .cleanup_object_exists(&format!("{}{CHUNK_JOURNAL}", self.prefix))
                        .await?;
                Ok(PolicyObservation {
                    approved: None,
                    etag: None,
                    previous_cleanup,
                })
            }
            Err(error) => Err(error),
        }
    }

    pub(super) async fn cleanup_object_exists(&self, key: &str) -> Result<bool, BackupError> {
        match self
            .client
            .head_object()
            .bucket(&self.bucket)
            .key(key)
            .send()
            .await
        {
            Ok(_) => Ok(true),
            Err(error)
                if error
                    .as_service_error()
                    .is_some_and(|error| error.is_not_found()) =>
            {
                Ok(false)
            }
            Err(_) => Err(BackupError::Unavailable),
        }
    }

    pub(super) async fn signal_cleanup_waiting(&self) -> Result<(), BackupError> {
        let now = self.cleanup_now().await? as u64;
        self.update_coordination(|state| {
            if state.gc.is_some() || state.cleanup_waiting(now) {
                return Err(BackupError::Busy);
            }
            state.extra.insert(
                WAITING_FIELD.to_owned(),
                serde_json::json!(now.saturating_add(WAITING_MS)),
            );
            Ok(())
        })
        .await
    }

    async fn read_chunk_journal(
        &self,
    ) -> Result<(HashMap<CleanupObject, CleanupReason>, Option<String>), BackupError> {
        let key = format!("{}{CHUNK_JOURNAL}", self.prefix);
        let result = self.read_chunk_journal_at(&key).await;
        if let Err(error) = &result {
            tracing::error!(bucket = %self.bucket, %key, ?error, "could not read cleanup chunk journal");
        }
        result
    }

    async fn read_chunk_journal_at(
        &self,
        key: &str,
    ) -> Result<(HashMap<CleanupObject, CleanupReason>, Option<String>), BackupError> {
        let object = match self.get_object(key, CHUNK_JOURNAL_LIMIT).await {
            Ok(object) => object,
            Err(BackupError::Missing) => return Ok((HashMap::new(), None)),
            Err(error) => return Err(error),
        };
        let entries: Vec<CleanupEntry> =
            serde_json::from_slice(&object.data).map_err(|_| BackupError::Corrupt)?;
        let prefix = format!("{}{CHUNKS}", self.prefix);
        let mut result = HashMap::new();
        for mut entry in entries {
            // New entries omit the common prefix. Read absolute keys used by older drafts.
            if super::super::valid_digest(&entry.object.key) {
                entry.object.key = format!("{prefix}{}", entry.object.key);
            }
            if entry.object.kind != CleanupKind::Chunk
                || !entry
                    .object
                    .key
                    .strip_prefix(&prefix)
                    .is_some_and(super::super::valid_digest)
                || result.insert(entry.object, entry.reason).is_some()
            {
                return Err(BackupError::Corrupt);
            }
        }
        Ok((result, Some(object.etag.ok_or(BackupError::Corrupt)?)))
    }
}

impl Guard<'_> {
    pub(super) async fn save_cleanup_policy(
        &mut self,
        policy: CleanupPolicy,
        etag: Option<&str>,
    ) -> Result<(), BackupError> {
        let key = format!("{}{POLICY_KEY}", self.store.prefix);
        let body = serde_json::to_vec(&policy).map_err(|_| BackupError::Corrupt)?;
        let saved = self
            .store
            .conditional_put(&key, body, "application/json", etag, None)
            .await;
        if !self.finish_mutation(saved)? {
            return Err(BackupError::Busy);
        }
        Ok(())
    }

    async fn save_cleanup_started(&mut self) -> Result<(), BackupError> {
        let marker = format!("{}{CLEANUP_STARTED}", self.store.prefix);
        let created = self
            .store
            .conditional_put(&marker, Vec::new(), "application/octet-stream", None, None)
            .await;
        self.finish_mutation(created)?;
        Ok(())
    }

    pub(super) async fn save_chunk_journal(
        &mut self,
        entries: &HashMap<CleanupObject, CleanupReason>,
    ) -> Result<(), BackupError> {
        let (previous, etag) = self.store.read_chunk_journal().await?;
        if previous == *entries {
            return Ok(());
        }
        let key = format!("{}{CHUNK_JOURNAL}", self.store.prefix);
        if entries.is_empty() {
            let signature = self.signed_at_ms.map_or_else(single_attempt, signed_at);
            let result = self
                .store
                .conditional_delete(&key, etag.as_deref(), signature)
                .await;
            return self
                .finish_mutation(result)?
                .then_some(())
                .ok_or(BackupError::Busy);
        }
        let records: Vec<_> = entries
            .iter()
            .map(|(object, reason)| journal_entry(object, *reason))
            .collect();
        let body = serde_json::to_vec(&records).map_err(|_| BackupError::Unavailable)?;
        if body.len() > CHUNK_JOURNAL_LIMIT {
            return Err(BackupError::Unavailable);
        }
        let result = self
            .store
            .conditional_put(&key, body, "application/json", etag.as_deref(), None)
            .await;
        if !self.finish_mutation(result)? {
            return Err(BackupError::Busy);
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) async fn delete_approved(
        &mut self,
        object: &CleanupObject,
    ) -> Result<bool, BackupError> {
        let result = self
            .store
            .conditional_delete(&object.key, Some(&object.etag), single_attempt())
            .await;
        self.finish_mutation(result)
    }
}

#[cfg(test)]
async fn cleanup_checkpoint(stage: &str, holder: Option<Uuid>) {
    if std::env::var("PP_TEST_GC_STAGE").as_deref() == Ok(stage) {
        let path = std::env::var_os("PP_TEST_CRASH_MARKER").unwrap();
        fs::write(path, holder.unwrap_or_default().to_string()).unwrap();
        std::future::pending::<()>().await;
    }
}

async fn sleep_until_next_batch(deadline: Instant) {
    let _ = timeout_at(deadline, sleep(TRANSFER_WINDOW)).await;
}

#[cfg(test)]
pub(in crate::backup) struct TestGcReport {
    pub(super) expired_manifests: u64,
    pub(super) unreferenced_chunks: u64,
    pub(super) registrations: Option<Registrations>,
    pub(super) status: CleanupStatus,
}

#[cfg(test)]
impl S3 {
    pub(in crate::backup) async fn gc(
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
    fn manifest_cache_discards_abandoned_directories_and_keys_entries_by_etag() {
        let data = tempfile::tempdir().unwrap();
        let mut cache = ManifestCache::in_data_dir(data.path().to_owned()).unwrap();
        let active = cache.directory.path().to_owned();
        let abandoned = active.parent().unwrap().join("inventory-abandoned");
        fs::create_dir(&abandoned).unwrap();
        fs::write(abandoned.join("lease"), b"").unwrap();
        let other = ManifestCache::in_data_dir(data.path().to_owned()).unwrap();
        assert!(active.is_dir());
        assert!(!abandoned.exists());
        assert_ne!(other.directory.path(), active);

        let id = Uuid::new_v4();
        let object = CleanupObject {
            key: format!("manifests/{id}.json"),
            etag: "old".into(),
            bytes: 101,
            modified_at_ms: 1,
            kind: CleanupKind::Snapshot,
        };
        cache.remember(Snapshot {
            object: object.clone(),
            header: SnapshotHeader {
                id,
                source: None,
                generation: INITIAL_GENERATION,
                sequence: None,
                captured_at: 1,
                published_at: 1,
            },
            sandbox: id,
            references: CachedReferences::Inline(Box::default()),
        });
        let mut replaced = object.clone();
        replaced.etag = "new".into();
        assert!(cache.cached(&object).is_some());
        assert!(cache.cached(&replaced).is_none());
    }

    #[test]
    fn an_expired_cleanup_wait_cannot_block_new_transfers() {
        let mut state = Coordination::default();
        state
            .extra
            .insert(WAITING_FIELD.into(), serde_json::json!(10_000));
        assert!(state.cleanup_waiting(9_999));
        assert!(!state.cleanup_waiting(10_000));
        assert!(state.cleanup_waiting(0));
        assert!(!state.cleanup_waiting(10_000 + WAITING_CLOCK_SKEW_MS));
        state.clear_cleanup_waiting();
        assert!(!state.cleanup_waiting(9_999));
    }

    #[tokio::test]
    async fn a_preview_caps_the_oldest_eligible_objects_and_leaves_the_rest_for_later() {
        let sandbox = Uuid::new_v4();
        let mut inventory = Inventory::default();
        inventory
            .retired
            .deleted
            .insert(sandbox, INITIAL_GENERATION);
        for i in (1..=MAX_PREVIEW_OBJECTS + 2).rev() {
            let id = Uuid::from_u128(i as u128);
            inventory.snapshots.push(Arc::new(Snapshot {
                object: CleanupObject {
                    key: format!("manifests/{id}.json"),
                    etag: id.to_string(),
                    bytes: 1,
                    modified_at_ms: i as i64,
                    kind: CleanupKind::Snapshot,
                },
                header: SnapshotHeader {
                    id,
                    source: Some(sandbox),
                    generation: INITIAL_GENERATION,
                    sequence: None,
                    captured_at: i as u64,
                    published_at: i as i64,
                },
                sandbox,
                references: CachedReferences::Inline(Box::default()),
            }));
        }
        let policy = CleanupPolicy {
            retention_days: NonZeroU16::MIN,
            tiered_retention: false,
        };
        let index = inventory.snapshots.len() - MAX_PREVIEW_OBJECTS;
        let digest = [42; 32];
        Arc::get_mut(&mut inventory.snapshots[index])
            .unwrap()
            .references = CachedReferences::Inline(Box::new([digest]));
        Arc::get_mut(&mut inventory.snapshots[index + 1])
            .unwrap()
            .references = CachedReferences::Inline(Box::new([digest]));
        inventory.chunks.push((
            digest,
            CleanupObject {
                key: format!("chunks/{}", "2a".repeat(32)),
                etag: "stable".into(),
                bytes: 1,
                modified_at_ms: 1,
                kind: CleanupKind::Chunk,
            },
        ));
        let first = inventory
            .select(2 * ORPHAN_GRACE_MS, policy, None, &HashMap::new(), true)
            .await
            .unwrap();
        assert_eq!(first.objects.len(), MAX_PREVIEW_OBJECTS - 1);
        assert!(first.more_remaining);
        assert_eq!(first.objects.front().unwrap().object.modified_at_ms, 1);
        assert_eq!(
            first.objects.back().unwrap().object.modified_at_ms,
            MAX_PREVIEW_OBJECTS as i64 - 1
        );
        let removed: HashSet<_> = first.objects.iter().map(|entry| &entry.object).collect();
        inventory
            .snapshots
            .retain(|snapshot| !removed.contains(&snapshot.object));
        let next = inventory
            .select(2 * ORPHAN_GRACE_MS, policy, None, &HashMap::new(), true)
            .await
            .unwrap();
        assert_eq!(next.objects.len(), 4);
        assert!(!next.more_remaining);
        assert_eq!(next.objects.back().unwrap().object.kind, CleanupKind::Chunk);
    }

    #[tokio::test]
    async fn old_unreferenced_chunks_have_an_independent_limit_and_keep_live_references() {
        let mut inventory = Inventory::default();
        let saved = Uuid::new_v4();
        let shared = [0; 32];
        inventory.snapshots.push(Arc::new(Snapshot {
            object: CleanupObject {
                key: format!("manifests/{saved}.json"),
                etag: saved.to_string(),
                bytes: 10,
                modified_at_ms: 1,
                kind: CleanupKind::Snapshot,
            },
            header: SnapshotHeader {
                id: saved,
                source: None,
                generation: INITIAL_GENERATION,
                sequence: None,
                captured_at: 1,
                published_at: 1,
            },
            sandbox: saved,
            references: CachedReferences::Inline(Box::new([shared])),
        }));
        for i in 0..=MAX_PREVIEW_ORPHANS + 1 {
            let key = format!("chunks/{i:064x}");
            let object = CleanupObject {
                etag: key.clone(),
                key,
                bytes: 4 * crate::backup::MIB,
                modified_at_ms: 1,
                kind: CleanupKind::Chunk,
            };
            let mut digest = [0; 32];
            digest[..8].copy_from_slice(&(i as u64).to_le_bytes());
            inventory.chunks.push((digest, object));
        }
        let kept = inventory.chunks[0].1.clone();
        let policy = CleanupPolicy {
            retention_days: NonZeroU16::MIN,
            tiered_retention: false,
        };
        let journal = HashMap::from([(kept.clone(), CleanupReason::Deleted)]);
        let selected = inventory
            .select(2 * ORPHAN_GRACE_MS, policy, None, &journal, true)
            .await
            .unwrap();
        assert_eq!(selected.safety_stop, None);
        assert!(selected.more_remaining);
        assert_eq!(selected.objects.len(), MAX_PREVIEW_ORPHANS);
        assert!(!selected.objects.iter().any(|entry| entry.object == kept));
        assert!(!selected.explained_chunks.contains_key(&kept));
    }

    #[test]
    fn the_byte_threshold_still_applies_to_unexplained_backup_deletions() {
        let stored = CleanupTotals {
            snapshots: 3,
            bytes: 100,
            ..Default::default()
        };
        let unexplained = CleanupTotals {
            snapshots: 1,
            bytes: 51,
            ..Default::default()
        };
        assert_eq!(
            cleanup_safety_stop(stored, unexplained),
            Some(CleanupStopReason::MoreThanHalfOfBytes)
        );
    }

    #[test]
    fn the_journal_budget_takes_whole_manifest_groups() {
        let mut budget = RunCost::default();
        let group = RunCost {
            objects: 4001,
            journal_bytes: CHUNK_JOURNAL_LIMIT / 3 + 1,
        };
        assert!(budget.admit(group));
        assert!(budget.admit(group));
        assert!(!budget.admit(group));
        assert_eq!(budget.objects, 8002);
        assert!(budget.admit(RunCost {
            objects: 4,
            journal_bytes: 1024
        }));
    }

    #[test]
    fn sixty_days_of_five_minute_backups_reach_steady_storage() {
        const TICKS_PER_DAY: i64 = 288;
        const TICK_MS: i64 = 300_000;
        const RETENTION: i64 = 7 * ORPHAN_GRACE_MS;
        const DAYS: i64 = 60;
        const OUTAGE: i64 = 14;
        let policy = CleanupPolicy {
            retention_days: NonZeroU16::new(7).unwrap(),
            tiered_retention: true,
        };
        let shard = CleanupObject {
            key: format!("chunks/{}", "f".repeat(64)),
            etag: format!("\"{}\"", "a".repeat(32)),
            bytes: crate::backup::CHUNK,
            modified_at_ms: 1,
            kind: CleanupKind::Chunk,
        };
        let journal_bytes = journal_size(&shard, CleanupReason::RetentionSchedule).unwrap();
        for sandboxes in [12, 50, 100] {
            for changes in [1, 4] {
                // Identical schedules across independent sandboxes allow the
                // real retention function to run on a single representative
                // timeline. Each backup contributes its actual object-group
                // cost; each change is a distinct chunk in this workload.
                let one_sandbox = Uuid::new_v4();
                let mut slots = Vec::new();
                let mut stored = Vec::new();
                let mut rounds_per_day = Vec::new();
                let mut seconds_per_day = Vec::new();
                for day in 1..=DAYS {
                    let now = day * ORPHAN_GRACE_MS;
                    slots.extend((now - ORPHAN_GRACE_MS..now).step_by(TICK_MS as usize));
                    assert!(slots.len() >= TICKS_PER_DAY as usize);
                    let mut rounds = 0;
                    let mut seconds = 0.0;
                    if day > OUTAGE {
                        let mut keep = Keep::new(now, now - RETENTION, policy.tiered_retention);
                        let key = |slot| ManifestKey {
                            id: Uuid::from_u128(slot as u128),
                            source: Some(one_sandbox),
                        };
                        let mut historic = HashSet::new();
                        for &slot in &slots {
                            let protected = keep.register(
                                key(slot),
                                one_sandbox,
                                INITIAL_GENERATION,
                                true,
                                SnapshotTime {
                                    captured_at: slot as u64,
                                    published_at: Some(slot),
                                },
                            );
                            if slot >= now - ORPHAN_GRACE_MS || protected {
                                historic.insert(slot);
                            }
                        }
                        let retained = keep.retained();
                        let retired_slots = slots
                            .iter()
                            .filter(|&&slot| {
                                !historic.contains(&slot) && !retained.contains(&key(slot))
                            })
                            .count();
                        let mut pending = retired_slots * sandboxes;
                        let mut manifests = slots.len() * sandboxes;
                        while pending > 0 {
                            let mut count = 0;
                            let mut run = RunCost::default();
                            while count < pending
                                && run.admit(RunCost {
                                    objects: changes + 1,
                                    journal_bytes: changes * journal_bytes,
                                })
                            {
                                count += 1;
                            }
                            assert!(count > 0);
                            rounds += 1;
                            // Estimate two scans with 16 readers and deletes
                            // with 8 workers at a 50 ms request RTT, plus the
                            // real transfer window between delete batches.
                            let scans = 2 * manifests.div_ceil(INVENTORY_CONCURRENCY);
                            let delete_waves = run.objects.div_ceil(DELETE_CONCURRENCY);
                            let batches = run.objects.div_ceil(BATCH_OBJECTS);
                            seconds += (scans + delete_waves) as f64 * 0.05
                                + batches as f64 * TRANSFER_WINDOW.as_secs_f64();
                            manifests -= count;
                            pending -= count;
                        }
                        slots.retain(|&slot| {
                            historic.contains(&slot) || retained.contains(&key(slot))
                        });
                    }
                    stored.push(
                        slots.len() * sandboxes * (changes * crate::backup::CHUNK as usize + 1024),
                    );
                    rounds_per_day.push(rounds);
                    seconds_per_day.push(seconds);
                }
                let steady = *stored.last().unwrap();
                assert!(stored[OUTAGE as usize - 1] > steady * 5);
                assert!(stored[45..].iter().all(|&bytes| bytes == steady));
                assert!(rounds_per_day[OUTAGE as usize] > 1);
                println!(
                    "{sandboxes:3} sandboxes, {changes} chunks/backup: peak {:.1} GiB, steady {:.1} GiB; catch-up {} rounds/{:.1} s, steady {} rounds/{:.1} s per day (model)",
                    *stored.iter().max().unwrap() as f64 / (1_u64 << 30) as f64,
                    steady as f64 / (1_u64 << 30) as f64,
                    rounds_per_day[OUTAGE as usize],
                    seconds_per_day[OUTAGE as usize],
                    rounds_per_day[DAYS as usize - 1],
                    seconds_per_day[DAYS as usize - 1],
                );
            }
        }
    }

    #[test]
    fn only_an_exactly_configured_policy_is_established_for_a_first_run() {
        let policy = |days, tiered_retention| CleanupPolicy {
            retention_days: NonZeroU16::new(days).unwrap(),
            tiered_retention,
        };
        assert_eq!(configured_policy(Some("7"), None), Some(policy(7, false)));
        assert_eq!(
            configured_policy(Some("7"), Some("1")),
            Some(policy(7, true))
        );
        assert_eq!(
            configured_policy(Some("7"), Some("false")),
            Some(policy(7, false))
        );
        for (days, tiered) in [
            (None, Some("1")),
            (Some("0"), Some("1")),
            (Some("7"), Some("yes")),
        ] {
            assert_eq!(configured_policy(days, tiered), None);
        }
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
                                sequence: None,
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
                    .select(start + ORPHAN_GRACE_MS, policy, None, &HashMap::new(), true)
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

    #[tokio::test]
    async fn previously_approved_and_journaled_chunks_do_not_use_the_new_orphan_budget() {
        let mut inventory = Inventory::default();
        for i in 0..MAX_PREVIEW_ORPHANS + 2 {
            let mut digest = [0; 32];
            digest[..8].copy_from_slice(&(i as u64).to_le_bytes());
            inventory.chunks.push((
                digest,
                CleanupObject {
                    key: format!("chunks/{i:064x}"),
                    etag: "stable".into(),
                    bytes: 1,
                    modified_at_ms: 0,
                    kind: CleanupKind::Chunk,
                },
            ));
        }
        let policy = CleanupPolicy {
            retention_days: NonZeroU16::MIN,
            tiered_retention: false,
        };
        let now = 2 * ORPHAN_GRACE_MS;
        let approved = inventory
            .chunks
            .iter()
            .map(|(_, object)| object.clone())
            .collect();
        let apply = inventory
            .select(now, policy, Some(&approved), &HashMap::new(), true)
            .await
            .unwrap();
        assert_eq!(apply.objects.len(), MAX_PREVIEW_ORPHANS + 2);
        assert!(!apply.more_remaining);

        // Only one chunk carries a journal record. It leaves in addition
        // to the entire orphan allowance, with one old orphan still to do.
        let explained = HashMap::from([(
            inventory.chunks.last().unwrap().1.clone(),
            CleanupReason::Deleted,
        )]);
        let preview = inventory
            .select(now, policy, None, &explained, true)
            .await
            .unwrap();
        assert_eq!(preview.objects.len(), MAX_PREVIEW_ORPHANS + 1);
        assert_eq!(
            preview.objects.back().unwrap().reason,
            CleanupReason::Deleted
        );
        assert!(preview.more_remaining);
    }

    fn shared_chunk_inventory(modified_at_ms: i64) -> (Inventory, CleanupPolicy) {
        let digest = [42; 32];
        let sandbox = Uuid::new_v4();
        let mut inventory = Inventory::default();
        inventory
            .retired
            .deleted
            .insert(sandbox, INITIAL_GENERATION);
        for age in 1..=2 {
            let id = Uuid::from_u128(age as u128);
            inventory.snapshots.push(Arc::new(Snapshot {
                object: CleanupObject {
                    key: format!("manifests/{id}.json"),
                    etag: id.to_string(),
                    bytes: 1,
                    modified_at_ms: age,
                    kind: CleanupKind::Snapshot,
                },
                header: SnapshotHeader {
                    id,
                    source: Some(sandbox),
                    generation: INITIAL_GENERATION,
                    sequence: None,
                    captured_at: age as u64,
                    published_at: age,
                },
                sandbox,
                references: CachedReferences::Inline(Box::new([digest])),
            }));
        }
        inventory.chunks.push((
            digest,
            CleanupObject {
                key: format!("chunks/{}", "2a".repeat(32)),
                etag: "chunk".into(),
                bytes: 1,
                modified_at_ms,
                kind: CleanupKind::Chunk,
            },
        ));
        let policy = CleanupPolicy {
            retention_days: NonZeroU16::MIN,
            tiered_retention: false,
        };
        (inventory, policy)
    }

    #[tokio::test]
    async fn a_shared_chunk_within_the_grace_period_keeps_its_last_manifest() {
        let now = 2 * ORPHAN_GRACE_MS;
        let (inventory, policy) = shared_chunk_inventory(now - ORPHAN_GRACE_MS);
        let selected = inventory
            .select(now, policy, None, &HashMap::new(), true)
            .await
            .unwrap();
        assert_eq!(selected.objects.len(), 1);
        assert_eq!(selected.objects[0].object, inventory.snapshots[0].object);
        let selected = inventory
            .select(now + 1, policy, None, &HashMap::new(), true)
            .await
            .unwrap();
        assert_eq!(selected.objects.len(), 3);
        assert_eq!(selected.objects[2].object, inventory.chunks[0].1);
    }

    #[tokio::test]
    async fn cleanup_never_retires_the_last_manifest_for_an_unapproved_chunk() {
        let (inventory, policy) = shared_chunk_inventory(0);
        let approved = inventory
            .snapshots
            .iter()
            .map(|snap| snap.object.clone())
            .collect();
        let selected = inventory
            .select(
                2 * ORPHAN_GRACE_MS,
                policy,
                Some(&approved),
                &HashMap::new(),
                true,
            )
            .await
            .unwrap();
        assert_eq!(selected.objects.len(), 1);
        assert_eq!(selected.objects[0].object, inventory.snapshots[0].object);
    }

    #[tokio::test]
    async fn a_shared_chunk_is_eligible_only_with_its_last_manifest() {
        let (inventory, policy) = shared_chunk_inventory(0);
        let approved = HashSet::from([
            inventory.snapshots[0].object.clone(),
            inventory.chunks[0].1.clone(),
        ]);
        let selected = inventory
            .select(
                2 * ORPHAN_GRACE_MS,
                policy,
                Some(&approved),
                &HashMap::new(),
                true,
            )
            .await
            .unwrap();
        assert_eq!(selected.objects.len(), 1);
        assert_eq!(selected.objects[0].object, inventory.snapshots[0].object);
        let approved = HashSet::from([
            inventory.snapshots[0].object.clone(),
            inventory.snapshots[1].object.clone(),
            inventory.chunks[0].1.clone(),
        ]);
        let selected = inventory
            .select(
                2 * ORPHAN_GRACE_MS,
                policy,
                Some(&approved),
                &HashMap::new(),
                true,
            )
            .await
            .unwrap();
        assert_eq!(
            selected
                .objects
                .into_iter()
                .map(|entry| entry.object)
                .collect::<Vec<_>>(),
            [
                inventory.snapshots[0].object.clone(),
                inventory.snapshots[1].object.clone(),
                inventory.chunks[0].1.clone(),
            ]
        );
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
            more_remaining: false,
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
            more_remaining: false,
            explained_chunks: HashMap::new(),
        };
        assert!(!valid_retirement_claims(&preview, &selected));
        selected.objects[0].reason = CleanupReason::Deleted;
        assert!(valid_retirement_claims(&preview, &selected));
    }
}
