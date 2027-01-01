use super::*;
use crate::backup::{
    Chunk, checksum,
    s3::{
        gc_fault_tests::{
            Fault, MemoryBucket, NOW, Write, bucket, pause_after_reading_manifests, policy,
        },
        recovery_tests::create_bucket,
    },
    sleep_copy::fixtures::{self, *},
    tests::manifest,
};
use serde_json::json;
use std::sync::Mutex;

// The bucket says that an object is eight days old unless a test says otherwise.
const HOURS_AGO: &str = "2015-10-29T01:28:00.000Z";
const A_YEAR_AGO: &str = "2014-10-29T07:28:00.000Z";
const TWO_DAYS_AGO: &str = "2015-10-27T07:28:00.000Z";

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
        let (mut store, state, server) =
            bucket(Write::Other, Fault::RefuseFor(Duration::ZERO)).await;
        store.account = Some(ACCOUNT.into());
        state.lock().unwrap().objects.clear();
        store.announce_sleep_copies().await.unwrap();
        Self {
            store,
            state,
            server,
        }
    }

    fn put(&self, key: &str, data: Vec<u8>, at: Option<&'static str>) {
        let key = format!("{}{key}", self.store.prefix);
        let mut state = self.state.lock().unwrap();
        state.list_dates.remove(&key);
        if let Some(at) = at {
            state.list_dates.insert(key.clone(), at);
        }
        state.put(key, data);
    }

    /// Stores a copy with one disk block that nothing else uses, and returns the block.
    fn copy(
        &self,
        folder: CopyFolder,
        parked_at_ms: u64,
        files: &[CopyFile],
        at: Option<&'static str>,
    ) -> String {
        let block = folder.copy.as_bytes().to_vec();
        let digest = checksum(&block);
        for &file in files {
            let data = match file {
                CopyFile::Record => {
                    let mut record = fixtures::record();
                    record.copy = folder.copy;
                    record.generation = folder.generation;
                    record.parked_at_ms = parked_at_ms;
                    record.disk.source.id = folder.sandbox;
                    record.disk.chunks = vec![Chunk {
                        index: 0,
                        sha256: digest.clone(),
                    }];
                    record.encode(&folder, ACCOUNT).unwrap()
                }
                CopyFile::Pack(_) => PACK.to_vec(),
                CopyFile::State => STATE.to_vec(),
                mark => {
                    let data = match mark {
                        CopyFile::Released => RELEASED,
                        CopyFile::Claim => CLAIMED,
                        _ => USED,
                    };
                    let mut mark: serde_json::Value = serde_json::from_slice(data).unwrap();
                    mark["copy"] = json!(folder.copy);
                    serde_json::to_vec(&mark).unwrap()
                }
            };
            self.put(&folder.key(file), data, at);
        }
        let block_key = format!("{CHUNKS}{digest}");
        // Like a server, reuses a block that is already there.
        if !self.keys().contains(&block_key) {
            self.put(&block_key, block, at);
        }
        block_key
    }

    fn retire(&self, kind: &str, folder: CopyFolder, at: Option<&'static str>) {
        let mut key = format!("{kind}{}/{}", folder.sandbox, folder.generation);
        if kind == EXPIRATIONS {
            key.push_str("/1");
        }
        self.put(&key, Vec::new(), at);
    }

    /// Everything but the cleaner's own records.
    fn keys(&self) -> Vec<String> {
        let state = self.state.lock().unwrap();
        state
            .objects
            .keys()
            .filter_map(|key| key.strip_prefix(&self.store.prefix))
            .filter(|key| !key.starts_with("maintenance/") && *key != COORDINATION)
            .map(str::to_owned)
            .collect()
    }

    async fn clean(&self) -> CleanupResult {
        let preview = self.store.preview_gc(NOW, policy()).await.unwrap();
        assert_eq!(preview.safety_stop, None);
        let result = self
            .store
            .apply_gc(NOW, preview, CleanupTiming::default())
            .await;
        assert_eq!(result.status, CleanupStatus::Complete);
        result
    }
}

const WHOLE: [CopyFile; 3] = [CopyFile::Pack(0), CopyFile::State, CopyFile::Record];

fn folder(copy: u128) -> CopyFolder {
    CopyFolder {
        copy: Uuid::from_u128(copy),
        ..fixtures::folder()
    }
}

fn whole(marks: &[CopyFile]) -> Vec<CopyFile> {
    WHOLE.iter().chain(marks).copied().collect()
}

fn keys(folder: CopyFolder, files: &[CopyFile]) -> Vec<String> {
    let mut keys: Vec<_> = files.iter().map(|&file| folder.key(file)).collect();
    keys.sort();
    keys
}

#[tokio::test]
async fn a_sleeping_sandbox_is_kept_however_old_its_copy_is() {
    let fixture = Fixture::new().await;
    for (copy, marks) in [
        (1, &[][..]),
        (2, &[CopyFile::Released][..]),
        // The server may have died in the middle of waking it.
        (3, &[CopyFile::Released, CopyFile::Claim][..]),
    ] {
        let mut sandbox = folder(copy);
        sandbox.sandbox = Uuid::from_u128(copy);
        fixture.copy(sandbox, 5, &whole(marks), Some(A_YEAR_AGO));
    }
    let orphan = format!("{CHUNKS}{}", "a".repeat(64));
    fixture.put(&orphan, vec![1], Some(A_YEAR_AGO));
    let mut before = fixture.keys();
    let result = fixture.clean().await;
    assert_eq!(result.deleted.chunks, 1);
    assert_eq!(result.deleted.sleep_objects, 0);
    before.retain(|key| *key != orphan);
    assert_eq!(fixture.keys(), before);
}

