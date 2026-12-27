use super::*;
use crate::backup::{
    BackupService, CHUNK, Chunk, DEFAULT_COORDINATION_STALE_SECONDS, DEFAULT_FULL_VERIFY, Policy,
    checksum, fence::Evidence, tests::manifest,
};
use pp_vmm::CreateCheck;
use ring::{
    rand::SystemRandom,
    signature::{Ed25519KeyPair, KeyPair},
};
use serde_json::{Value, json};
use std::{
    io::{Read, Seek},
    process::{Child, Command},
};

const ACCOUNT: &str = "test-account";
const DEAD_HOST: &str = "source-host";

async fn open_store(bucket: String, host_id: &str) -> S3 {
    let mut config = Config::from_env().unwrap().unwrap();
    config.account = Some(ACCOUNT.into());
    config.bucket = bucket;
    config.host_id = host_id.into();
    S3::new(config).await
}

async fn create_bucket() -> S3 {
    let store = open_store(
        format!("generations-{}", Uuid::new_v4().simple()),
        "replacement",
    )
    .await;
    store
        .client
        .create_bucket()
        .bucket(&store.bucket)
        .send()
        .await
        .unwrap();
    store
}

fn placement(sandbox_id: Uuid, generation: u64) -> Placement {
    Placement {
        sandbox_id,
        generation: generation.try_into().unwrap(),
    }
}

async fn snapshot(store: &S3, placement: &Placement, captured_at_ms: u64, tag: bool) -> Manifest {
    let mut manifest = manifest();
    manifest.account_id = Some(ACCOUNT.into());
    manifest.source.id = placement.sandbox_id;
    manifest.captured_at_ms = captured_at_ms;
    let chunk = vec![captured_at_ms as u8; CHUNK as usize];
    let digest = checksum(&chunk);
    manifest.chunks = vec![Chunk {
        index: 0,
        sha256: digest.clone(),
    }];
    let mut guard = store.transfer().await.unwrap();
    guard.put_chunk(&digest, chunk).await.unwrap();
    if tag {
        guard.commit(&manifest, placement.generation).await.unwrap();
    } else {
        assert!(
            store
                .put(
                    &store.manifest_key(manifest.id, Some(placement.sandbox_id)),
                    serde_json::to_vec(&manifest).unwrap(),
                    "application/json",
                )
                .await
                .unwrap()
        );
    }
    guard.release().await.unwrap();
    manifest
}

#[tokio::test]
#[ignore = "requires MinIO and PP_BACKUP_* settings"]
async fn minio_state_backup_round_trip_preserves_restore_sources() {
    let store = create_bucket().await;
    let sandbox = Uuid::new_v4();
    let gen1 = placement(sandbox, 1);
    let gen2 = placement(sandbox, 2);
    let unknown = placement(Uuid::new_v4(), 2);

    let base = snapshot(&store, &gen1, 1, false).await;
    let old_branch = snapshot(&store, &gen1, 5, true).await;
    let expired = snapshot(&store, &gen2, 2, true).await;
    let newest = snapshot(&store, &gen2, 3, true).await;
    let other_host = snapshot(&store, &unknown, 4, true).await;
    let mut transfer = store.transfer().await.unwrap();
    transfer.pin_source(&gen2, sandbox, base.id).await.unwrap();
    transfer.release().await.unwrap();

    let (_, object) = store.read_manifest(base.id, Some(sandbox)).await.unwrap();
    assert_eq!(object.generation, None);
    assert_eq!(object.generation().unwrap(), INITIAL_GENERATION);
    let (_, object) = store.read_manifest(newest.id, Some(sandbox)).await.unwrap();
    assert_eq!(object.generation.as_deref(), Some("2"));
    assert!(
        serde_json::from_slice::<Value>(&object.data)
            .unwrap()
            .get("generation")
            .is_none()
    );

    let later = pp_vmm::unix_millis().unwrap() as i64 + 8 * ORPHAN_GRACE_MS;
    let maintenance = open_store(store.bucket.clone(), "maintenance").await;
    assert_eq!(
        maintenance
            .gc(later, 7, false)
            .await
            .unwrap()
            .expired_manifests,
        1
    );
    let applied = maintenance.gc(later, 7, true).await.unwrap();
    assert_eq!(applied.expired_manifests, 1);
    assert_eq!(applied.unreferenced_chunks, 1);
    assert_eq!(
        store.manifest(expired.id, Some(sandbox)).await,
        Err(BackupError::Missing)
    );
    for m in [&base, &old_branch, &newest, &other_host] {
        assert_eq!(
            store.manifest(m.id, Some(m.source.id)).await.as_ref(),
            Ok(m)
        );
        assert!(
            store
                .get_chunk(&m.chunks[0].sha256, CHUNK as usize)
                .await
                .is_ok()
        );
    }

    // Deleting a source generation cannot remove a different live generation's pin.
    store.mark_retired(&gen1, None).await.unwrap();
    assert_eq!(
        maintenance
            .gc(later, 7, true)
            .await
            .unwrap()
            .expired_manifests,
        1
    );
    assert!(store.manifest(base.id, Some(sandbox)).await.is_ok());
    store.mark_retired(&gen2, None).await.unwrap();
    assert_eq!(
        maintenance
            .gc(later, 7, true)
            .await
            .unwrap()
            .expired_manifests,
        2
    );
    assert!(
        store
            .list(None, Some(sandbox))
            .await
            .unwrap()
            .items
            .is_empty()
    );
    assert_eq!(
        store
            .list(None, Some(unknown.sandbox_id))
            .await
            .unwrap()
            .items,
        [other_host.id]
    );
}

