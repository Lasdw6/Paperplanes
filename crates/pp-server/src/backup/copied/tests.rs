use super::{
    super::{
        s3::gc_fault_tests::{ACCOUNT, NOW},
        sleep_copy::CopyFile,
        sleep_upload::tests::{Server, Sleep, service},
        tests::manifest,
    },
    *,
};
use pp_api::SandboxState;

/// The sandbox counts only in S3. Its server cannot read a disk at all.
async fn away(dir: &Path) -> Server {
    let mut server = Server::new(Sleep::new()).await;
    with_checks(&mut server, dir);
    let record = server.upload().await.unwrap();
    let key = server.folder(record.copy).key(CopyFile::Record);
    server.vmm.sleep.set_away(SleepAway {
        copy: record.copy,
        host_id: record.host_id,
        generation: record.generation,
        record_sha256: checksum(&server.object(&key)),
        claim: Uuid::new_v4(),
        stage: AwayStage::Away,
    });
    server
}

/// The server as a new process finds it.
fn with_checks(server: &mut Server, dir: &Path) {
    let mut service = service(server.service.store().unwrap().clone());
    let new = Arc::get_mut(&mut service).unwrap();
    new.checks_dir = Some(dir.join("backup-checks"));
    new.full_verify = DEFAULT_FULL_VERIFY;
    new.find_final_backups().unwrap();
    server.service = service;
}

async fn capture(server: &Server, state: SandboxState, last: bool) -> Reply {
    let mut sandbox = server.source.clone();
    sandbox.state = state;
    server
        .ask(Request::Capture {
            sandbox,
            sandbox_type: None,
            guest: manifest().guest,
            report_busy: true,
            distinguish_capture_busy: true,
            account: Some(ACCOUNT.into()),
            placement: None,
            reuse_unchanged: true,
            remember: true,
            last,
        })
        .await
}