#[tokio::test]
async fn a_copy_goes_once_its_sandbox_ran_again_and_its_disk_blocks_follow() {
    use CopyFile::{Claim, Released, Used};
    for (name, marks, newer) in [
        ("woken on the server", &[Used][..], None),
        ("woken from S3", &[Released, Claim, Used][..], None),
        ("slept again", &[][..], Some(&[][..])),
        (
            "slept again after S3",
            &[Released, Claim, Used][..],
            Some(&[Released][..]),
        ),
    ] {
        let fixture = Fixture::new().await;
        let old = folder(1);
        let block = fixture.copy(old, 5, &whole(marks), Some(HOURS_AGO));
        let mut kept = Vec::new();
        if let Some(marks) = newer {
            let files = whole(marks);
            kept.push(fixture.copy(folder(2), 6, &files, None));
            kept.extend(keys(folder(2), &files));
        }
        let result = fixture.clean().await;
        assert_eq!(result.deleted.sleep_objects, 3 + marks.len() as u64);
        assert_eq!(
            result.by_reason.retention_schedule.sleep_objects, result.deleted.sleep_objects,
            "{name}"
        );
        assert_eq!(result.deleted.chunks, 0, "{name}");
        // The block is too young for the next run. It goes after its day.
        fixture.clean().await;
        assert!(fixture.keys().contains(&block), "{name}");
        fixture
            .state
            .lock()
            .unwrap()
            .list_dates
            .insert(format!("{}{block}", fixture.store.prefix), TWO_DAYS_AGO);
        assert_eq!(fixture.clean().await.deleted.chunks, 1, "{name}");
        kept.sort();
        assert_eq!(fixture.keys(), kept, "{name}");
    }
}

#[tokio::test]
async fn only_later_sleeps_of_the_same_sandbox_and_generation_replace_a_copy() {
    let fixture = Fixture::new().await;
    let mut other_sandbox = folder(2);
    other_sandbox.sandbox = Uuid::from_u128(9);
    let mut other_generation = folder(3);
    other_generation.generation = 4.try_into().unwrap();
    fixture.copy(folder(1), 5, &WHOLE, None);
    fixture.copy(other_sandbox, 6, &WHOLE, None);
    fixture.copy(other_generation, 7, &WHOLE, None);
    // Copied twice because the server lost its note. Either may be the one it uses.
    fixture.copy(folder(4), 5, &WHOLE, None);
    // Not finished, so it replaces nothing.
    fixture.copy(folder(5), 8, &WHOLE[..2], Some(HOURS_AGO));
    let before = fixture.keys();
    assert_eq!(fixture.clean().await.deleted, CleanupTotals::default());
    assert_eq!(fixture.keys(), before);

    // Once one of the two was used, the other is from the same old sleep.
    fixture.copy(folder(4), 5, &[CopyFile::Used], None);
    let result = fixture.clean().await;
    assert_eq!(result.deleted.sleep_objects, 7);
}

#[tokio::test]
async fn the_only_copy_survives_contradicting_files() {
    let fixture = Fixture::new().await;
    fixture.copy(
        folder(1),
        5,
        &whole(&[CopyFile::Released, CopyFile::Used]),
        None,
    );
    fixture.copy(folder(2), 6, &whole(&[CopyFile::Used]), Some(HOURS_AGO));
    fixture.clean().await;
    for key in keys(folder(1), &whole(&[CopyFile::Released, CopyFile::Used])) {
        assert!(fixture.keys().contains(&key));
    }
}

#[tokio::test]
async fn a_copy_stays_while_a_server_may_still_bring_it_back() {
    use CopyFile::{Claim, Released};
    let fixture = Fixture::new().await;
    // The clock of the server went back, so an older sleep seems to be the later one.
    let mut kept = vec![fixture.copy(folder(1), 5, &whole(&[Released, Claim]), Some(A_YEAR_AGO))];
    kept.extend(keys(folder(1), &whole(&[Released, Claim])));
    fixture.copy(folder(2), 6, &whole(&[CopyFile::Used]), None);
    let result = fixture.clean().await;
    assert_eq!(result.deleted.sleep_objects, 4);
    kept.sort();
    assert_eq!(
        fixture
            .keys()
            .iter()
            .filter(|key| kept.contains(key))
            .count(),
        kept.len()
    );
    // The server ran the sandbox and said so.
    fixture.copy(folder(1), 5, &[CopyFile::Used], None);
    fixture.clean().await;
    assert!(!fixture.keys().iter().any(|key| key.starts_with(SLEEP)));
}

#[tokio::test]
async fn an_unfinished_copy_goes_after_a_day() {
    let fixture = Fixture::new().await;
    let (young, old) = (folder(1), folder(2));
    fixture.copy(young, 5, &WHOLE[..2], Some(TWO_DAYS_AGO));
    // It was still being written a few hours ago.
    fixture.copy(young, 5, &[CopyFile::Pack(1)], Some(HOURS_AGO));
    fixture.copy(old, 5, &WHOLE[..2], Some(TWO_DAYS_AGO));
    assert_eq!(fixture.clean().await.deleted.sleep_objects, 2);
    let left = fixture.keys();
    assert!(
        keys(young, &WHOLE[..2])
            .iter()
            .all(|key| left.contains(key))
    );
    assert!(!left.iter().any(|key| key.contains(&old.copy.to_string())));
}