struct Worker(Child);

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test]
#[ignore = "spawned by minio_state_backup_round_trip_recovers_killed_workers"]
async fn backup_crash_worker() {
    let bucket = std::env::var("PP_TEST_CRASH_BUCKET").unwrap();
    let marker = std::env::var_os("PP_TEST_CRASH_MARKER").unwrap();
    let cleanup = std::env::var("PP_TEST_CRASH_CLEANUP").unwrap() == "true";
    let store = open_store(bucket, DEAD_HOST).await;
    let mut guard = store.acquire(cleanup, None).await.unwrap();
    // Pause at an acknowledged S3 boundary to isolate process failure from
    // the separate risk of a request still executing on the storage service.
    let data = b"incomplete export".to_vec();
    let digest = checksum(&data);
    if cleanup {
        guard.delete(&store.chunk_key(&digest)).await.unwrap();
    } else {
        assert!(guard.put_chunk(&digest, data).await.unwrap());
    }
    std::fs::write(marker, guard.id.to_string()).unwrap();
    std::future::pending::<()>().await;
}

fn signed_evidence(
    store: &S3,
    entry: &BackupRegistration,
    proof: Value,
    key: &Ed25519KeyPair,
) -> Evidence {
    let now = pp_vmm::unix_millis().unwrap();
    let owner = entry.owner.as_ref().unwrap();
    let bytes = serde_json::to_vec(&json!({
        "version": 2,
        "bucket": store.bucket,
        "prefix": store.prefix,
        "holder": entry.holder,
        "cleanup": true,
        "owner": {"host_id": owner.host_id, "boot_id": owner.boot_id},
        "reference": "test authority",
        "proof": proof,
        "observed_at_ms": now - 900_000,
        "waited_until_ms": now,
        "issued_at_ms": now,
        "expires_at_ms": now + 60_000,
    }))
    .unwrap();
    Evidence::verify(key.public_key().as_ref(), &bytes, key.sign(&bytes).as_ref()).unwrap()
}

