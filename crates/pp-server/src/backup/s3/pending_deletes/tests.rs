use super::{super::*, *};
use crate::backup::{
    BackupService, Chunk, DEFAULT_COORDINATION_STALE_SECONDS, DEFAULT_FULL_VERIFY, MIB, Policy,
    checksum,
    s3::{
        gc::{
            BATCH_OBJECTS, CleanupKind, CleanupObject, CleanupReason, CleanupResult, CleanupStatus,
            CleanupStopReason, CleanupTiming,
        },
        gc_fault_tests::{
            ACCOUNT, Fault, MemoryBucket, NOW, ScanPause, Write, bucket, millis, policy,
        },
    },
    tests::manifest,
};
use std::sync::Mutex;
use tokio::sync::Notify;

// The bucket starts at 07:28:00 on the first day.
const ALMOST_A_DAY_LATER: &str = "Thu, 22 Oct 2015 07:27:58 GMT";
const A_DAY_LATER: &str = "Thu, 22 Oct 2015 07:28:02 GMT";

const ALMOST_HALF_AN_HOUR_LATER: &str = "Wed, 21 Oct 2015 07:57:58 GMT";
const HALF_AN_HOUR_LATER: &str = "Wed, 21 Oct 2015 07:58:02 GMT";

impl Coordination {
    /// Whether the cleanup that holds the lock said that it deletes this.
    pub(in crate::backup::s3) fn lock_lists(&self, key: &str) -> bool {
        let holder = self.gc.as_ref().map(Registration::holder);
        self.deletes().unwrap().lists.iter().any(|list| {
            let files = list.files.as_ref();
            Some(list.cleanup) == holder
                && files.is_some_and(|files| files.contains(&short_hash(key)))
        })
    }
}

impl S3 {
    pub(in crate::backup) async fn has_blocks_of(&self, backup: &Manifest) -> bool {
        self.all_exist(self.chunks_of(backup)).await.unwrap()
    }

    /// A cleanup that wanted to delete this file, whose server died, and whose lock an
    /// operator cleared.
    pub(in crate::backup) async fn lose_cleanup(&self, key: &str) {
        let batch = Batch {
            keys: vec![format!("{}{key}", self.prefix)],
            first: false,
        };
        let guard = self
            .acquire_with_deadline(true, None, None, None, None, Some(&batch))
            .await
            .unwrap();
        self.clear_holder(guard.id, true, |_| Ok(())).await.unwrap();
    }

    /// A cleanup dies with its lock while S3 has its delete of this block.
    pub(in crate::backup) async fn lose_cleanup_of(
        &self,
        block: &[u8],
        state: &Arc<Mutex<MemoryBucket>>,
    ) {
        let preview = self.preview_gc(NOW, policy()).await.unwrap();
        let first = self.apply_gc(NOW, preview, CleanupTiming::default());
        assert_eq!(first.await.status, CleanupStatus::Complete);
        let held = Arc::new(Notify::new());
        {
            let mut state = state.lock().unwrap();
            let object = (format!("\"{}\"", checksum(block)), block.to_vec());
            state
                .objects
                .insert(self.chunk_key(&checksum(block)), object);
            state.hold_delete = Some(Arc::clone(&held));
        }
        let preview = self.preview_gc(NOW, policy()).await.unwrap();
        let store = self.clone();
        let cleanup =
            tokio::spawn(
                async move { store.apply_gc(NOW, preview, CleanupTiming::default()).await },
            );
        tokio::time::timeout(Duration::from_secs(5), held.notified())
            .await
            .unwrap();
        cleanup.abort();
        let _ = cleanup.await;
    }
}