/// Waits until the upload has ended, and returns how it ended.
async fn ended(server: &Server, reply: Reply) -> StateSnapshot {
    let Reply::Snapshot(snapshot) = reply else {
        panic!("{reply:?}");
    };
    let hosted = || HostedSource {
        account_id: ACCOUNT.into(),
        sandbox_id: server.source.id,
        revision_switch: None,
        sandbox_type: None,
        host_id: None,
    };
    for _ in 0..400 {
        let (id, hosted) = (snapshot.id, Some(hosted()));
        match server.ask(Request::Get { id, hosted }).await {
            Reply::Snapshot(found) if found.status != BackupStatus::Pending => return found,
            Reply::Snapshot(_) | Reply::Error(BackupError::Busy) => {}
            reply => panic!("{reply:?}"),
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the backup did not end");
}

async fn backups(server: &Server) -> Vec<Manifest> {
    let keys = server.keys("manifests/");
    let found = keys.iter().filter(|key| key.ends_with(".json"));
    let found: Vec<Manifest> = found
        .map(|key| serde_json::from_slice(&server.object(key)).unwrap())
        .collect();
    for backup in &found {
        assert_eq!(backup.disk, manifest().disk);
        let chunks = &backup.chunks;
        assert_eq!(chunks.iter().map(|c| c.index).collect::<Vec<_>>(), [0, 2]);
        assert!(server.service.store().unwrap().has_blocks_of(backup).await);
    }
    found
}

async fn clean_up(server: &Server) {
    for _ in 0..2 {
        let store = server.service.store().unwrap();
        store.gc(NOW, 7, true).await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sandbox_in_the_storage_is_backed_up_from_there() {
    let dir = tempfile::tempdir().unwrap();
    let server = away(dir.path()).await;
    let blocks = server.keys("chunks/");
    let first = capture(&server, SandboxState::Running, false).await;
    let first = ended(&server, first).await;
    assert_eq!(first.status, BackupStatus::Complete);
    let stored = backups(&server).await;
    assert_eq!(stored.len(), 1);
    assert_eq!((stored[0].id, stored[0].uploaded_bytes), (first.id, 0));
    assert_eq!(server.keys("chunks/"), blocks);
    assert_eq!(server.vmm.sleep.stage(), Some(AwayStage::Away));

    // One is enough for one sleep, and a stopped sandbox gets its own.
    for (state, count) in [(SandboxState::Running, 1), (SandboxState::Dead, 2)] {
        let again = capture(&server, state, false).await;
        assert_eq!(ended(&server, again).await.status, BackupStatus::Complete);
        assert_eq!(backups(&server).await.len(), count);
    }
    assert_eq!(server.service.status(false).1.final_backups_lost, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_backup_has_the_blocks_of_the_record_that_was_checked() {
    let dir = tempfile::tempdir().unwrap();
    let server = away(dir.path()).await;
    let record = server
        .folder(server.vmm.sleep.away().unwrap().copy)
        .key(CopyFile::Record);
    let mut other: serde_json::Value = serde_json::from_slice(&server.object(&record)).unwrap();
    // Valid too, but without one block of the disk.
    other["disk"]["chunks"]
        .as_array_mut()
        .unwrap()
        .pop()
        .unwrap();
    let other = serde_json::to_vec(&other).unwrap();
    server.bucket.lock().unwrap().changes_after_get = Some((format!("test/{record}"), other));
    let backup = capture(&server, SandboxState::Running, false).await;
    assert_eq!(ended(&server, backup).await.status, BackupStatus::Complete);
    // This also checks that it has all blocks.
    assert_eq!(backups(&server).await.len(), 1);
    assert!(server.bucket.lock().unwrap().changes_after_get.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_later_sleep_gets_a_backup_of_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let server = away(dir.path()).await;
    let first = capture(&server, SandboxState::Running, false).await;
    ended(&server, first).await;
    // The sandbox ran and sleeps again, now without the last block.
    let mut away = server.vmm.sleep.away().unwrap();
    let key = server.folder(away.copy).key(CopyFile::Record);
    let mut record: serde_json::Value = serde_json::from_slice(&server.object(&key)).unwrap();
    record["disk"]["chunks"].as_array_mut().unwrap().pop();
    let data = serde_json::to_vec(&record).unwrap();
    away.record_sha256 = checksum(&data);
    server.vmm.sleep.set_away(away);
    {
        let mut bucket = server.bucket.lock().unwrap();
        bucket.objects.get_mut(&format!("test/{key}")).unwrap().1 = data;
    }
    let second = capture(&server, SandboxState::Running, false).await;
    let second = ended(&server, second).await;
    assert_eq!(second.status, BackupStatus::Complete);
    let manifests = server.keys("manifests/");
    let stored = manifests
        .iter()
        .find(|key| key.contains(&second.id.to_string()));
    let stored: Manifest = serde_json::from_slice(&server.object(stored.unwrap())).unwrap();
    assert_eq!(stored.chunks.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn until_it_has_left_its_own_files_are_backed_up() {
    let dir = tempfile::tempdir().unwrap();
    let server = away(dir.path()).await;
    let mut leaving = server.vmm.sleep.away().unwrap();
    leaving.stage = AwayStage::Leaving;
    server.vmm.sleep.set_away(leaving);
    // This server has no files that it could read.
    let reply = capture(&server, SandboxState::Running, false).await;
    assert!(matches!(reply, Reply::Error(BackupError::Capture)));
    assert!(backups(&server).await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sandbox_that_leaves_during_its_last_backup_is_backed_up_from_the_copy() {
    let dir = tempfile::tempdir().unwrap();
    let server = away(dir.path()).await;
    let mut leaving = server.vmm.sleep.away().unwrap();
    leaving.stage = AwayStage::Leaving;
    server.vmm.sleep.set_away(leaving);
    let sleep = &server.vmm.sleep;
    sleep.leaves_during_capture.store(true, Ordering::Release);
    let last = capture(&server, SandboxState::Running, true).await;
    assert_eq!(ended(&server, last).await.status, BackupStatus::Complete);
    assert_eq!(backups(&server).await.len(), 1);
    assert_eq!(server.service.status(false).1.final_backups_lost, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_last_backup_keeps_the_copy_until_it_is_stored() {
    let dir = tempfile::tempdir().unwrap();
    let mut server = away(dir.path()).await;
    let placement = Placement {
        sandbox_id: server.source.id,
        generation: server.vmm.sleep.away().unwrap().generation,
    };
    let delete = || Request::MarkDeleted {
        account: ACCOUNT.into(),
        placement: placement.clone(),
    };
    // Nothing can be uploaded, because others have the turn.
    let busy = Arc::clone(&server.service.transfer);
    let turn = busy.try_acquire().unwrap();
    let reply = capture(&server, SandboxState::Running, true).await;
    assert!(matches!(reply, Reply::Snapshot(_)), "{reply:?}");
    let waiting = |server: &Server| server.service.status(false).1.final_backups_waiting;
    assert_eq!(waiting(&server), 1);
    let reply = server.ask(delete()).await;
    assert!(matches!(reply, Reply::Error(BackupError::Busy)));
    clean_up(&server).await;
    assert!(backups(&server).await.is_empty());

    // The process is gone. A new one goes on, without any file of the sandbox.
    server.service.stopping.store(true, Ordering::Release);
    drop(turn);
    with_checks(&mut server, dir.path());
    assert_eq!(waiting(&server), 1);
    let service = Arc::clone(&server.service);
    tokio::task::spawn_blocking(move || service.upload_finals())
        .await
        .unwrap();
    assert_eq!(waiting(&server), 0);
    assert_eq!(backups(&server).await.len(), 1);

    // Now the copy can go, and the backup still has every block.
    assert!(matches!(server.ask(delete()).await, Reply::Deleted));
    {
        // Not long ago, so its backups are still kept.
        let mut bucket = server.bucket.lock().unwrap();
        let mark = bucket
            .objects
            .keys()
            .find(|key| key.contains("retention/deleted/"));
        let mark = mark.unwrap().clone();
        bucket.list_dates.insert(mark, "2015-10-29T04:28:00Z");
    }
    clean_up(&server).await;
    assert!(server.keys("sleep/").is_empty());
    assert_eq!(backups(&server).await.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_damaged_copy_is_never_taken_for_a_backup() {
    let dir = tempfile::tempdir().unwrap();
    for (broken, error) in [
        ("record", BackupError::Corrupt),
        ("block", BackupError::Missing),
    ] {
        let server = away(dir.path()).await;
        if broken == "record" {
            let mut other = server.vmm.sleep.away().unwrap();
            other.record_sha256 = "0".repeat(64);
            server.vmm.sleep.set_away(other);
        } else {
            let block = format!("test/{}", server.keys("chunks/")[0]);
            server.bucket.lock().unwrap().objects.remove(&block);
        }
        let reply = capture(&server, SandboxState::Running, false).await;
        let ended = ended(&server, reply).await;
        assert_eq!(ended.status, BackupStatus::Failed, "{broken}");
        assert_eq!(ended.error, Some(error), "{broken}");
        assert!(backups(&server).await.is_empty(), "{broken}");
    }
}

/// Backups were turned off after the sandbox expired and before its last backup was stored.
#[tokio::test(flavor = "multi_thread")]
async fn an_expiry_with_backups_off_waits_for_a_last_backup_that_needs_the_copy() {
    let dir = tempfile::tempdir().unwrap();
    let server = away(dir.path()).await;
    assert!(!server.service.policy.captures_enabled());
    let placement = Placement {
        sandbox_id: server.source.id,
        generation: server.vmm.sleep.away().unwrap().generation,
    };
    let expire = || {
        server.ask(Request::MarkExpired {
            account: ACCOUNT.into(),
            placement: placement.clone(),
            expired_at_ms: 1,
        })
    };
    // Nothing can be uploaded yet.
    let turn = Arc::clone(&server.service.transfer)
        .try_acquire_owned()
        .unwrap();
    let reply = capture(&server, SandboxState::Dead, true).await;
    assert!(matches!(reply, Reply::Snapshot(_)), "{reply:?}");
    let waiting = || server.service.status(false).1.final_backups_waiting;
    assert_eq!(waiting(), 1);
    let reply = expire().await;
    assert!(
        matches!(reply, Reply::Error(BackupError::Busy)),
        "{reply:?}"
    );
    let copy = server.keys("sleep/");
    clean_up(&server).await;
    assert_eq!(server.keys("sleep/"), copy);

    drop(turn);
    tokio::time::timeout(Duration::from_secs(30), async {
        while waiting() != 0 {
            let service = Arc::clone(&server.service);
            tokio::task::spawn_blocking(move || service.upload_finals())
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(backups(&server).await.len(), 1);
    let reply = expire().await;
    assert!(matches!(reply, Reply::Deleted), "{reply:?}");
}