#[tokio::test]
async fn a_deleted_sandbox_loses_its_copies_at_the_next_run_but_not_its_backups() {
    let fixture = Fixture::new().await;
    fixture.copy(folder(1), 5, &whole(&[CopyFile::Released]), Some(HOURS_AGO));
    fixture.copy(folder(2), 6, &WHOLE[..2], Some(HOURS_AGO));
    let mut backup = manifest();
    backup.account_id = Some(ACCOUNT.into());
    backup.source.id = SANDBOX;
    let backup = (
        format!("{MANIFESTS}{SANDBOX}/{}.json", backup.id),
        serde_json::to_vec(&backup).unwrap(),
    );
    fixture.put(&backup.0, backup.1, None);
    fixture.retire(DELETIONS, folder(1), Some(HOURS_AGO));
    let result = fixture.clean().await;
    assert_eq!(result.by_reason.deleted.sleep_objects, 6);
    assert_eq!(result.deleted.snapshots, 0);
    let left = fixture.keys();
    assert!(left.contains(&backup.0));
    assert!(!left.iter().any(|key| key.starts_with(SLEEP)));
}

#[tokio::test]
async fn an_expired_sandbox_loses_its_memory_first_and_its_files_with_its_backups() {
    let fixture = Fixture::new().await;
    let files = whole(&[CopyFile::Released]);
    let block = fixture.copy(folder(1), 5, &files, Some(A_YEAR_AGO));
    fixture.retire(EXPIRATIONS, folder(1), Some(HOURS_AGO));
    let result = fixture.clean().await;
    assert_eq!(result.by_reason.expired.sleep_objects, 2);
    let files = [block.clone()]
        .into_iter()
        .chain(keys(folder(1), &files[2..]));
    assert!(files.clone().all(|key| fixture.keys().contains(&key)));
    assert_eq!(fixture.clean().await.deleted, CleanupTotals::default());

    fixture.retire(EXPIRATIONS, folder(1), None);
    assert_eq!(
        fixture.clean().await.by_reason.expired.sleep_objects,
        2,
        "the record and its mark"
    );
    fixture.clean().await;
    assert!(!files.clone().any(|key| fixture.keys().contains(&key)));
}

#[tokio::test(flavor = "multi_thread")]
async fn without_backups_nothing_of_an_expired_sleep_is_left() {
    use crate::backup::{BackupService, Placement, Policy};
    let on = Policy {
        on_stop: true,
        ..Policy::default()
    };
    for (policies, kept) in [
        (vec![Policy::default()], false),
        (vec![on], true),
        // Another mark says that there are backups.
        (vec![Policy::default(), on], true),
    ] {
        let fixture = Fixture::new().await;
        let files = whole(&[CopyFile::Released]);
        let block = fixture.copy(folder(1), 5, &files, Some(A_YEAR_AGO));
        let asleep = CopyFolder {
            sandbox: Uuid::from_u128(2),
            ..folder(2)
        };
        let other = fixture.copy(asleep, 5, &files, Some(A_YEAR_AGO));
        for (at, policy) in (1..).zip(policies) {
            let service = BackupService::new(
                Some(fixture.store.clone()),
                policy,
                crate::backup::MIB,
                crate::backup::MIB,
                Duration::ZERO,
                std::num::NonZero::new(u32::MAX).unwrap(),
            );
            let placement = Placement {
                sandbox_id: folder(1).sandbox,
                generation: folder(1).generation,
            };
            tokio::task::spawn_blocking(move || {
                service.mark_expired(ACCOUNT, &placement, at).map(drop)
            })
            .await
            .unwrap()
            .unwrap();
            let mark = format!(
                "{}{EXPIRATIONS}{}/{}/{at}",
                fixture.store.prefix,
                folder(1).sandbox,
                folder(1).generation
            );
            let mut state = fixture.state.lock().unwrap();
            assert!(state.objects.contains_key(&mark));
            state.list_dates.insert(mark, HOURS_AGO);
        }
        for _ in 0..2 {
            fixture.clean().await;
        }
        let left = fixture.keys();
        assert_eq!(left.contains(&block), kept);
        let record = folder(1).key(CopyFile::Record);
        assert_eq!(left.contains(&record), kept);
        let memory = [CopyFile::Pack(0), CopyFile::State];
        assert!(
            !keys(folder(1), &memory)
                .iter()
                .any(|key| left.contains(key))
        );
        // A sandbox that still sleeps keeps everything.
        assert!(left.contains(&other));
        assert!(keys(asleep, &files).iter().all(|key| left.contains(key)));
    }
}

#[tokio::test]
async fn a_later_sleep_takes_back_an_expiry() {
    let fixture = Fixture::new().await;
    fixture.copy(folder(1), 5, &WHOLE, Some(HOURS_AGO));
    fixture.retire(EXPIRATIONS, folder(1), Some(A_YEAR_AGO));
    let before = fixture.keys();
    assert_eq!(fixture.clean().await.deleted, CleanupTotals::default());
    assert_eq!(fixture.keys(), before);
}