struct Fixture {
    store: S3,
    state: Arc<Mutex<MemoryBucket>>,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Fixture {
    async fn new() -> Self {
        let (store, state, server) = bucket(Write::Other, Fault::RefuseFor(Duration::ZERO)).await;
        state.lock().unwrap().objects.clear();
        let fixture = Self {
            store,
            state,
            server,
        };
        // A bucket in which cleanup has run before.
        assert_eq!(fixture.clean().await.status, CleanupStatus::Complete);
        fixture
    }

    async fn clean(&self) -> CleanupResult {
        let preview = self.store.preview_gc(NOW, policy()).await.unwrap();
        self.store
            .apply_gc(NOW, preview, CleanupTiming::default())
            .await
    }

    /// As real S3 does, this gives the same content the same ETag.
    fn put(&self, block: &[u8]) -> String {
        let key = self.store.chunk_key(&checksum(block));
        let object = (format!("\"{}\"", checksum(block)), block.to_vec());
        let mut state = self.state.lock().unwrap();
        state.objects.insert(key.clone(), object);
        key
    }

    fn has(&self, key: &str) -> bool {
        self.state.lock().unwrap().objects.contains_key(key)
    }

    /// A cleanup dies while S3 has its last delete and has not answered. An operator clears
    /// its lock.
    async fn lose_cleanup(&self) -> Uuid {
        let holder = self.kill_cleanup().await;
        self.clear_lock(holder).await;
        holder
    }

    async fn clear_lock(&self, holder: Uuid) {
        let clear = self.store.clear_holder(holder, true, |_| Ok(()));
        clear.await.unwrap();
    }

    /// What a server does every minute.
    async fn server_looks(&self) {
        let service = BackupService::new(
            Some(self.store.clone()),
            Policy::default(),
            MIB,
            MIB,
            DEFAULT_FULL_VERIFY,
            DEFAULT_COORDINATION_STALE_SECONDS,
        );
        service.poll_coordination().await;
    }

    fn blocks(&self) -> Vec<String> {
        let state = self.state.lock().unwrap();
        let keys = state.objects.keys();
        keys.filter(|key| key.starts_with("test/chunks/"))
            .cloned()
            .collect()
    }

    async fn kill_cleanup(&self) -> Uuid {
        let held = Arc::new(Notify::new());
        self.state.lock().unwrap().hold_delete = Some(Arc::clone(&held));
        let preview = self.store.preview_gc(NOW, policy()).await.unwrap();
        let store = self.store.clone();
        let cleanup =
            tokio::spawn(
                async move { store.apply_gc(NOW, preview, CleanupTiming::default()).await },
            );
        tokio::time::timeout(Duration::from_secs(5), held.notified())
            .await
            .unwrap();
        cleanup.abort();
        let _ = cleanup.await;
        self.coordination().await.gc.unwrap().holder()
    }

    async fn coordination(&self) -> Coordination {
        let key = "test/coordination.json";
        self.store.read_coordination(key).await.unwrap().0
    }

    fn set_clock(&self, date: &'static str) {
        self.state.lock().unwrap().storage_date = date;
    }

    /// What a server does for a sandbox whose disk has this one block.
    async fn back_up(&self, block: &[u8]) -> Result<Manifest, BackupError> {
        let mut backup = manifest();
        backup.id = Uuid::new_v4();
        backup.source.id = Uuid::new_v4();
        backup.account_id = Some(ACCOUNT.to_owned());
        backup.chunks = vec![Chunk {
            index: 0,
            sha256: checksum(block),
        }];
        let mut guard = self.store.transfer().await?;
        guard.put_chunk(&checksum(block), block.to_vec()).await?;
        let committed = guard.commit(&backup, INITIAL_GENERATION).await;
        // A refused backup leaves nothing that blocks the next one.
        guard.release().await?;
        // The bucket gives every upload a new ETag. S3 does not.
        self.put(block);
        committed.map(|()| backup)
    }

    async fn is_whole(&self, backup: &Manifest) -> bool {
        self.store.has_blocks_of(backup).await
    }
}

fn block(byte: u8) -> Vec<u8> {
    vec![byte; manifest().disk.bytes.min(crate::backup::CHUNK) as usize]
}

#[tokio::test]
async fn backups_that_share_a_block_of_a_lost_cleanup_succeed_again() {
    // The last delete arrives before the backups try, between them, or after all.
    for arrives in ["at once", "between", "after"] {
        let fixture = Fixture::new().await;
        let shared = block(7);
        let key = fixture.put(&shared);
        fixture.lose_cleanup().await;
        let deliver = || fixture.state.lock().unwrap().deliver_held();
        if arrives == "at once" {
            assert_eq!(deliver(), 1);
            assert!(!fixture.has(&key));
        }
        for _ in 0..2 {
            let refused = fixture.back_up(&shared).await;
            assert_eq!(refused, Err(BackupError::UnfinishedCleanup), "{arrives}");
        }
        // The block that was uploaded again is the one that the old delete asks for.
        assert!(fixture.has(&key));
        if arrives == "between" {
            assert_eq!(deliver(), 1);
            assert!(!fixture.has(&key));
        }
        // Everything else goes on.
        let other = fixture.back_up(&block(8)).await.unwrap();

        fixture.set_clock(ALMOST_A_DAY_LATER);
        assert_eq!(fixture.clean().await.status, CleanupStatus::Complete);
        let refused = fixture.back_up(&shared).await;
        assert_eq!(refused, Err(BackupError::UnfinishedCleanup), "{arrives}");

        fixture.set_clock(A_DAY_LATER);
        assert_eq!(fixture.clean().await.status, CleanupStatus::Complete);
        assert_eq!(fixture.coordination().await.unfinished_cleanups(), 0);
        let first = fixture.back_up(&shared).await.unwrap();
        let second = fixture.back_up(&shared).await.unwrap();
        // Now S3 refuses it, although the ETag is the same.
        let late = fixture.state.lock().unwrap().held.len();
        assert_eq!(late, usize::from(arrives == "after"));
        assert_eq!(deliver(), 0);
        for backup in [other, first, second] {
            assert!(fixture.is_whole(&backup).await, "{arrives}");
        }
    }
}

#[tokio::test]
async fn every_delete_is_signed_with_the_time_of_the_lock_on_the_clock_of_s3() {
    let fixture = Fixture::new().await;
    fixture.put(&block(7));
    let held = Arc::new(Notify::new());
    fixture.state.lock().unwrap().hold_delete = Some(Arc::clone(&held));
    let preview = fixture.store.preview_gc(NOW, policy()).await.unwrap();
    let store = fixture.store.clone();
    let cleanup =
        tokio::spawn(async move { store.apply_gc(NOW, preview, CleanupTiming::default()).await });
    tokio::time::timeout(Duration::from_secs(5), held.notified())
        .await
        .unwrap();
    // The clock of this computer is years ahead of the bucket, which does not matter.
    let started = millis(fixture.state.lock().unwrap().storage_date);
    let listed = fixture.coordination().await.deletes().unwrap();
    assert_eq!(listed.lists.len(), 1);
    assert_eq!(listed.lists[0].signed_at_ms, Some(started as u64));
    cleanup.abort();

    // A process that stood still and goes on: what it sends now is as old as its lock.
    let signature = signed_at(started as u64);
    fixture.set_clock("Wed, 21 Oct 2015 07:44:00 GMT");
    let key = fixture.put(&block(8));
    let etag = fixture.state.lock().unwrap().objects[&key].0.clone();
    for _ in 0..2 {
        let late = fixture
            .store
            .conditional_delete(&key, Some(&etag), signature.clone());
        assert_eq!(late.await, Err(MutationError::Denied));
    }
    assert!(fixture.has(&key));
    fixture.set_clock("Wed, 21 Oct 2015 07:42:00 GMT");
    let in_time = fixture
        .store
        .conditional_delete(&key, Some(&etag), signature);
    assert_eq!(in_time.await, Ok(true));
    let signed = fixture.state.lock().unwrap().signing_times.clone();
    assert_eq!(signed, [started, started]);
}

#[tokio::test]
async fn a_repeated_delete_keeps_its_signing_time() {
    let (store, state, server) = bucket(Write::Chunk, Fault::SlowDown).await;
    let report = store.apply_gc(
        NOW,
        store.preview_gc(NOW, policy()).await.unwrap(),
        CleanupTiming::default(),
    );
    assert_eq!(report.await.status, CleanupStatus::Complete);
    let state = state.lock().unwrap();
    assert!(state.signing_times.len() > 2);
    let started = millis(state.storage_date);
    assert!(state.signing_times.iter().all(|&signed| signed == started));
    server.abort();
}

#[tokio::test]
async fn the_delete_of_the_journal_is_as_old_as_the_lock() {
    let fixture = Fixture::new().await;
    let batch = Batch {
        keys: Vec::new(),
        first: false,
    };
    let lock = fixture
        .store
        .acquire_with_deadline(true, None, None, None, None, Some(&batch));
    let mut guard = lock.await.unwrap();
    let locked_at = guard.signed_at_ms.unwrap() as i64;
    let block = CleanupObject {
        key: fixture.put(&block(7)),
        etag: "etag".into(),
        bytes: 1,
        modified_at_ms: 1,
        kind: CleanupKind::Chunk,
    };
    let entries = [(block, CleanupReason::Deleted)].into();
    guard.save_chunk_journal(&entries).await.unwrap();
    // Every answer tells the SDK the time of S3, which it uses for other requests.
    fixture.set_clock("Wed, 21 Oct 2015 07:36:00 GMT");
    fixture.coordination().await;
    guard.save_chunk_journal(&Default::default()).await.unwrap();
    guard.release().await.unwrap();
    assert_eq!(fixture.state.lock().unwrap().signing_times, [locked_at]);
}

#[tokio::test]
async fn nothing_ends_without_the_proof_that_old_deletes_are_refused() {
    for holds_lock in [false, true] {
        let fixture = Fixture::new().await;
        let shared = block(7);
        fixture.put(&shared);
        let holder = fixture.kill_cleanup().await;
        if !holds_lock {
            fixture.clear_lock(holder).await;
        }
        fixture.set_clock(A_DAY_LATER);
        let before = fixture.coordination().await.extra[FIELD].clone();
        let is_unchanged = async || {
            let state = fixture.coordination().await;
            assert_eq!(state.gc.is_some(), holds_lock);
            assert_eq!(state.extra[FIELD], before);
        };
        for code in [
            "SlowDown",
            "InternalError",
            "AccessDenied",
            "RequestTimeout",
        ] {
            fixture.state.lock().unwrap().old_request_error = Some(code);
            let proof = fixture.store.end_dead_cleanups().await;
            assert_eq!(proof, Err(BackupError::Unavailable), "{code}");
            is_unchanged().await;
        }
        fixture.state.lock().unwrap().old_request_error = None;
        fixture.state.lock().unwrap().ignores_signing_time = true;
        assert_eq!(fixture.store.end_dead_cleanups().await, Ok(false));
        is_unchanged().await;
        if !holds_lock {
            // The next cleanup runs, but it does not forget the list either.
            assert_eq!(fixture.clean().await.status, CleanupStatus::Complete);
            assert_eq!(fixture.coordination().await.unfinished_cleanups(), 1);
            let refused = fixture.back_up(&shared).await;
            assert_eq!(refused, Err(BackupError::UnfinishedCleanup));
        }
        fixture.state.lock().unwrap().ignores_signing_time = false;
        fixture.server_looks().await;
        if holds_lock {
            fixture.server_looks().await;
        }
        fixture.back_up(&shared).await.unwrap();
    }
}

const MORE_THAN_A_BATCH: usize = BATCH_OBJECTS + 20;

fn small_blocks() -> impl Iterator<Item = Vec<u8>> {
    (0..MORE_THAN_A_BATCH).map(|n| n.to_be_bytes().to_vec())
}

async fn before_a_long_cleanup() -> Fixture {
    let fixture = Fixture::new().await;
    for block in small_blocks() {
        fixture.put(&block);
    }
    fixture.state.lock().unwrap().writes.clear();
    fixture
}

/// The cleanup stops at one of its writes and never runs again. Returns whether it left its
/// lock, and how many lists.
async fn stop_a_cleanup_for_good(step: usize, stored: bool) -> (bool, usize) {
    let fixture = before_a_long_cleanup().await;
    let preview = fixture.store.preview_gc(NOW, policy()).await.unwrap();
    fixture.state.lock().unwrap().gone_after = Some((step, stored));
    let run = fixture
        .store
        .apply_gc(NOW, preview, CleanupTiming::default());
    let _ = tokio::time::timeout(Duration::from_secs(3), run).await;
    fixture.state.lock().unwrap().come_back();

    let locked = fixture.coordination().await.gc.is_some();
    fixture.set_clock(ALMOST_HALF_AN_HOUR_LATER);
    fixture.server_looks().await;
    assert_eq!(fixture.coordination().await.gc.is_some(), locked);
    fixture.set_clock(HALF_AN_HOUR_LATER);
    fixture.server_looks().await;
    let state = fixture.coordination().await;
    assert!(state.gc.is_none());
    fixture.back_up(&block(9)).await.unwrap();
    let wait = |state: &Coordination| {
        let listed = state.pending_deletes();
        let keys = small_blocks().map(|block| fixture.store.chunk_key(&checksum(&block)));
        keys.filter(|key| listed.include(std::iter::once(key.clone())))
            .count()
    };
    let lists = state.unfinished_cleanups();
    assert_eq!(wait(&state) > 0, lists > 0);
    assert!(wait(&state) <= BATCH_OBJECTS);

    fixture.set_clock(A_DAY_LATER);
    fixture.server_looks().await;
    let state = fixture.coordination().await;
    assert_eq!((state.unfinished_cleanups(), wait(&state)), (0, 0));
    assert_eq!(fixture.state.lock().unwrap().unlisted, [""; 0]);
    (locked, lists)
}

#[tokio::test(flavor = "multi_thread")]
async fn servers_end_whatever_a_cleanup_left_without_another_cleanup() {
    let fixture = before_a_long_cleanup().await;
    let deleted = fixture.clean().await.deleted.chunks;
    assert_eq!(deleted, MORE_THAN_A_BATCH as u64);
    assert_eq!(fixture.state.lock().unwrap().unlisted, [""; 0]);
    let writes = fixture.state.lock().unwrap().writes.clone();
    let expected = [Write::Lock, Write::Chunk, Write::Release].repeat(2);
    let mut kinds = writes.clone();
    kinds.dedup();
    assert_eq!(kinds, expected);

    let mut runs = tokio::task::JoinSet::new();
    for step in 0..writes.len() {
        // Not those in the middle of a row of deletes.
        let same =
            |other: Option<usize>| other.and_then(|at| writes.get(at)) == Some(&writes[step]);
        if !(same(step.checked_sub(1)) && same(Some(step + 1))) {
            for stored in [false, true] {
                runs.spawn(
                    async move { (step, stored, stop_a_cleanup_for_good(step, stored).await) },
                );
            }
        }
    }
    while let Some(run) = runs.join_next().await {
        let (step, stored, left) = run.unwrap();
        let before = if stored {
            Some(step)
        } else {
            step.checked_sub(1)
        };
        let between = before.is_none_or(|last| writes[last] == Write::Release);
        let expected = if between { (false, 0) } else { (true, 1) };
        assert_eq!(left, expected, "{step} {stored}");
    }
}

#[tokio::test]
async fn a_cleanup_that_goes_on_after_its_lock_ended_deletes_nothing_and_stops() {
    let fixture = Fixture::new().await;
    for byte in 0..20 {
        fixture.put(&block(byte));
    }
    let pause = Arc::new(ScanPause::default());
    fixture.state.lock().unwrap().pause_delete = Some(Arc::clone(&pause));
    let preview = fixture.store.preview_gc(NOW, policy()).await.unwrap();
    let store = fixture.store.clone();
    let cleanup =
        tokio::spawn(async move { store.apply_gc(NOW, preview, CleanupTiming::default()).await });
    pause.reached.notified().await;
    // The others of its first eight deletes arrive.
    while fixture.blocks().len() > 13 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    fixture.set_clock(HALF_AN_HOUR_LATER);
    // Two servers at the same time.
    let (one, two) = (fixture.store.clone(), fixture.store.clone());
    let (one, two) = tokio::join!(one.end_dead_cleanups(), two.end_dead_cleanups());
    assert_eq!((one, two), (Ok(true), Ok(true)));
    assert!(fixture.coordination().await.gc.is_none());
    assert_eq!(fixture.coordination().await.unfinished_cleanups(), 1);
    // Another cleanup has the lock by now.
    let other = fixture.store.acquire(true, None).await.unwrap();
    let blocks = fixture.blocks();

    pause.resume.notify_one();
    let result = tokio::time::timeout(Duration::from_secs(20), cleanup);
    let result = result.await.unwrap().unwrap();
    assert_ne!(result.status, CleanupStatus::Complete);
    assert_eq!(fixture.blocks(), blocks);
    let holder = fixture.coordination().await.gc.unwrap().holder();
    assert_eq!(holder, other.id);
    other.release().await.unwrap();
}

#[tokio::test]
async fn a_backup_that_a_dead_cleanup_wanted_to_delete_can_be_restored() {
    let fixture = Fixture::new().await;
    let backup = fixture.back_up(&block(7)).await.unwrap();
    let source = backup.source.id;
    let batch = Batch {
        keys: vec![
            fixture.store.manifest_key(backup.id, Some(source)),
            fixture.store.chunk_key(&backup.chunks[0].sha256),
        ],
        first: false,
    };
    let lock = fixture
        .store
        .acquire_with_deadline(true, None, None, None, None, Some(&batch));
    // It stops with the lock, before its first delete.
    drop(lock.await.unwrap());
    fixture.set_clock(HALF_AN_HOUR_LATER);
    fixture.server_looks().await;
    assert_eq!(fixture.coordination().await.unfinished_cleanups(), 1);

    let mut restore = fixture.store.transfer().await.unwrap();
    let found = fixture.store.manifest(backup.id, Some(source));
    assert_eq!(found.await.unwrap(), backup);
    assert!(fixture.is_whole(&backup).await);
    let copy = Placement {
        sandbox_id: Uuid::new_v4(),
        generation: INITIAL_GENERATION,
    };
    restore.pin_source(&copy, source, backup.id).await.unwrap();
    restore.release().await.unwrap();

    // Later cleanups respect the pin, and the list is no reason to delete anything.
    for date in [HALF_AN_HOUR_LATER, A_DAY_LATER] {
        fixture.set_clock(date);
        assert_eq!(fixture.clean().await.deleted.snapshots, 0);
        assert!(fixture.is_whole(&backup).await);
    }
}

#[tokio::test]
async fn servers_end_a_list_while_cleanup_waits_for_an_approval() {
    let fixture = Fixture::new().await;
    let shared = block(7);
    fixture.put(&shared);
    fixture.lose_cleanup().await;
    let mut shorter = policy();
    shorter.retention_days = 1.try_into().unwrap();
    let preview = fixture.store.preview_gc(NOW, shorter).await.unwrap();
    assert_eq!(
        preview.safety_stop,
        Some(CleanupStopReason::RetentionPolicyChanged)
    );
    let stopped = fixture
        .store
        .apply_gc(NOW, preview, CleanupTiming::default());
    assert_eq!(stopped.await.status, CleanupStatus::SafetyStop);
    assert_eq!(fixture.coordination().await.unfinished_cleanups(), 1);
    let refused = fixture.back_up(&shared).await;
    assert_eq!(refused, Err(BackupError::UnfinishedCleanup));
    fixture.set_clock(A_DAY_LATER);
    fixture.server_looks().await;
    fixture.back_up(&shared).await.unwrap();
}

#[tokio::test]
async fn a_lock_of_an_older_form_stays() {
    let fixture = Fixture::new().await;
    // It did not say what it deletes, or when it signs.
    let old = fixture.store.acquire(true, None).await.unwrap();
    fixture.set_clock(A_DAY_LATER);
    fixture.server_looks().await;
    assert_eq!(fixture.coordination().await.gc.unwrap().holder(), old.id);
    let forget = fixture.store.update_coordination::<BackupError>(|state| {
        state.extra.remove(FIELD);
        Ok(())
    });
    forget.await.unwrap();
    fixture.server_looks().await;
    let seen = fixture.store.registrations().await.unwrap();
    assert_eq!(seen.gc.unwrap().holder, old.id);
}

#[tokio::test]
async fn cleanup_stops_before_it_would_have_to_forget_a_list() {
    let fixture = Fixture::new().await;
    for lost in 1..=MAX_LISTS {
        fixture.put(&[lost as u8]);
        fixture.lose_cleanup().await;
    }
    let keys = fixture.state.lock().unwrap().objects.clone();
    let stopped = fixture.clean().await;
    assert_eq!(stopped.status, CleanupStatus::Blocked);
    assert_eq!(
        stopped.reason,
        Some(CleanupStopReason::TooManyUnfinishedCleanups)
    );
    assert_eq!(fixture.state.lock().unwrap().objects, keys);
    let registrations = fixture.store.registrations().await.unwrap();
    assert!(registrations.gc.is_none());
    assert_eq!(registrations.unfinished_cleanups, MAX_LISTS);
    fixture.back_up(&block(9)).await.unwrap();

    fixture.set_clock(A_DAY_LATER);
    let result = fixture.clean().await;
    assert_eq!(result.status, CleanupStatus::Complete);
    // The others went while the next cleanup was being lost.
    assert_eq!(result.deleted.chunks, 1);
    assert_eq!(fixture.coordination().await.unfinished_cleanups(), 0);
}

#[tokio::test]
async fn the_owner_sees_why_and_until_when_backups_wait() {
    let fixture = Fixture::new().await;
    let service = BackupService::new(
        Some(fixture.store.clone()),
        Policy::default(),
        MIB,
        MIB,
        DEFAULT_FULL_VERIFY,
        DEFAULT_COORDINATION_STALE_SECONDS,
    );
    let health = async || {
        service.poll_coordination().await;
        serde_json::to_value(service.status(false).1.coordination.unwrap()).unwrap()
    };
    let calm = health().await;
    assert!(calm.get("unfinished_cleanups").is_none());
    assert!(calm.get("deletes_settle_at_ms").is_none());

    fixture.put(&block(7));
    // Its own list is not unfinished while a cleanup runs.
    let running = fixture.store.acquire(true, None).await.unwrap();
    assert!(health().await.get("unfinished_cleanups").is_none());
    running.release().await.unwrap();
    fixture.lose_cleanup().await;
    let waiting = health().await;
    assert_eq!(waiting["unfinished_cleanups"], 1);
    let started = millis(fixture.state.lock().unwrap().storage_date) as u64;
    assert_eq!(waiting["deletes_settle_at_ms"], started + SETTLED_AFTER_MS);
    assert_eq!(
        serde_json::json!(BackupError::UnfinishedCleanup),
        "unfinished_cleanup"
    );
}

#[tokio::test]
async fn a_bucket_remembers_whether_every_cleanup_said_what_it_deletes() {
    let fixture = Fixture::new().await;
    assert!(fixture.coordination().await.deletes().unwrap().complete);
    // An operator removed the file by hand, and the next cleanup made it again.
    let remove = |key: &str| drop(fixture.state.lock().unwrap().objects.remove(key));
    remove("test/coordination.json");
    fixture.clean().await;
    assert!(!fixture.coordination().await.deletes().unwrap().complete);

    // The lock of an older cleanup, which wrote no list, was cleared.
    let fixture = Fixture::new().await;
    let guard = fixture.store.acquire(true, None).await.unwrap();
    let holder = guard.id;
    let forget = fixture.store.update_coordination::<BackupError>(|state| {
        state.deletes_answered(holder);
        Ok(())
    });
    forget.await.unwrap();
    let clear = fixture.store.clear_holder(holder, true, |_| Ok(()));
    clear.await.unwrap();
    assert!(!fixture.coordination().await.deletes().unwrap().complete);
}

#[tokio::test]
async fn a_list_from_a_newer_version_holds_backups_and_is_not_changed() {
    let fixture = Fixture::new().await;
    let newer = serde_json::json!({"complete": true, "lists": [], "added": 1});
    let write = fixture.store.update_coordination::<BackupError>(|state| {
        state.extra.insert(FIELD.to_owned(), newer.clone());
        Ok(())
    });
    write.await.unwrap();
    let refused = fixture.back_up(&block(7)).await;
    assert_eq!(refused, Err(BackupError::UnfinishedCleanup));
    assert_ne!(fixture.clean().await.status, CleanupStatus::Complete);
    assert_eq!(fixture.coordination().await.extra[FIELD], newer);
}

#[tokio::test]
#[ignore = "requires MinIO and PP_BACKUP_* settings"]
async fn minio_state_backup_round_trip_refuses_deletes_that_were_signed_long_ago() {
    let store = recovery_tests::create_bucket().await;
    let data = block(7);
    store
        .put_chunk(&checksum(&data), data.clone())
        .await
        .unwrap();
    // Every server makes the file that the proof reads.
    store.transfer().await.unwrap().release().await.unwrap();
    let key = store.chunk_key(&checksum(&data));
    let now = store.cleanup_now().await.unwrap() as u64;
    let minutes = |minutes: u64| now - minutes * 60_000;
    assert!(store.refuses_requests_signed_at(minutes(16)).await.unwrap());
    assert!(!store.refuses_requests_signed_at(minutes(14)).await.unwrap());
    let etag = store.get_object(&key, data.len()).await.unwrap().etag;
    let late = store.conditional_delete(&key, etag.as_deref(), signed_at(minutes(16)));
    assert_eq!(late.await, Err(MutationError::Denied));
    assert!(
        store
            .chunk_exists(&checksum(&data), data.len())
            .await
            .unwrap()
    );
    let in_time = store.conditional_delete(&key, etag.as_deref(), signed_at(minutes(14)));
    assert_eq!(in_time.await, Ok(true));
    assert!(
        !store
            .chunk_exists(&checksum(&data), data.len())
            .await
            .unwrap()
    );
}
