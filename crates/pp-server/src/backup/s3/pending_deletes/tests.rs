use super::{super::*, *};
use crate::backup::{
    BackupService, Chunk, DEFAULT_COORDINATION_STALE_SECONDS, DEFAULT_FULL_VERIFY, MIB, Policy,
    checksum,
    s3::{
        gc::{CleanupResult, CleanupStatus, CleanupStopReason, CleanupTiming},
        gc_fault_tests::{ACCOUNT, Fault, MemoryBucket, NOW, Write, bucket, millis, policy},
    },
    tests::manifest,
};
use std::sync::Mutex;
use tokio::sync::Notify;

// The bucket starts at 07:28:00 on the first day.
const ALMOST_A_DAY_LATER: &str = "Thu, 22 Oct 2015 07:27:58 GMT";
const A_DAY_LATER: &str = "Thu, 22 Oct 2015 07:28:02 GMT";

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
        let holder = self.coordination().await.gc.unwrap().holder();
        let clear = self.store.clear_holder(holder, true, |_| Ok(()));
        clear.await.unwrap();
        holder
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
        self.store
            .all_exist(self.store.chunks_of(backup))
            .await
            .unwrap()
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
        assert_eq!(fixture.coordination().await.unfinished_cleanups(None), 0);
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
async fn a_list_stays_if_the_storage_accepts_old_deletes() {
    let fixture = Fixture::new().await;
    let shared = block(7);
    fixture.put(&shared);
    fixture.lose_cleanup().await;
    fixture.state.lock().unwrap().ignores_signing_time = true;
    fixture.set_clock(A_DAY_LATER);
    assert_eq!(fixture.clean().await.status, CleanupStatus::Complete);
    let refused = fixture.back_up(&shared).await;
    assert_eq!(refused, Err(BackupError::UnfinishedCleanup));
    fixture.state.lock().unwrap().ignores_signing_time = false;
    assert_eq!(fixture.clean().await.status, CleanupStatus::Complete);
    fixture.back_up(&shared).await.unwrap();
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
    assert_eq!(fixture.coordination().await.unfinished_cleanups(None), 0);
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
    let key = store.chunk_key(&checksum(&data));
    let now = store.cleanup_now().await.unwrap() as u64;
    let minutes = |minutes: u64| now - minutes * 60_000;
    assert!(store.refuses_deletes_signed_at(minutes(16)).await.unwrap());
    assert!(!store.refuses_deletes_signed_at(minutes(14)).await.unwrap());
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