#[tokio::test]
async fn a_file_that_this_version_does_not_understand_stops_the_whole_run() {
    let next_version = |data: &[u8]| {
        let mut file: serde_json::Value = serde_json::from_slice(data).unwrap();
        file["version"] = json!(2);
        serde_json::to_vec(&file).unwrap()
    };
    let base = fixtures::folder();
    for (file, data) in [
        (base.key(CopyFile::Record), b"{".to_vec()),
        (base.key(CopyFile::Record), next_version(RECORD)),
        (base.key(CopyFile::Released), next_version(RELEASED)),
        (base.key(CopyFile::Claim), next_version(CLAIMED)),
        (base.key(CopyFile::Used), next_version(USED)),
        (
            base.key(CopyFile::Used).replace("used", "moved"),
            b"{}".to_vec(),
        ),
    ] {
        let fixture = Fixture::new().await;
        // Both could go, if the run went on.
        fixture.copy(folder(1), 5, &whole(&[CopyFile::Used]), None);
        fixture.put(&format!("{CHUNKS}{}", "a".repeat(64)), vec![1], None);
        let preview = fixture.store.preview_gc(NOW, policy()).await.unwrap();
        assert_eq!(preview.totals.sleep_objects, 4);
        fixture.put(&file, data, None);
        let before = fixture.keys();
        assert!(
            fixture.store.preview_gc(NOW, policy()).await.is_err(),
            "{file}"
        );
        let result = fixture
            .store
            .apply_gc(NOW, preview, CleanupTiming::default())
            .await;
        assert_eq!(result.status, CleanupStatus::StorageError, "{file}");
        assert_eq!(fixture.keys(), before, "{file}");
    }
}

#[tokio::test]
async fn a_folder_made_by_hand_does_not_stop_the_cleanup() {
    for folder_name in [SLEEP, CHUNKS, MANIFESTS, DELETIONS, EXPIRATIONS] {
        let fixture = Fixture::new().await;
        fixture.copy(folder(1), 5, &whole(&[CopyFile::Used]), None);
        fixture.put(folder_name, Vec::new(), None);
        fixture.clean().await;
        assert!(fixture.keys().contains(&folder_name.to_owned()));
        assert!(!fixture.keys().contains(&folder(1).key(CopyFile::State)));

        // Anything else there is still unknown.
        for (name, data) in [
            (folder_name.to_owned(), vec![1]),
            (format!("{folder_name}new/"), Vec::new()),
        ] {
            let fixture = Fixture::new().await;
            fixture.put(&name, data, None);
            let preview = fixture.store.preview_gc(NOW, policy()).await;
            assert!(preview.is_err(), "{name}");
        }
    }
}

#[tokio::test]
async fn an_only_copy_without_its_record_or_an_unknown_layout_stops_the_run() {
    let fixture = Fixture::new().await;
    fixture.copy(
        folder(1),
        5,
        &[CopyFile::State, CopyFile::Released],
        Some(A_YEAR_AGO),
    );
    assert!(fixture.store.preview_gc(NOW, policy()).await.is_err());

    let fixture = Fixture::new().await;
    fixture
        .store
        .update_coordination::<BackupError>(|state| {
            state.extra.insert("sleep_copies".into(), json!(2));
            Ok(())
        })
        .await
        .unwrap();
    assert!(fixture.store.preview_gc(NOW, policy()).await.is_err());
    assert!(fixture.store.announce_sleep_copies().await.is_err());
}

#[tokio::test]
async fn an_interrupted_cleanup_can_always_be_finished() {
    use CopyFile::{Claim, Released, Used};
    for (marks, newer) in [
        (&[Used][..], false),
        (&[Released, Claim, Used][..], false),
        (&[Released, Claim, Used][..], true),
        (&[][..], true),
    ] {
        let fixture = Fixture::new().await;
        // Too young to go without a reason.
        fixture.copy(folder(1), 5, &whole(marks), Some(HOURS_AGO));
        if newer {
            fixture.copy(folder(2), 6, &WHOLE, None);
        }
        let preview = fixture.store.preview_gc(NOW, policy()).await.unwrap();
        let objects: Vec<_> = preview.objects.iter().map(|entry| &entry.object).collect();
        let stored = fixture.state.lock().unwrap().objects.clone();
        let last_step = objects.last().unwrap().delete_step();
        for step in 1..=last_step {
            let current: Vec<_> = objects
                .iter()
                .filter(|object| object.delete_step() == step)
                .collect();
            // Requests of one step run at the same time, so any of them can be the last.
            for done in 1..1_u32 << current.len() {
                let mut left = stored.clone();
                for object in objects.iter().filter(|object| object.delete_step() < step) {
                    left.remove(&object.key);
                }
                for (index, object) in current.iter().enumerate() {
                    if done & (1 << index) != 0 {
                        left.remove(&object.key);
                    }
                }
                fixture.state.lock().unwrap().objects = left;
                fixture.clean().await;
                let left = fixture.keys();
                let old = folder(1).copy.to_string();
                assert!(!left.iter().any(|key| key.contains(&old)), "{left:?}");
                assert_eq!(
                    left.iter().filter(|key| key.starts_with(SLEEP)).count(),
                    if newer { 3 } else { 0 }
                );
            }
        }
    }
}