#[tokio::test]
#[ignore = "requires MinIO and PP_BACKUP_* settings"]
async fn minio_state_backup_round_trip_recovers_killed_workers() {
    let store = create_bucket().await;
    let sandbox = placement(Uuid::new_v4(), 1);
    let saved = snapshot(&store, &sandbox, 27, true).await;
    let dir = tempfile::tempdir().unwrap();
    let key = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
    let key = Ed25519KeyPair::from_pkcs8(key.as_ref()).unwrap();
    for cleanup in [false, true] {
        let marker = dir.path().join(cleanup.to_string());
        let mut worker = Worker(
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "backup::s3::recovery_tests::backup_crash_worker",
                    "--ignored",
                ])
                .env("PP_TEST_CRASH_BUCKET", &store.bucket)
                .env("PP_TEST_CRASH_MARKER", &marker)
                .env("PP_TEST_CRASH_CLEANUP", cleanup.to_string())
                .spawn()
                .unwrap(),
        );
        let holder: Uuid = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                assert!(worker.0.try_wait().unwrap().is_none());
                if let Ok(marker) = std::fs::read_to_string(&marker)
                    && let Ok(id) = marker.parse()
                {
                    break id;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let observed = store.registrations().await.unwrap();
        let entry = if cleanup {
            observed.gc.unwrap()
        } else {
            observed.transfers.into_iter().next().unwrap()
        };
        assert_eq!(entry.holder, holder);
        assert_eq!(entry.owner.as_ref().unwrap().host_id, DEAD_HOST);
        assert!(matches!(
            store
                .clear_local_holder(holder, cleanup, std::future::ready(()))
                .await,
            Err(FenceError::Unfenced)
        ));
        if cleanup {
            assert!(matches!(store.transfer().await, Err(BackupError::Busy)));
        } else {
            assert!(matches!(
                store.acquire(true, None).await,
                Err(BackupError::Busy)
            ));
            store.transfer().await.unwrap().release().await.unwrap();
        }

        worker.0.kill().unwrap();
        assert!(!worker.0.wait().unwrap().success());
        store
            .clear_local_holder(holder, cleanup, std::future::ready(()))
            .await
            .unwrap();
        assert!(matches!(
            store
                .clear_local_holder(holder, cleanup, std::future::ready(()))
                .await,
            Err(FenceError::Mismatch)
        ));
        let guard = store.transfer().await.unwrap();
        guard.release().await.unwrap();
    }
    let source = sandbox.sandbox_id;
    assert_eq!(
        store.list(None, Some(source)).await.unwrap().items,
        [saved.id]
    );
    let restored = store.manifest(saved.id, Some(source)).await.unwrap();
    let digest = restored.chunks[0].sha256.clone();
    let mut registrations = store.registrations().await.unwrap();
    assert!(registrations.gc.is_none());
    assert!(registrations.transfers.is_empty());

    // A trusted receipt cannot give an unattributed old registration an owner.
    let legacy_json = [
        json!(Uuid::new_v4()),
        json!({"holder": Uuid::new_v4(), "started_at_ms": 1}),
    ];
    for entry in legacy_json {
        let legacy: Registration = serde_json::from_value(entry).unwrap();
        store
            .update_coordination::<BackupError>(|state| {
                state.gc = Some(legacy.clone());
                Ok(())
            })
            .await
            .unwrap();
        registrations = store.registrations().await.unwrap();
        let mut entry = registrations.gc.unwrap();
        assert!(entry.owner.is_none());
        entry.owner = Some(BackupOwner {
            host_id: DEAD_HOST.into(),
            boot_id: None,
            process: None,
        });
        let proof = signed_evidence(&store, &entry, json!({"kind":"stopped"}), &key);
        assert!(matches!(
            store.clear_registration(&proof).await,
            Err(FenceError::Mismatch)
        ));
        store
            .update_coordination::<BackupError>(|state| {
                state.gc = None;
                Ok(())
            })
            .await
            .unwrap();
    }

    // The signed authority can fence the recorded boot while this host is running
    // under a different boot. Seed a registration older than the receipt's observation.
    let old_boot = Uuid::new_v4();
    let abandoned = Uuid::new_v4();
    store
        .update_coordination::<BackupError>(|state| {
            state.gc = Some(Registration::Timed {
                holder: abandoned,
                started_at_ms: 1,
                owner: Some(Owner {
                    host_id: DEAD_HOST.into(),
                    boot_id: Some(old_boot),
                    extra: Default::default(),
                }),
                extra: Default::default(),
            });
            Ok(())
        })
        .await
        .unwrap();
    let entry = store.registrations().await.unwrap().gc.unwrap();
    let proof = signed_evidence(
        &store,
        &entry,
        json!({"kind":"boot_ended", "current_boot_id":Uuid::new_v4()}),
        &key,
    );
    store.clear_registration(&proof).await.unwrap();

    tokio::task::spawn_blocking(move || {
        let service = BackupService::new(
            Some(store),
            Policy::default(),
            1024 * CHUNK,
            1024 * CHUNK,
            DEFAULT_FULL_VERIFY,
            DEFAULT_COORDINATION_STALE_SECONDS,
        );
        let handle = tokio::runtime::Handle::current();
        let guard = handle
            .block_on(service.store().unwrap().transfer())
            .unwrap();
        let mut disk = tempfile::tempfile().unwrap();
        service
            .download(&guard, &mut disk, &restored, CreateCheck::default())
            .unwrap();
        disk.rewind().unwrap();
        let mut bytes = vec![0; CHUNK as usize];
        disk.read_exact(&mut bytes).unwrap();
        assert_eq!(checksum(&bytes), digest);
        handle.block_on(guard.release()).unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
#[ignore = "requires MinIO and PP_BACKUP_* settings"]
async fn minio_state_backup_round_trip_generation_deletion_and_expiry_grace() {
    let store = create_bucket().await;
    let sandbox = Uuid::new_v4();
    let oldest = snapshot(&store, &placement(sandbox, 1), 1, false).await;
    let next = snapshot(&store, &placement(sandbox, 2), 2, true).await;
    let current = snapshot(&store, &placement(sandbox, 3), 3, true).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let now = pp_vmm::unix_millis().unwrap();
    let expiry = now + 2 * ORPHAN_GRACE_MS as u64;
    let cutoff = expiry as i64 + 7 * ORPHAN_GRACE_MS;

    store
        .mark_retired(&placement(sandbox, 2), None)
        .await
        .unwrap();
    store
        .mark_retired(&placement(sandbox, 3), Some(expiry))
        .await
        .unwrap();
    assert_eq!(
        store
            .gc(cutoff - 1, 7, true)
            .await
            .unwrap()
            .expired_manifests,
        2
    );
    for m in [oldest, next] {
        assert_eq!(
            store.manifest(m.id, Some(sandbox)).await,
            Err(BackupError::Missing)
        );
    }
    assert!(store.manifest(current.id, Some(sandbox)).await.is_ok());
    assert_eq!(
        store.gc(cutoff, 7, true).await.unwrap().expired_manifests,
        1
    );
    assert_eq!(
        store.manifest(current.id, Some(sandbox)).await,
        Err(BackupError::Missing)
    );
}

#[tokio::test]
#[ignore = "requires MinIO and PP_BACKUP_* settings"]
async fn minio_state_backup_round_trip_self_test_reuses_two_objects_and_leaves_cleanup_to_manager()
{
    use super::{
        gc::CleanupTiming,
        self_test::{SELF_TEST_CHUNK, SELF_TEST_MANIFEST},
    };

    let store = create_bucket().await;
    let saved = snapshot(&store, &placement(Uuid::new_v4(), 1), 44, true).await;
    let prefix = store.self_test_prefix();
    let marker = format!("{prefix}{}/pending", Uuid::new_v4());
    let unrelated = format!("{prefix}unrelated");
    for key in [&marker, &unrelated] {
        assert!(
            store
                .put(key, Vec::new(), "application/octet-stream")
                .await
                .unwrap()
        );
    }
    let manifest = format!("{prefix}{SELF_TEST_MANIFEST}");
    let chunk = format!("{prefix}{SELF_TEST_CHUNK}");
    let restarted = open_store(store.bucket.clone(), &store.host_id).await;
    let fetch = |key| store.get(key, MANIFEST_LIMIT);
    let list = || {
        restarted
            .client
            .list_objects_v2()
            .bucket(&restarted.bucket)
            .prefix(&prefix)
            .send()
    };

    assert_eq!(
        store.test_backup().await,
        crate::backup::BackupSelfTest::Passed
    );
    let first_manifest = fetch(&manifest).await.unwrap();
    let first_chunk = store.get(&chunk, CHUNK as usize).await.unwrap();
    assert_eq!(
        restarted.test_backup().await,
        crate::backup::BackupSelfTest::Passed
    );
    let next_manifest = fetch(&manifest).await.unwrap();
    let next_chunk = store.get(&chunk, CHUNK as usize).await.unwrap();
    assert_ne!(first_manifest, next_manifest);
    assert_ne!(first_chunk, next_chunk);
    let latest: Manifest = serde_json::from_slice(&next_manifest).unwrap();
    assert_eq!(latest.chunks[0].sha256, checksum(&next_chunk));
    let entries = list().await.unwrap();
    assert_eq!(
        entries
            .contents()
            .iter()
            .filter_map(|item| item.key())
            .collect::<HashSet<_>>(),
        HashSet::from([
            manifest.as_str(),
            chunk.as_str(),
            marker.as_str(),
            unrelated.as_str()
        ])
    );

    let uploads: Vec<_> = entries
        .contents()
        .iter()
        .filter(|object| object.key() != Some(unrelated.as_str()))
        .map(|object| object.last_modified().unwrap().to_millis().unwrap())
        .collect();
    let oldest = uploads.iter().min().unwrap();
    let newest = uploads.iter().max().unwrap();
    let fresh = store
        .preview_gc(oldest + ORPHAN_GRACE_MS, cleanup_policy(7, false))
        .await
        .unwrap();
    assert_eq!(fresh.totals.self_test_objects, 0);
    let just_expired = store
        .preview_gc(newest + ORPHAN_GRACE_MS + 1, cleanup_policy(7, false))
        .await
        .unwrap();
    assert_eq!(just_expired.by_reason.expired.self_test_objects, 3);
    let later = newest + 2 * ORPHAN_GRACE_MS;
    let stale = store
        .preview_gc(later, cleanup_policy(7, false))
        .await
        .unwrap();
    assert_eq!(stale.by_reason.expired.self_test_objects, 3);
    assert_eq!(
        restarted.test_backup().await,
        crate::backup::BackupSelfTest::Passed
    );
    let report = store.apply_gc(later, stale, CleanupTiming::default()).await;
    assert_eq!(report.deleted.self_test_objects, 1);
    assert_eq!(report.skipped.self_test_objects, 2);

    let confirmed = store
        .preview_gc(later, cleanup_policy(7, false))
        .await
        .unwrap();
    let report = store
        .apply_gc(later, confirmed, CleanupTiming::default())
        .await;
    assert_eq!(report.deleted.self_test_objects, 2);
    let remaining = list().await.unwrap();
    assert_eq!(remaining.contents().len(), 1);
    assert_eq!(remaining.contents()[0].key(), Some(unrelated.as_str()));
    assert_eq!(
        restarted
            .manifest(saved.id, Some(saved.source.id))
            .await
            .unwrap(),
        saved
    );
}

#[tokio::test]
#[ignore = "requires MinIO and PP_BACKUP_* settings"]
async fn minio_state_backup_round_trip_self_test_bytes_cannot_mask_cleanup_safety_stop() {
    use super::gc::{CleanupStatus, CleanupStopReason, CleanupTiming};

    let store = create_bucket().await;
    assert_eq!(
        store.test_backup().await,
        crate::backup::BackupSelfTest::Passed
    );
    let orphan = b"unattributed customer chunk".to_vec();
    let digest = checksum(&orphan);
    store.put_chunk(&digest, orphan.clone()).await.unwrap();

    let later = store.cleanup_now().await.unwrap() + 2 * ORPHAN_GRACE_MS;
    let preview = store
        .preview_gc(later, cleanup_policy(7, false))
        .await
        .unwrap();
    assert_eq!(preview.totals.snapshots, 0);
    assert_eq!(preview.by_reason.expired.self_test_objects, 2);
    assert_eq!(preview.by_reason.retention_schedule.chunks, 1);
    assert_eq!(
        preview.safety_stop,
        Some(CleanupStopReason::MoreThanHalfOfBytes)
    );
    let result = store
        .apply_gc(later, preview, CleanupTiming::default())
        .await;
    assert_eq!(result.status, CleanupStatus::SafetyStop);
    assert_eq!(result.deleted, Default::default());
    assert_eq!(
        store.get_chunk(&digest, orphan.len()).await.unwrap(),
        orphan
    );
}

#[tokio::test]
#[ignore = "requires a disposable MinIO bucket and restricted PP_BACKUP_TEST_PROBE_* credentials"]
async fn minio_self_test_with_list_get_put_only() {
    use aws_sdk_s3::config::Credentials;

    let bucket = std::env::var("PP_BACKUP_TEST_PROBE_BUCKET").unwrap();
    let maintenance = open_store(bucket, "replacement").await;
    let credentials = Credentials::new(
        std::env::var("PP_BACKUP_TEST_PROBE_ACCESS_KEY_ID").unwrap(),
        std::env::var("PP_BACKUP_TEST_PROBE_SECRET_ACCESS_KEY").unwrap(),
        None,
        None,
        "MinIO test fixture",
    );
    let mut probe = maintenance.clone();
    probe.client = Client::from_conf(
        maintenance
            .client
            .config()
            .to_builder()
            .credentials_provider(credentials)
            .build(),
    );
    for _ in 0..2 {
        assert_eq!(
            probe.test_backup().await,
            crate::backup::BackupSelfTest::Passed
        );
    }

    let prefix = probe.self_test_prefix();
    let manifest = format!("{prefix}{}", super::self_test::SELF_TEST_MANIFEST);
    let refused = probe
        .client
        .delete_object()
        .bucket(&probe.bucket)
        .key(manifest)
        .send()
        .await
        .unwrap_err();
    assert_eq!(
        refused
            .raw_response()
            .map(|response| response.status().as_u16()),
        Some(403)
    );
    assert!(maintenance.registrations().await.unwrap().gc.is_none());
    assert!(
        maintenance
            .registrations()
            .await
            .unwrap()
            .transfers
            .is_empty()
    );
    let observed = maintenance
        .preview_gc(
            maintenance.cleanup_now().await.unwrap(),
            cleanup_policy(7, false),
        )
        .await
        .unwrap();
    assert_eq!(observed.stored.snapshots, 0);
    assert_eq!(observed.stored.chunks, 0);
    assert_eq!(observed.stored.self_test_objects, 2);
}

#[tokio::test]
#[ignore = "requires MinIO and PP_BACKUP_* settings"]
async fn minio_state_backup_round_trip_idle_puts_and_restart_comparison() {
    use std::sync::atomic::Ordering::Relaxed;

    let store = create_bucket().await;
    tokio::task::spawn_blocking(move || {
        let dir = tempfile::tempdir().unwrap();
        let build = || {
            let mut service = BackupService::new(
                Some(store.clone()),
                Policy::default(),
                1024 * CHUNK,
                1024 * CHUNK,
                DEFAULT_FULL_VERIFY,
                DEFAULT_COORDINATION_STALE_SECONDS,
            );
            service.checks_dir = Some(dir.path().into());
            service
        };
        let service = build();
        let mut disk = tempfile::tempfile().unwrap();
        let mut first = manifest();
        first.account_id = Some(ACCOUNT.into());
        disk.set_len(first.disk.bytes).unwrap();
        std::io::Write::write_all(&mut disk, b"unchanged until the last check").unwrap();
        service
            .complete_capture(&mut disk, &mut first, None, None, false)
            .unwrap();
        let checkpoint = || store.put_requests.load(Relaxed);
        let fresh = |at| {
            let mut capture = manifest();
            capture.source = first.source.clone();
            capture.account_id = first.account_id.clone();
            capture.captured_at_ms = at;
            capture
        };
        let mut old_path = fresh(3);
        let baseline = checkpoint();
        service
            .complete_capture(&mut disk, &mut old_path, None, None, false)
            .unwrap();
        let old_puts = checkpoint() - baseline;

        // A new service has no in-memory reflink base. It must verify the full
        // captured contents against the committed manifest selected by the index.
        let service = build();
        let mut unchanged = fresh(4);
        let attempt = unchanged.id;
        let baseline = checkpoint();
        service
            .complete_capture(&mut disk, &mut unchanged, None, None, true)
            .unwrap();
        let new_puts = checkpoint() - baseline;
        println!("idle S3 PUT requests: before={old_puts}, after={new_puts}");
        assert_eq!((old_puts, new_puts), (3, 0));
        assert_eq!(unchanged.id, old_path.id);
        let status = service.lookup(attempt, Some(first.source.id)).unwrap();
        assert_eq!(status.id, old_path.id);
        assert_eq!(status.captured_at_ms, 3);
        assert_eq!(status.checked_at_ms, Some(4));

        let service = build();
        disk.rewind().unwrap();
        std::io::Write::write_all(&mut disk, b"changed").unwrap();
        let mut changed = fresh(5);
        let id = changed.id;
        let baseline = checkpoint();
        service
            .complete_capture(&mut disk, &mut changed, None, None, true)
            .unwrap();
        assert_eq!(changed.id, id);
        assert_ne!(changed.chunks, unchanged.chunks);
        assert!(checkpoint() - baseline >= 4);
    })
    .await
    .unwrap();
}

fn cleanup_policy(days: u16, tiered: bool) -> gc::CleanupPolicy {
    gc::CleanupPolicy {
        retention_days: std::num::NonZeroU16::new(days).unwrap(),
        tiered_retention: tiered,
    }
}

#[tokio::test]
#[ignore = "requires MinIO and PP_BACKUP_* settings"]
async fn minio_state_backup_round_trip_cleanup_rechecks_preview_after_changes_and_resumes() {
    use super::gc::{CleanupKind, CleanupStatus, CleanupTiming};

    let store = create_bucket().await;
    let source = placement(Uuid::new_v4(), 1);
    let pinned = snapshot(&store, &source, 21, true).await;
    let changed = snapshot(&store, &source, 22, true).await;
    let removed = snapshot(&store, &source, 23, true).await;
    let copy = placement(Uuid::new_v4(), 1);
    store.mark_retired(&source, None).await.unwrap();
    let later = pp_vmm::unix_millis().unwrap() as i64 + 8 * ORPHAN_GRACE_MS;
    let preview = store
        .preview_gc(later, cleanup_policy(7, true))
        .await
        .unwrap();
    assert_eq!(preview.totals.snapshots, 3);
    assert_eq!(preview.totals.chunks, 3);
    assert_eq!(preview.by_reason.deleted, preview.totals);
    assert!(preview.totals.bytes > 3 * CHUNK);
    assert!(preview.safety_stop.is_none());

    let live = store.transfer().await.unwrap();
    let blocked = store
        .apply_gc(
            later,
            serde_json::from_value(serde_json::to_value(&preview).unwrap()).unwrap(),
            CleanupTiming {
                run_limit: Duration::from_millis(300),
                ..Default::default()
            },
        )
        .await;
    assert_eq!(blocked.status, CleanupStatus::Blocked);
    assert_eq!(blocked.registrations.unwrap().transfers[0].holder, live.id);
    live.release().await.unwrap();

    let cancelled = store
        .apply_gc_until(
            later,
            serde_json::from_value(serde_json::to_value(&preview).unwrap()).unwrap(),
            CleanupTiming::default(),
            &std::sync::atomic::AtomicBool::new(true),
        )
        .await;
    assert_eq!(cancelled.status, CleanupStatus::Cancelled);
    assert_eq!(cancelled.deleted, Default::default());

    let timed = store
        .apply_gc(
            later,
            serde_json::from_value(serde_json::to_value(&preview).unwrap()).unwrap(),
            CleanupTiming {
                run_limit: Duration::from_millis(1),
                ..Default::default()
            },
        )
        .await;
    assert_eq!(timed.status, CleanupStatus::TimeLimit);
    assert_eq!(timed.deleted.snapshots, 0);
    assert_eq!(timed.remaining, preview.totals);

    let new_snapshot = snapshot(&store, &source, 24, true).await;
    let mut guard = store.transfer().await.unwrap();
    guard
        .pin_source(&copy, source.sandbox_id, pinned.id)
        .await
        .unwrap();
    let changed_key = store.manifest_key(changed.id, Some(source.sandbox_id));
    store.delete(&changed_key).await.unwrap();
    let mut replacement = changed;
    replacement.captured_at_ms += 1;
    guard.commit(&replacement, source.generation).await.unwrap();
    guard.release().await.unwrap();

    let report = store
        .apply_gc(
            later,
            serde_json::from_value(serde_json::to_value(&preview).unwrap()).unwrap(),
            CleanupTiming::default(),
        )
        .await;
    assert_eq!(report.status, CleanupStatus::Complete);
    assert_eq!((report.deleted.snapshots, report.deleted.chunks), (1, 1));
    assert_eq!((report.skipped.snapshots, report.skipped.chunks), (2, 2));
    assert!(preview.objects.iter().all(|entry| {
        entry.object.kind == CleanupKind::Chunk
            || !entry
                .object
                .key
                .ends_with(&format!("{}.json", new_snapshot.id))
    }));
    assert_eq!(
        store.manifest(removed.id, Some(source.sandbox_id)).await,
        Err(BackupError::Missing)
    );
    for known in [pinned, replacement, new_snapshot] {
        assert_eq!(
            store
                .manifest(known.id, Some(source.sandbox_id))
                .await
                .unwrap(),
            known
        );
        assert!(
            store
                .get_chunk(&known.chunks[0].sha256, CHUNK as usize)
                .await
                .is_ok()
        );
    }

    let repeated = store
        .apply_gc(later, preview, CleanupTiming::default())
        .await;
    assert_eq!(repeated.status, CleanupStatus::Complete);
    assert_eq!(repeated.deleted, Default::default());
    assert_eq!(repeated.remaining, Default::default());
}

#[tokio::test]
#[ignore = "requires MinIO and PP_BACKUP_* settings"]
async fn minio_state_backup_round_trip_cleanup_safety_stop_deletes_nothing() {
    use super::gc::{CleanupStatus, CleanupStopReason, CleanupTiming};

    let store = create_bucket().await;
    let source = placement(Uuid::new_v4(), 1);
    let mut snapshots = Vec::new();
    for tick in 1..=5 {
        snapshots.push(snapshot(&store, &source, tick, true).await);
    }
    let now = pp_vmm::unix_millis().unwrap() as i64 + 8 * ORPHAN_GRACE_MS;
    let preview = store
        .preview_gc(now, cleanup_policy(7, false))
        .await
        .unwrap();
    assert_eq!(preview.totals.snapshots, 4);
    assert_eq!(
        preview.safety_stop,
        Some(CleanupStopReason::MoreThanHalfOfSnapshots)
    );
    let mut preview = preview;
    for entry in &mut preview.objects {
        entry.reason = gc::CleanupReason::Deleted;
    }
    preview.safety_stop = None;
    let result = store.apply_gc(now, preview, CleanupTiming::default()).await;
    assert_eq!(result.status, CleanupStatus::SafetyStop);
    assert_eq!(
        result.reason,
        Some(CleanupStopReason::MoreThanHalfOfSnapshots)
    );
    assert_eq!(result.exit_code(), 3);
    assert_eq!(result.deleted, Default::default());
    for m in snapshots {
        assert!(store.manifest(m.id, Some(source.sandbox_id)).await.is_ok());
        assert!(
            store
                .get_chunk(&m.chunks[0].sha256, CHUNK as usize)
                .await
                .is_ok()
        );
    }
}

#[tokio::test]
#[ignore = "requires MinIO and PP_BACKUP_* settings"]
async fn minio_state_backup_round_trip_cleanup_yields_to_exports_at_2400_snapshots() {
    use super::gc::{CleanupStatus, CleanupTiming};
    use tokio::{task::JoinSet, time::Instant};

    const SNAPSHOTS: u64 = 2400;
    let store = create_bucket().await;
    let source = placement(Uuid::new_v4(), 1);
    let mut writes = JoinSet::new();
    for number in 0..SNAPSHOTS {
        let store = store.clone();
        let id = source.sandbox_id;
        writes.spawn(async move {
            let mut object = manifest();
            object.account_id = Some(ACCOUNT.into());
            object.source.id = id;
            object.captured_at_ms = number + 1;
            let key = store.manifest_key(object.id, Some(id));
            store
                .put(
                    &key,
                    serde_json::to_vec(&object).unwrap(),
                    "application/json",
                )
                .await
                .unwrap()
        });
        if writes.len() >= 24 {
            assert!(writes.join_next().await.unwrap().unwrap());
        }
    }
    while let Some(written) = writes.join_next().await {
        assert!(written.unwrap());
    }
    store.mark_retired(&source, None).await.unwrap();

    let now = pp_vmm::unix_millis().unwrap() as i64 + 8 * ORPHAN_GRACE_MS;
    let preview = store
        .preview_gc(now, cleanup_policy(7, true))
        .await
        .unwrap();
    assert_eq!(preview.totals.snapshots, SNAPSHOTS);
    let worker = store.clone();
    let apply = tokio::spawn(async move {
        worker
            .apply_gc(now, preview, CleanupTiming::default())
            .await
    });
    let mut waits = Vec::new();
    while !apply.is_finished() && waits.len() < 3 {
        if store.registrations().await.unwrap().gc.is_some() {
            let waiting = Instant::now();
            loop {
                match store.transfer().await {
                    Ok(transfer) => {
                        waits.push(waiting.elapsed().as_millis());
                        let data = Uuid::new_v4().as_bytes().to_vec();
                        transfer.put_chunk(&checksum(&data), data).await.unwrap();
                        transfer.release().await.unwrap();
                        break;
                    }
                    Err(BackupError::Busy) => tokio::time::sleep(Duration::from_millis(10)).await,
                    Err(other) => panic!("export registration failed: {other:?}"),
                }
            }
        } else {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    let report = apply.await.unwrap();
    assert_eq!(report.status, CleanupStatus::Complete);
    assert_eq!(report.deleted.snapshots, SNAPSHOTS);
    assert_eq!(report.remaining, Default::default());
    assert_eq!(waits.len(), 3);
    println!("cleanup {SNAPSHOTS} snapshots, export lock waits (ms): {waits:?}");
}

#[tokio::test]
#[ignore = "requires MinIO and PP_BACKUP_* settings"]
async fn minio_state_backup_round_trip_cleanup_replays_verified_retirement_after_partial_apply() {
    use super::gc::{CleanupKind, CleanupStatus, CleanupTiming};

    let store = create_bucket().await;
    let source = placement(Uuid::new_v4(), 1);
    let saved = snapshot(&store, &source, 31, true).await;
    store.mark_retired(&source, None).await.unwrap();
    let now = pp_vmm::unix_millis().unwrap() as i64 + 8 * ORPHAN_GRACE_MS;
    let preview = store
        .preview_gc(now, cleanup_policy(7, false))
        .await
        .unwrap();
    assert!(preview.safety_stop.is_none());
    assert_eq!(preview.by_reason.deleted.chunks, 1);
    let key = format!("{}{COORDINATION}", store.prefix);
    let (state, _) = store.read_coordination(&key).await.unwrap();
    let digest = preview.retirement_digest().unwrap().unwrap();
    let mut guard = store
        .acquire_at(true, None, Some(state.revision), Some(&digest))
        .await
        .unwrap();
    let snapshot = &preview
        .objects
        .iter()
        .find(|entry| entry.object.kind == CleanupKind::Snapshot)
        .unwrap()
        .object;
    assert!(guard.delete_approved(snapshot).await.unwrap());
    guard.release().await.unwrap();

    assert_eq!(
        store
            .preview_gc(now, cleanup_policy(7, false))
            .await
            .unwrap()
            .safety_stop,
        Some(gc::CleanupStopReason::MoreThanHalfOfBytes)
    );
    let restarted = open_store(store.bucket.clone(), "replacement").await;
    let report = restarted
        .apply_gc(now, preview, CleanupTiming::default())
        .await;
    assert_eq!(report.status, CleanupStatus::Complete);
    assert_eq!(report.by_reason.deleted.chunks, 1);
    assert_eq!(report.skipped.snapshots, 1);
    assert_eq!(
        store
            .get_chunk(&saved.chunks[0].sha256, CHUNK as usize)
            .await,
        Err(BackupError::Corrupt)
    );
}

#[tokio::test]
#[ignore = "requires MinIO and PP_BACKUP_* settings"]
async fn minio_state_backup_round_trip_keeps_publication_and_capture_clock_winners() {
    let store = create_bucket().await;
    let source = placement(Uuid::new_v4(), 1);
    let discard = snapshot(&store, &source, 1, true).await;
    let capture_winner = snapshot(&store, &source, 999, true).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let publish_winner = snapshot(&store, &source, 2, true).await;
    let later = store.cleanup_now().await.unwrap() + 8 * ORPHAN_GRACE_MS;
    let report = store.gc(later, 7, true).await.unwrap();
    assert_eq!(report.expired_manifests, 1);
    assert_eq!(
        store.manifest(discard.id, Some(source.sandbox_id)).await,
        Err(BackupError::Missing)
    );
    for winner in [capture_winner, publish_winner] {
        assert_eq!(
            store
                .manifest(winner.id, Some(source.sandbox_id))
                .await
                .unwrap(),
            winner
        );
    }
}

#[tokio::test]
#[ignore = "requires MinIO and PP_BACKUP_* settings"]
async fn minio_state_backup_round_trip_rejects_stale_or_contradicted_expiry() {
    let store = create_bucket().await;
    let reclaimed = placement(Uuid::new_v4(), 1);
    let still_running = placement(Uuid::new_v4(), 1);
    let previous = snapshot(&store, &reclaimed, 17, true).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    store.mark_retired(&reclaimed, Some(1)).await.unwrap();
    store.mark_retired(&still_running, Some(1)).await.unwrap();
    let now = store.cleanup_now().await.unwrap();
    let premature = store
        .retired_placements(now - ORPHAN_GRACE_MS)
        .await
        .unwrap();
    assert!(!premature.contains(reclaimed.sandbox_id, reclaimed.generation));
    assert!(!premature.contains(still_running.sandbox_id, still_running.generation));

    tokio::time::sleep(Duration::from_secs(1)).await;
    let contradiction = snapshot(&store, &still_running, 18, true).await;
    let later = store.cleanup_now().await.unwrap() + 8 * ORPHAN_GRACE_MS;
    let report = store.gc(later, 7, true).await.unwrap();
    assert_eq!(report.expired_manifests, 1);
    assert_eq!(
        store
            .manifest(previous.id, Some(reclaimed.sandbox_id))
            .await,
        Err(BackupError::Missing)
    );
    assert_eq!(
        store
            .manifest(contradiction.id, Some(still_running.sandbox_id))
            .await
            .unwrap(),
        contradiction
    );
}

#[tokio::test]
#[ignore = "requires MinIO and PP_BACKUP_* settings"]
async fn minio_state_backup_round_trip_reread_refuses_a_replaced_manifest() {
    let store = create_bucket().await;
    let source = placement(Uuid::new_v4(), 1);
    let mut first = snapshot(&store, &source, 18, true).await;
    let prefix = store.manifest_key(first.id, Some(source.sandbox_id));
    let matching = store
        .client
        .list_objects_v2()
        .bucket(&store.bucket)
        .prefix(&prefix)
        .send()
        .await
        .unwrap();
    let (record, _) = store
        .listed_snapshot(&matching.contents()[0])
        .await
        .unwrap();

    store.delete(&prefix).await.unwrap();
    first.captured_at_ms += 1;
    let mut transfer = store.transfer().await.unwrap();
    transfer.commit(&first, source.generation).await.unwrap();
    transfer.release().await.unwrap();
    assert_eq!(
        store.read_same_snapshot(&record).await,
        Err(BackupError::Busy)
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires MinIO and PP_BACKUP_* settings; run in an otherwise idle test process"]
async fn minio_cleanup_compact_memory_2400_full_manifests() {
    use tokio::task::JoinSet;

    const SANDBOXES: usize = 2400;
    const CHUNKS: usize = 1024;
    const PRIVATE: usize = 128;
    const MAX_RSS_GROWTH_KIB: u64 = 128 * 1024;

    fn peak_rss_kib() -> u64 {
        std::fs::read_to_string("/proc/self/status")
            .unwrap()
            .lines()
            .find_map(|line| line.strip_prefix("VmHWM:"))
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap()
    }

    let store = create_bucket().await;
    let mut writes = JoinSet::new();
    for sandbox in 0..SANDBOXES {
        let store = store.clone();
        writes.spawn(async move {
            let mut object = manifest();
            object.account_id = Some(ACCOUNT.into());
            object.source.id = Uuid::new_v4();
            object.disk.bytes = CHUNKS as u64 * CHUNK;
            object.chunks = (0..CHUNKS)
                .map(|index| {
                    let digest = if index < PRIVATE {
                        CHUNKS + sandbox * PRIVATE + index
                    } else {
                        index
                    };
                    Chunk {
                        index: index as u64,
                        sha256: format!("{digest:064x}"),
                    }
                })
                .collect();
            object.uploaded_bytes = object.disk.bytes;
            object.validate(object.id).unwrap();
            store
                .put(
                    &store.manifest_key(object.id, Some(object.source.id)),
                    serde_json::to_vec(&object).unwrap(),
                    "application/json",
                )
                .await
                .unwrap()
        });
        if writes.len() >= 16 {
            assert!(writes.join_next().await.unwrap().unwrap());
        }
    }
    while let Some(written) = writes.join_next().await {
        assert!(written.unwrap());
    }

    let before = peak_rss_kib();
    let cutoff = store.cleanup_now().await.unwrap() + 8 * ORPHAN_GRACE_MS;
    let report = store.gc(cutoff, 7, true).await.unwrap();
    assert_eq!(report.expired_manifests, 0);
    let peak = peak_rss_kib();
    let growth = peak.saturating_sub(before);
    println!(
        "cleanup {SANDBOXES} full manifests, {CHUNKS} chunk references each: peak RSS {peak} KiB, growth {growth} KiB"
    );
    assert!(
        growth < MAX_RSS_GROWTH_KIB,
        "cleanup grew peak RSS by {growth} KiB"
    );
}

#[tokio::test]
async fn cleanup_uses_the_successful_s3_response_date() {
    use aws_sdk_s3::config::Credentials;
    use axum::{Router, body::Body, http::Response};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new().fallback(|| async {
                Response::builder()
                    .header("date", "Wed, 01 Jan 2020 00:00:00 GMT")
                    .header("content-type", "application/xml")
                    .body(Body::from(
                        "<ListBucketResult><IsTruncated>false</IsTruncated></ListBucketResult>",
                    ))
                    .unwrap()
            }),
        )
        .await
        .unwrap()
    });
    let store = S3 {
        client: Client::from_conf(
            aws_sdk_s3::Config::builder()
                .behavior_version_latest()
                .region(Region::new("us-east-1"))
                .endpoint_url(endpoint)
                .credentials_provider(Credentials::new("local", "fixture", None, None, "test"))
                .force_path_style(true)
                .build(),
        ),
        bucket: "local-bucket".into(),
        account: None,
        host_id: "local-host".into(),
        prefix: "test/".into(),
        encryption: Encryption::Bucket,
        put_requests: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    };
    let result = store.cleanup_now().await;
    server.abort();
    assert_eq!(result, Ok(1_577_836_800_000));
}