#[tokio::test]
async fn a_file_that_appears_after_the_preview_keeps_the_copy_for_the_next_run() {
    let fixture = Fixture::new().await;
    let files = whole(&[CopyFile::Used]);
    fixture.copy(folder(1), 5, &files, None);
    let preview = fixture.store.preview_gc(NOW, policy()).await.unwrap();
    fixture.copy(folder(1), 5, &[CopyFile::Pack(1)], None);
    let result = fixture
        .store
        .apply_gc(NOW, preview, CleanupTiming::default())
        .await;
    assert_eq!(result.status, CleanupStatus::Complete);
    assert_eq!(result.deleted.sleep_objects, 0);
    assert_eq!(result.skipped.sleep_objects, 4);
    assert!(result.more_remaining);
    assert_eq!(fixture.clean().await.deleted.sleep_objects, 5);
}

#[tokio::test]
async fn sleeping_sandboxes_do_not_count_for_the_limit_on_backups() {
    let fixture = Fixture::new().await;
    for copy in 1..=20 {
        fixture.copy(folder(copy), 5, &whole(&[CopyFile::Used]), None);
    }
    assert_eq!(fixture.clean().await.deleted.sleep_objects, 80);

    // Much sleeping data must not hide that most of the backups would go.
    let fixture = Fixture::new().await;
    fixture.copy(folder(1), 5, &WHOLE, None);
    fixture.put(
        &format!("{CHUNKS}{}", checksum(folder(1).copy.as_bytes())),
        vec![0; 1 << 20],
        None,
    );
    for id in 1..=3 {
        let mut backup = manifest();
        backup.id = Uuid::from_u128(id);
        backup.account_id = Some(ACCOUNT.into());
        backup.source.id = SANDBOX;
        backup.captured_at_ms = id as u64;
        fixture.put(
            &format!("{MANIFESTS}{SANDBOX}/{}.json", backup.id),
            serde_json::to_vec(&backup).unwrap(),
            None,
        );
    }
    let preview = fixture.store.preview_gc(NOW, policy()).await.unwrap();
    assert_eq!(preview.totals.sleep_objects, 0);
    assert!(preview.safety_stop.is_some());
}

#[tokio::test]
async fn nothing_changes_for_a_bucket_without_sleeping_sandboxes() {
    let fixture = Fixture::new().await;
    // No server has announced copies, so this can only be someone else's file.
    fixture.state.lock().unwrap().objects.clear();
    fixture.put("sleep/other", vec![1], None);
    fixture.put(&format!("{CHUNKS}{}", "a".repeat(64)), vec![1], None);
    let preview = fixture.store.preview_gc(NOW, policy()).await.unwrap();
    let totals = serde_json::to_value(preview.totals).unwrap();
    assert_eq!(
        totals,
        json!({"snapshots": 0, "chunks": 1, "self_test_objects": 0, "bytes": 1})
    );
    assert_eq!(preview.stored.bytes, 1);
    fixture.clean().await;
    assert_eq!(fixture.keys(), ["sleep/other"]);
}

#[tokio::test]
async fn a_first_copy_during_a_cleanup_protects_the_disk_blocks_that_it_reuses() {
    let fixture = Fixture::new().await;
    fixture.state.lock().unwrap().objects.clear();
    // From now on the bucket has a history, so a cleaner can keep an old list.
    fixture.clean().await;
    // An old block without a reference, which the preview wants to remove.
    let block = folder(1).copy.as_bytes().to_vec();
    let block_key = format!("{CHUNKS}{}", checksum(&block));
    fixture.put(&block_key, block, None);
    let (pause, apply) = pause_after_reading_manifests(&fixture.store, &fixture.state).await;
    fixture.store.announce_sleep_copies().await.unwrap();
    let transfer = fixture.store.transfer().await.unwrap();
    fixture.copy(folder(1), 5, &WHOLE, None);
    transfer.release().await.unwrap();
    pause.resume.notify_one();
    let result = apply.await.unwrap();
    assert_eq!(result.status, CleanupStatus::Complete);
    assert_eq!(result.deleted, CleanupTotals::default());
    assert!(fixture.keys().contains(&block_key));
}

#[tokio::test]
async fn a_cleanup_without_rights_to_the_copies_stops_and_removes_nothing() {
    for method in ["LIST", "GET", "DELETE"] {
        let fixture = Fixture::new().await;
        fixture.copy(folder(1), 5, &whole(&[CopyFile::Used]), None);
        fixture.put(&format!("{CHUNKS}{}", "a".repeat(64)), vec![1], None);
        let before = fixture.keys();
        let allowed = fixture.store.preview_gc(NOW, policy()).await.unwrap();
        assert_eq!(allowed.totals.sleep_objects, 4);
        fixture.state.lock().unwrap().deny = Some((method, "test/sleep/"));
        let denied = fixture.store.preview_gc(NOW, policy()).await;
        assert_eq!(denied.is_err(), method != "DELETE", "{method}");
        let result = fixture
            .store
            .apply_gc(NOW, allowed, CleanupTiming::default())
            .await;
        assert_eq!(result.status, CleanupStatus::StorageError, "{method}");
        assert_eq!(result.deleted.sleep_objects, 0, "{method}");
        if method != "DELETE" {
            // Not even the disk block that nothing seems to need.
            assert_eq!(fixture.keys(), before, "{method}");
        }
    }
}

const HOST: &str = "host-1";

/// Uploads like a server, up to the record. The disk has one block.
async fn upload(store: &S3, folder: CopyFolder, parked_at_ms: u64) -> SleepRecord {
    let mut record = fixtures::record();
    record.copy = folder.copy;
    record.parked_at_ms = parked_at_ms;
    let block = shared_block();
    record.disk.chunks = vec![Chunk {
        index: 0,
        sha256: checksum(&block),
    }];
    put_memory(store, folder).await;
    record
}

async fn put_memory(store: &S3, folder: CopyFolder) {
    for (file, data) in [(CopyFile::Pack(0), PACK), (CopyFile::State, STATE)] {
        store
            .put_sleep_file(&folder, file, data.to_vec())
            .await
            .unwrap();
    }
}

fn shared_block() -> Vec<u8> {
    vec![7; crate::backup::CHUNK as usize]
}

/// Writes the record like a server.
async fn commit(store: &S3, folder: &CopyFolder, record: &SleepRecord) -> Result<(), BackupError> {
    let started = store.storage_now().await?;
    let mut guard = store.transfer_as(Some(HOST)).await?;
    let block = shared_block();
    let result = async {
        guard.put_chunk(&checksum(&block), block).await?;
        guard.commit_sleep(folder, record, started).await
    }
    .await;
    guard.release().await?;
    result
}

/// Stops the cleaner at its first delete, with the lock in its hand.
async fn pause_before_deleting(
    fixture: &Fixture,
) -> (
    Arc<crate::backup::s3::gc_fault_tests::ScanPause>,
    tokio::task::JoinHandle<CleanupResult>,
) {
    let preview = fixture.store.preview_gc(NOW, policy()).await.unwrap();
    let pause = Arc::new(crate::backup::s3::gc_fault_tests::ScanPause::default());
    fixture.state.lock().unwrap().pause_delete = Some(Arc::clone(&pause));
    let store = fixture.store.clone();
    let apply =
        tokio::spawn(async move { store.apply_gc(NOW, preview, CleanupTiming::default()).await });
    tokio::time::timeout(Duration::from_secs(5), pause.reached.notified())
        .await
        .unwrap();
    (pause, apply)
}

/// A sleep that a cleanup would remove if the server did not release it: its clock went
/// back, so an older copy that was used looks newer.
async fn sleep_before_a_used_one(fixture: &Fixture) -> Vec<String> {
    fixture.copy(folder(1), 1000, &whole(&[CopyFile::Used]), None);
    let record = upload(&fixture.store, folder(2), 900).await;
    commit(&fixture.store, &folder(2), &record).await.unwrap();
    let mut files = keys(folder(2), &whole(&[CopyFile::Released]));
    files.insert(0, format!("{CHUNKS}{}", checksum(&shared_block())));
    files
}

#[tokio::test]
async fn a_cleanup_with_an_old_list_cannot_remove_a_released_sleep() {
    let fixture = Fixture::new().await;
    fixture.clean().await;
    let files = sleep_before_a_used_one(&fixture).await;
    let chosen = fixture.store.preview_gc(NOW, policy()).await.unwrap();
    assert_eq!(chosen.totals.sleep_objects, 7);

    let (pause, apply) = pause_after_reading_manifests(&fixture.store, &fixture.state).await;
    let released = fixture
        .store
        .release_sleep_copy(&folder(2), HOST, |_| true)
        .await;
    released.unwrap();
    pause.resume.notify_one();
    let result = apply.await.unwrap();
    assert_eq!(result.status, CleanupStatus::Complete);
    assert_eq!(result.deleted.sleep_objects, 4);
    fixture.clean().await;
    assert_eq!(fixture.keys(), files);
}

#[tokio::test]
async fn a_sleep_is_not_released_while_a_cleanup_removes_it() {
    let fixture = Fixture::new().await;
    fixture.clean().await;
    sleep_before_a_used_one(&fixture).await;
    let (pause, apply) = pause_before_deleting(&fixture).await;
    let released = fixture
        .store
        .release_sleep_copy(&folder(2), HOST, |_| true)
        .await;
    assert_eq!(released.unwrap_err(), BackupError::Busy);
    pause.resume.notify_one();
    assert_eq!(apply.await.unwrap().deleted.sleep_objects, 7);
    // The server still has its own files, and now it learns that it needs them.
    let released = fixture
        .store
        .release_sleep_copy(&folder(2), HOST, |_| true)
        .await;
    assert_eq!(released.unwrap_err(), BackupError::Missing);
    assert!(!fixture.keys().iter().any(|key| key.starts_with(SLEEP)));
}

/// A cleanup dies while S3 has its last delete. An operator clears its lock.
async fn lose_cleanup(fixture: &Fixture) {
    let held = Arc::new(tokio::sync::Notify::new());
    fixture.state.lock().unwrap().hold_delete = Some(Arc::clone(&held));
    let preview = fixture.store.preview_gc(NOW, policy()).await.unwrap();
    let store = fixture.store.clone();
    let apply =
        tokio::spawn(async move { store.apply_gc(NOW, preview, CleanupTiming::default()).await });
    tokio::time::timeout(Duration::from_secs(5), held.notified())
        .await
        .unwrap();
    apply.abort();
    let _ = apply.await;
    // Nobody does anything by hand. A server ends the lock.
    fixture.state.lock().unwrap().storage_date = "Wed, 21 Oct 2015 07:58:02 GMT";
    assert_eq!(fixture.store.end_dead_cleanups().await, Ok(true));
    let seen = fixture.store.registrations().await.unwrap();
    assert!(seen.gc.is_none() && seen.unfinished_cleanups == 1);
}

#[tokio::test]
async fn after_a_lost_cleanup_a_sleep_is_released_once_no_delete_can_hit_it() {
    for reuses_block in [false, true] {
        let fixture = Fixture::new().await;
        fixture.clean().await;
        if reuses_block {
            let block = shared_block();
            fixture.put(&format!("{CHUNKS}{}", checksum(&block)), block, None);
            lose_cleanup(&fixture).await;
            let record = upload(&fixture.store, folder(2), 900).await;
            commit(&fixture.store, &folder(2), &record).await.unwrap();
        } else {
            sleep_before_a_used_one(&fixture).await;
            lose_cleanup(&fixture).await;
        }
        let sleep = folder(2);
        let release = async || {
            fixture
                .store
                .release_sleep_copy(&sleep, HOST, |_| true)
                .await
        };
        for _ in 0..2 {
            let refused = release().await.unwrap_err();
            assert_eq!(refused, BackupError::UnfinishedCleanup, "{reuses_block}");
        }
        let mark = format!("test/{}", folder(2).key(CopyFile::Released));
        assert!(!fixture.state.lock().unwrap().objects.contains_key(&mark));

        if reuses_block {
            fixture.state.lock().unwrap().storage_date = "Thu, 22 Oct 2015 07:28:02 GMT";
            assert_eq!(fixture.store.end_dead_cleanups().await, Ok(true));
            release().await.unwrap();
            assert_eq!(fixture.state.lock().unwrap().deliver_held(), 0);
        } else {
            // A later sleep with files of its own does not have to wait.
            let mut later = fixtures::record();
            later.copy = folder(3).copy;
            later.parked_at_ms = 5_000;
            later.disk.chunks.clear();
            put_memory(&fixture.store, folder(3)).await;
            commit(&fixture.store, &folder(3), &later).await.unwrap();
            let released = fixture
                .store
                .release_sleep_copy(&folder(3), HOST, |_| true)
                .await;
            released.unwrap();
        }
    }
}

#[tokio::test]
async fn nothing_is_released_if_a_cleanup_did_not_say_what_it_deletes() {
    let fixture = Fixture::new().await;
    fixture.clean().await;
    let record = upload(&fixture.store, folder(1), 1_000).await;
    commit(&fixture.store, &folder(1), &record).await.unwrap();
    let forget = fixture.store.update_coordination::<BackupError>(|state| {
        state.extra.remove("cleanup_deletes");
        Ok(())
    });
    forget.await.unwrap();
    let released = fixture
        .store
        .release_sleep_copy(&folder(1), HOST, |_| true)
        .await;
    assert_eq!(released.unwrap_err(), BackupError::UnfinishedCleanup);
}

#[tokio::test]
async fn a_sleep_with_a_missing_file_is_not_released() {
    for missing in ["memory/00000", "state", "chunks/"] {
        let fixture = Fixture::new().await;
        let files = sleep_before_a_used_one(&fixture).await;
        let gone = files.iter().find(|key| key.contains(missing)).unwrap();
        let key = format!("{}{gone}", fixture.store.prefix);
        fixture.state.lock().unwrap().objects.remove(&key).unwrap();
        let released = fixture
            .store
            .release_sleep_copy(&folder(2), HOST, |_| true)
            .await;
        assert_eq!(released.unwrap_err(), BackupError::Corrupt, "{missing}");
        let mark = folder(2).key(CopyFile::Released);
        assert!(!fixture.keys().contains(&mark), "{missing}");
    }
}

#[tokio::test]
async fn an_upload_that_stalled_for_days_is_kept_whole_or_not_recorded() {
    // The bucket says that all of its files are eight days old.
    for release in [true, false] {
        let fixture = Fixture::new().await;
        fixture.clean().await;
        let record = upload(&fixture.store, folder(1), 5).await;
        let (pause, apply) = pause_after_reading_manifests(&fixture.store, &fixture.state).await;
        commit(&fixture.store, &folder(1), &record).await.unwrap();
        if release {
            let released = fixture
                .store
                .release_sleep_copy(&folder(1), HOST, |_| true)
                .await;
            released.unwrap();
        }
        let files = fixture.keys();
        assert_eq!(files.len(), if release { 5 } else { 4 });
        pause.resume.notify_one();
        let result = apply.await.unwrap();
        assert_eq!(result.status, CleanupStatus::Complete);
        assert_eq!(result.deleted, CleanupTotals::default());
        assert_eq!(fixture.keys(), files);
    }

    let fixture = Fixture::new().await;
    fixture.clean().await;
    let record = upload(&fixture.store, folder(2), 6).await;
    let (pause, apply) = pause_before_deleting(&fixture).await;
    let committed = commit(&fixture.store, &folder(2), &record).await;
    assert_eq!(committed.unwrap_err(), BackupError::Busy);
    pause.resume.notify_one();
    assert_eq!(apply.await.unwrap().deleted.sleep_objects, 2);
    let committed = commit(&fixture.store, &folder(2), &record).await;
    assert_eq!(committed.unwrap_err(), BackupError::Unavailable);
    let record = folder(2).key(CopyFile::Record);
    assert!(!fixture.keys().contains(&record));
}

#[tokio::test]
async fn a_copy_that_took_too_long_is_not_recorded() {
    let fixture = Fixture::new().await;
    let record = upload(&fixture.store, folder(1), 5).await;
    let started = fixture.store.storage_now().await.unwrap();
    for (date, recorded) in [
        ("Wed, 21 Oct 2015 14:28:00 GMT", false),
        ("Wed, 21 Oct 2015 12:28:00 GMT", true),
    ] {
        fixture.state.lock().unwrap().storage_date = date;
        let mut guard = fixture.store.transfer().await.unwrap();
        let block = shared_block();
        guard.put_chunk(&checksum(&block), block).await.unwrap();
        let committed = guard.commit_sleep(&folder(1), &record, started).await;
        guard.release().await.unwrap();
        assert_eq!(committed.is_ok(), recorded, "{date}");
        let key = folder(1).key(CopyFile::Record);
        assert_eq!(fixture.keys().contains(&key), recorded, "{date}");
    }
}

#[tokio::test]
async fn a_disk_block_that_a_new_copy_reuses_is_kept_or_uploaded_again() {
    let fixture = Fixture::new().await;
    fixture.clean().await;
    let block = format!("{CHUNKS}{}", checksum(&shared_block()));
    // Nothing needs this old block yet.
    fixture.put(&block, shared_block(), None);
    let record = upload(&fixture.store, folder(1), 5).await;
    let (pause, apply) = pause_after_reading_manifests(&fixture.store, &fixture.state).await;
    commit(&fixture.store, &folder(1), &record).await.unwrap();
    pause.resume.notify_one();
    let result = apply.await.unwrap();
    assert_eq!(result.status, CleanupStatus::Complete);
    assert_eq!(result.deleted, CleanupTotals::default());
    assert!(fixture.keys().contains(&block));

    let fixture = Fixture::new().await;
    fixture.clean().await;
    fixture.put(&block, shared_block(), None);
    let (pause, apply) = pause_before_deleting(&fixture).await;
    let record = upload(&fixture.store, folder(1), 5).await;
    let committed = commit(&fixture.store, &folder(1), &record).await;
    assert_eq!(committed.unwrap_err(), BackupError::Busy);
    pause.resume.notify_one();
    assert_eq!(apply.await.unwrap().deleted.chunks, 1);
    commit(&fixture.store, &folder(1), &record).await.unwrap();
    assert!(fixture.keys().contains(&block));
}

#[tokio::test]
#[ignore = "requires MinIO and PP_BACKUP_* settings"]
async fn minio_state_backup_round_trip_cleans_up_sleeping_sandboxes() {
    let mut store = create_bucket().await;
    store.account = Some(ACCOUNT.into());
    store.announce_sleep_copies().await.unwrap();
    store.announce_sleep_copies().await.unwrap();
    let put = async |key: String, data: &[u8]| {
        let key = format!("{}{key}", store.prefix);
        let created =
            store.conditional_put(&key, data.to_vec(), "application/octet-stream", None, None);
        assert!(created.await.unwrap());
    };
    // One sandbox woke from S3. The other one sleeps and uses the same disk block.
    let block = b"disk".to_vec();
    let digest = checksum(&block);
    put(format!("{CHUNKS}{digest}"), &block).await;
    let mut sleeping = folder(2);
    sleeping.sandbox = Uuid::from_u128(2);
    for (folder, marks) in [
        (
            folder(1),
            &[CopyFile::Released, CopyFile::Claim, CopyFile::Used][..],
        ),
        (sleeping, &[CopyFile::Released][..]),
    ] {
        put(folder.key(CopyFile::Pack(0)), PACK).await;
        put(folder.key(CopyFile::State), STATE).await;
        let mut record = fixtures::record();
        record.copy = folder.copy;
        record.disk.source.id = folder.sandbox;
        record.disk.chunks = vec![Chunk {
            index: 0,
            sha256: digest.clone(),
        }];
        put(
            folder.key(CopyFile::Record),
            &record.encode(&folder, ACCOUNT).unwrap(),
        )
        .await;
        for mark in marks {
            let data = match mark {
                CopyFile::Released => RELEASED,
                CopyFile::Claim => CLAIMED,
                _ => USED,
            };
            let mut data: serde_json::Value = serde_json::from_slice(data).unwrap();
            data["copy"] = json!(folder.copy);
            put(folder.key(*mark), &serde_json::to_vec(&data).unwrap()).await;
        }
    }
    let left = async || {
        let objects = store
            .client
            .list_objects_v2()
            .bucket(&store.bucket)
            .prefix(&store.prefix)
            .send()
            .await
            .unwrap();
        let keys = objects.contents().iter().filter_map(|object| object.key());
        keys.filter_map(|key| key.strip_prefix(&store.prefix))
            .filter(|key| key.starts_with(SLEEP) || key.starts_with(CHUNKS))
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let clean = async |now| {
        let preview = store.preview_gc(now, policy()).await.unwrap();
        let result = store.apply_gc(now, preview, CleanupTiming::default());
        let result = result.await;
        assert_eq!(result.status, CleanupStatus::Complete);
        result.deleted
    };
    let now = store.cleanup_now().await.unwrap() + 30 * ORPHAN_GRACE_MS;
    let deleted = clean(now).await;
    assert_eq!((deleted.sleep_objects, deleted.chunks), (6, 0));
    let mut expected = keys(sleeping, &whole(&[CopyFile::Released]));
    expected.insert(0, format!("{CHUNKS}{digest}"));
    assert_eq!(left().await, expected);

    let deletion = Placement {
        sandbox_id: sleeping.sandbox,
        generation: sleeping.generation,
    };
    store.mark_retired(&deletion, None).await.unwrap();
    assert_eq!(clean(now).await.sleep_objects, 4);
    assert_eq!(clean(now).await.chunks, 1);
    assert_eq!(left().await, Vec::<String>::new());
}
