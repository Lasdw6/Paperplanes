use super::{
    super::{
        s3::gc_fault_tests::NOW,
        sleep_upload::tests::{ACCOUNT_ID, Server, Sleep, service},
    },
    *,
};
use pp_vmm::AwayStage::{Away, Leaving, Removed};

/// A server whose sleeping sandbox has a finished copy and may leave.
async fn copied(sleep: Arc<Sleep>) -> Server {
    let mut server = Server::new(sleep).await;
    release(&mut server.service);
    server.upload().await.unwrap();
    server
}

fn release(service: &mut Arc<BackupService>) {
    Arc::get_mut(service).unwrap().policy.sleep_release = true;
}

/// Like `copied`, and S3 has the only copy. The files here are gone.
async fn left(sleep: Arc<Sleep>) -> Server {
    let server = copied(sleep).await;
    server.ask_to_leave().await;
    assert_eq!(server.vmm.sleep.stage(), Some(Removed));
    server
}

impl Server {
    /// One try, until it has ended.
    async fn ask_to_leave(&self) {
        self.ask_for_copy().await;
        self.copy_ended().await;
    }

    fn restart_with(&mut self, copies: bool, release: bool) {
        let mut service = service(self.service.store().unwrap().clone());
        let policy = &mut Arc::get_mut(&mut service).unwrap().policy;
        (policy.sleep_copies, policy.sleep_release) = (copies, release);
        self.service = service;
    }

    async fn copy_ended(&self) {
        let turn = self.service.sleep_copy.acquire();
        let turn = tokio::time::timeout(Duration::from_secs(20), turn);
        drop(turn.await.unwrap().unwrap());
    }

    /// Asks like a wake, until something has ended.
    async fn bring_back(&self) -> Result<(), VmmError> {
        bring_back(&self.service, &self.vmm, self.source.id).await
    }

    /// One wake, which only starts the download.
    async fn ask_to_bring_back(&self) {
        let (service, vmm) = (Arc::clone(&self.service), Arc::clone(&self.vmm));
        let id = self.source.id;
        let asked = tokio::task::spawn_blocking(move || service.bring_back(&*vmm, id));
        assert!(matches!(asked.await.unwrap(), Err(VmmError::SleepBusy)));
    }

    async fn returns_ended(&self) {
        let ended = async {
            while self.service.sleep_return_slots.available_permits() != AT_ONCE {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(20), ended)
            .await
            .unwrap();
    }

    /// What the runtime is told about the sandbox.
    fn reported(&self) -> Option<AwayStage> {
        let inventory = self.service.power_inventory(&*self.vmm).unwrap();
        inventory.away.get(&self.source.id).copied()
    }

    fn copy(&self) -> CopyFolder {
        self.folder(self.vmm.sleep.noted()[0].copy)
    }

    fn change(&self, key: &str, change: impl FnOnce(&mut Vec<u8>)) {
        let mut bucket = self.bucket.lock().unwrap();
        change(&mut bucket.objects.get_mut(&format!("test/{key}")).unwrap().1);
    }

    fn remove(&self, key: &str) {
        let mut bucket = self.bucket.lock().unwrap();
        bucket.objects.remove(&format!("test/{key}")).unwrap();
    }

    /// S3 may say that it has the only copy only after the server wrote that down.
    fn check_order(&self) {
        let released = self.copy().key(CopyFile::Released);
        if self.keys("sleep/").contains(&released) {
            assert!(self.vmm.sleep.stage().is_some());
        }
    }
}

async fn bring_back(
    service: &Arc<BackupService>,
    vmm: &Arc<impl Vmm + 'static>,
    id: Uuid,
) -> Result<(), VmmError> {
    for _ in 0..400 {
        let (service, vmm) = (Arc::clone(service), Arc::clone(vmm));
        let asked = tokio::task::spawn_blocking(move || service.bring_back(&*vmm, id));
        match asked.await.unwrap() {
            Err(VmmError::SleepBusy) => tokio::time::sleep(Duration::from_millis(25)).await,
            ended => return ended,
        }
    }
    Err(VmmError::SleepBusy)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sleep_leaves_and_comes_back_whole() {
    for sleep in [Sleep::new(), Sleep::with_memory(Vec::new())] {
        let has_memory = !sleep.memory.is_empty();
        let server = left(sleep).await;
        let sleep = &server.vmm.sleep;
        let claim = sleep.noted()[0].claim.unwrap();
        // S3 has the only copy, so cleanup never touches it.
        server
            .service
            .store()
            .unwrap()
            .gc(NOW, 7, true)
            .await
            .unwrap();
        server.check_copy();
        assert!(
            !server
                .keys("sleep/")
                .contains(&server.copy().key(CopyFile::Claim))
        );

        server.bring_back().await.unwrap();
        assert_eq!(sleep.stage(), None);
        let arrived = sleep.arrived();
        assert!(arrived.disk == sleep.disk());
        assert_eq!(arrived.memory.is_some(), has_memory);
        if let Some((memory, state)) = arrived.memory {
            assert!(memory == sleep.memory);
            assert_eq!(state, sleep.state);
        }
        // Until it runs, a crash can need the copy again.
        server
            .service
            .store()
            .unwrap()
            .gc(NOW, 7, true)
            .await
            .unwrap();
        server.check_copy();
        // The same sleep does not leave twice.
        server.ask_to_leave().await;
        assert_eq!(sleep.stage(), None);

        sleep.awake.store(true, Ordering::Release);
        server.ask(Request::SettleSleepCopies).await;
        let used = server.object(&server.keys("sleep/").pop().unwrap());
        let used: sleep_copy::Used = serde_json::from_slice(&used).unwrap();
        assert_eq!(used.claim, Some(claim));
        for _ in 0..2 {
            server
                .service
                .store()
                .unwrap()
                .gc(NOW, 7, true)
                .await
                .unwrap();
        }
        assert_eq!(server.keys("sleep/"), [""; 0]);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_leaves_before_s3_proves_every_checksum() {
    for (file, has_checksum) in [
        ("/memory/", true),
        ("/state", false),
        ("chunks/", false),
        ("chunks/", true),
    ] {
        let server = copied(Sleep::new()).await;
        let key = {
            let mut bucket = server.bucket.lock().unwrap();
            // Without a stored checksum the server reads the file.
            let key = bucket
                .objects
                .keys()
                .find(|key| key.contains(file))
                .unwrap()
                .clone();
            if has_checksum {
                let record = bucket
                    .checksums
                    .iter()
                    .find(|(key, _)| key.ends_with("record.json"));
                let other = record.unwrap().1.clone();
                bucket.checksums.insert(key.clone(), other).unwrap();
            } else {
                bucket.checksums.remove(&key).unwrap();
                // The same size, so only the content says it.
                bucket.objects.get_mut(&key).unwrap().1[0] ^= 1;
            }
            key
        };
        for _ in 0..2 {
            server.ask_to_leave().await;
            assert_eq!(server.vmm.sleep.stage(), None, "{key} {has_checksum}");
        }
        assert!(
            !server
                .keys("sleep/")
                .contains(&server.copy().key(CopyFile::Released))
        );
    }
    // Blocks of older backups have no checksum in S3, and that is fine.
    let server = copied(Sleep::new()).await;
    server.bucket.lock().unwrap().checksums.clear();
    server.ask_to_leave().await;
    assert_eq!(server.vmm.sleep.stage(), Some(Removed));
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_leaves_without_its_own_switch() {
    let server = Server::new(Sleep::new()).await;
    server.upload().await.unwrap();
    for _ in 0..2 {
        server.ask_to_leave().await;
    }
    assert_eq!(server.vmm.sleep.stage(), None);
    assert!(
        !server
            .keys("sleep/")
            .contains(&server.copy().key(CopyFile::Released))
    );
    server.bring_back().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_release_that_began_is_finished_after_the_switches_were_turned_off() {
    for copies in [true, false] {
        for stage in [Leaving, Away] {
            let mut server = if stage == Away {
                left_with_files(Sleep::new()).await
            } else {
                let server = copied(Sleep::new()).await;
                // After its registration, nothing more arrives.
                server.bucket.lock().unwrap().gone_after = Some((1, false));
                server.ask_to_leave().await;
                server.bucket.lock().unwrap().come_back();
                clear_registrations(&server).await;
                server
            };
            assert_eq!(server.vmm.sleep.stage(), Some(stage));
            server.restart_with(copies, false);
            server.ask_to_leave().await;
            let now = server.vmm.sleep.stage();
            assert_eq!(now, Some(Removed), "{copies} {stage:?}");
            server.bring_back().await.unwrap();
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sleep_still_comes_back_and_its_copy_goes_after_both_switches_were_turned_off() {
    let mut server = left(Sleep::new()).await;
    server.restart_with(false, false);
    server.bring_back().await.unwrap();
    let sleep = &server.vmm.sleep;
    assert_eq!(sleep.stage(), None);
    assert!(sleep.arrived().disk == sleep.disk());
    assert!(sleep.arrived().memory.is_some());
    sleep.awake.store(true, Ordering::Release);
    server.ask(Request::SettleSleepCopies).await;
    for _ in 0..2 {
        let store = server.service.store().unwrap();
        store.gc(NOW, 7, true).await.unwrap();
    }
    assert_eq!(server.keys("sleep/"), [""; 0]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_stops_while_a_sleep_leaves_never_forgets_it() {
    // Every write of a release can be the last, and S3 can have stored it or not.
    let mut cases = JoinSet::new();
    for writes in 0..3 {
        for stored in [false, true] {
            for wake in [false, true] {
                cases.spawn(stop_while_leaving(writes, stored, wake));
            }
        }
    }
    while let Some(ended) = cases.join_next().await {
        ended.unwrap();
    }
}

async fn stop_while_leaving(writes: usize, stored: bool, wake: bool) {
    let server = copied(Sleep::new()).await;
    server.bucket.lock().unwrap().gone_after = Some((writes, stored));
    server.ask_to_leave().await;
    server.check_order();
    server.bucket.lock().unwrap().come_back();
    clear_registrations(&server).await;

    let sleep = &server.vmm.sleep;
    let stage = sleep.stage();
    if wake {
        server.bring_back().await.unwrap();
        let claim = server.copy().key(CopyFile::Claim);
        assert_eq!(server.keys("sleep/").contains(&claim), stage.is_some());
        // The files here were still whole.
        assert_eq!(sleep.has_arrived(), matches!(stage, Some(Away | Removed)));
    } else {
        server.ask_to_leave().await;
        assert_eq!(sleep.stage(), Some(Removed), "{writes} {stored}");
        server.bring_back().await.unwrap();
        assert!(sleep.arrived().disk == sleep.disk());
    }
    assert_eq!(sleep.stage(), None);
}

/// What an operator does after a server stopped without an answer from S3.
async fn clear_registrations(server: &Server) {
    let mut bucket = server.bucket.lock().unwrap();
    let (_, data) = bucket.objects.get_mut("test/coordination.json").unwrap();
    let mut state: serde_json::Value = serde_json::from_slice(data).unwrap();
    state["transfers"] = serde_json::json!([]);
    *data = serde_json::to_vec(&state).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_answer_to_a_claim_does_not_lose_the_sandbox() {
    for stored in [false, true] {
        let server = left(Sleep::new()).await;
        server.bucket.lock().unwrap().gone_after = Some((0, stored));
        assert!(matches!(
            server.bring_back().await,
            Err(VmmError::SleepReturn(ReturnFailure::StorageUnavailable))
        ));
        assert_eq!(server.vmm.sleep.stage(), Some(Removed));
        assert!(!server.vmm.sleep.has_arrived());
        server.bucket.lock().unwrap().come_back();
        server.bring_back().await.unwrap();
        assert!(server.vmm.sleep.arrived().memory.is_some());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn of_two_servers_only_one_gets_the_sandbox() {
    for _ in 0..10 {
        let first = left(Sleep::new()).await;
        // The other one has its own claim.
        let second = first.twin().await;
        let mut away = first.vmm.sleep.away().unwrap();
        away.claim = Uuid::new_v4();
        away.host_id = "host-2".into();
        second.vmm.sleep.set_away(away);

        let (one, two) = tokio::join!(first.bring_back(), second.bring_back());
        let (won, lost, loser) = if one.is_ok() {
            (&first, two, &second)
        } else {
            (&second, one, &first)
        };
        assert!(won.vmm.sleep.has_arrived());
        for lost in [lost, loser.bring_back().await] {
            assert!(
                matches!(lost, Err(VmmError::SleepReturn(ReturnFailure::Claimed))),
                "{lost:?}"
            );
            assert!(!loser.vmm.sleep.has_arrived());
            assert_eq!(loser.vmm.sleep.stage(), Some(Removed));
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_stopped_goes_on_with_its_own_claim() {
    let mut server = left(Sleep::new()).await;
    // It stopped at the last moment, with every file already downloaded.
    server.vmm.sleep.fail_to_finish(1);
    server.ask_to_bring_back().await;
    server.returns_ended().await;
    assert_eq!(server.vmm.sleep.stage(), Some(Removed));
    let mut restarted = service(server.service.store().unwrap().clone());
    release(&mut restarted);
    server.service = restarted;
    server.bring_back().await.unwrap();
    assert!(server.vmm.sleep.arrived().disk == server.vmm.sleep.disk());
}

#[tokio::test(flavor = "multi_thread")]
async fn without_room_nothing_is_claimed() {
    let server = left(Sleep::new()).await;
    server.vmm.sleep.full.store(true, Ordering::Release);
    assert!(matches!(
        server.bring_back().await,
        Err(VmmError::HostCapacity { .. })
    ));
    assert!(
        !server
            .keys("sleep/")
            .contains(&server.copy().key(CopyFile::Claim))
    );
    server.vmm.sleep.full.store(false, Ordering::Release);
    server.bring_back().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_disk_that_fills_up_during_the_download_loses_nothing() {
    for file in ["disk", "memory"] {
        let server = left(Sleep::new()).await;
        let sleep = &server.vmm.sleep;
        *sleep.no_room_for.lock().unwrap() = Some(file);
        server.ask_to_bring_back().await;
        server.returns_ended().await;
        // Above all, this does not mean that the memory in S3 is damaged.
        assert!(!sleep.has_arrived(), "{file}");
        assert_eq!(sleep.stage(), Some(Removed));
        *sleep.no_room_for.lock().unwrap() = None;
        server.bring_back().await.unwrap();
        assert!(sleep.arrived().disk == sleep.disk());
        assert!(sleep.arrived().memory.is_some());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn missing_or_damaged_memory_means_a_start_from_the_disk() {
    for file in [CopyFile::Pack(0), CopyFile::State] {
        for damage in [0, 1, 2] {
            let server = left(Sleep::new()).await;
            let key = server.copy().key(file);
            match damage {
                0 => server.remove(&key),
                1 => server.change(&key, |data| data[0] ^= 1),
                _ => server.change(&key, |data| data.truncate(data.len() - 1)),
            }
            server.bring_back().await.unwrap();
            let arrived = server.vmm.sleep.arrived();
            assert!(arrived.memory.is_none(), "{file:?} {damage}");
            assert!(arrived.disk == server.vmm.sleep.disk());
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_or_damaged_disk_never_starts() {
    for damage in [0, 1, 2, 3] {
        let server = left(Sleep::new()).await;
        let block = server.keys("chunks/").pop().unwrap();
        let record = server.copy().key(CopyFile::Record);
        match damage {
            0 => server.remove(&block),
            1 => server.change(&block, |data| data[9] ^= 1),
            2 => server.remove(&record),
            // Valid, but not what was released.
            _ => server.change(&record, |data| data.push(b' ')),
        }
        for _ in 0..2 {
            assert!(
                matches!(
                    server.bring_back().await,
                    Err(VmmError::SleepReturn(ReturnFailure::Damaged))
                ),
                "{damage}"
            );
            assert!(!server.vmm.sleep.has_arrived());
            assert_eq!(server.vmm.sleep.stage(), Some(Removed));
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_disk_comes_from_the_record_that_was_checked() {
    let server = left(Sleep::new()).await;
    let record = server.copy().key(CopyFile::Record);
    let mut other: serde_json::Value = serde_json::from_slice(&server.object(&record)).unwrap();
    // Valid too, but without one block of the disk.
    other["disk"]["chunks"]
        .as_array_mut()
        .unwrap()
        .pop()
        .unwrap();
    let other = serde_json::to_vec(&other).unwrap();
    server.bucket.lock().unwrap().changes_after_get = Some((format!("test/{record}"), other));
    server.bring_back().await.unwrap();
    assert!(server.bucket.lock().unwrap().changes_after_get.is_none());
    let sleep = &server.vmm.sleep;
    assert!(sleep.arrived().disk == sleep.disk());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_storage_that_goes_away_in_the_middle_loses_nothing() {
    for file in ["/memory/", "/state", "chunks/"] {
        let server = left(Sleep::new()).await;
        server.bucket.lock().unwrap().deny = Some(("GET", file));
        for _ in 0..2 {
            assert!(matches!(
                server.bring_back().await,
                Err(VmmError::SleepReturn(ReturnFailure::StorageUnavailable))
            ));
            // Above all, good memory is not thrown away.
            assert!(!server.vmm.sleep.has_arrived());
            assert_eq!(server.vmm.sleep.stage(), Some(Removed));
        }
        server.bucket.lock().unwrap().deny = None;
        server.bring_back().await.unwrap();
        assert!(server.vmm.sleep.arrived().memory.is_some());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_download_outlasts_a_short_outage() {
    let server = left(Sleep::new()).await;
    server.bucket.lock().unwrap().failing_reads = 12;
    server.bring_back().await.unwrap();
    assert_eq!(server.bucket.lock().unwrap().failing_reads, 0);
    assert!(server.vmm.sleep.arrived().memory.is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_delete_or_an_expiry_ends_the_download() {
    let server = left(Sleep::new()).await;
    // The storage answers so slowly that the delete comes in the middle.
    server.bucket.lock().unwrap().failing_reads = usize::MAX;
    server.ask_to_bring_back().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    server.vmm.sleep.awake.store(true, Ordering::Release);
    server.returns_ended().await;
    assert!(!server.vmm.sleep.has_arrived());
    // Not the storage ended it.
    server.ask_to_bring_back().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_storage_that_stays_away_does_not_keep_a_wake_waiting_forever() {
    let server = left(Sleep::new()).await;
    server.bucket.lock().unwrap().failing_reads = usize::MAX;
    server.ask_to_bring_back().await;
    server.returns_ended().await;
    assert!(matches!(
        server.bring_back().await,
        Err(VmmError::SleepReturn(ReturnFailure::StorageUnavailable))
    ));
    server.bucket.lock().unwrap().failing_reads = 0;
    server.bring_back().await.unwrap();
    assert!(server.vmm.sleep.arrived().memory.is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wake_does_not_wait_for_the_proof() {
    let server = copied(Sleep::new()).await;
    // The release cannot begin while a cleanup holds the lock.
    let store = server.service.store().unwrap();
    let cleanup = store.acquire(true, None).await.unwrap();
    let started = server.ask_for_copy().await;
    assert!(matches!(started, Reply::SleepCopy(SleepCopied::Leaving)));
    assert_eq!(server.vmm.sleep.stage(), None);
    let (service, vmm) = (Arc::clone(&server.service), Arc::clone(&server.vmm));
    let id = server.source.id;
    let asked = tokio::task::spawn_blocking(move || service.bring_back(&*vmm, id));
    asked.await.unwrap().unwrap();
    server.vmm.sleep.awake.store(true, Ordering::Release);
    cleanup.release().await.unwrap();
    server.copy_ended().await;
    assert_eq!(server.vmm.sleep.stage(), None);
    let released = server.copy().key(CopyFile::Released);
    assert!(!server.keys("sleep/").contains(&released));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sandbox_that_wakes_during_the_proof_keeps_its_files() {
    let server = copied(Sleep::new()).await;
    let sleep = &server.vmm.sleep;
    sleep.wakes_during_proof.store(true, Ordering::Release);
    server.ask_to_leave().await;
    // So the release got as far as the question to the server.
    assert!(sleep.awake.load(Ordering::Acquire));
    assert_eq!(sleep.stage(), None);
    let released = server.copy().key(CopyFile::Released);
    assert!(!server.keys("sleep/").contains(&released));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_release_that_s3_already_has_is_enough() {
    let server = left(Sleep::new()).await;
    let mut away = server.vmm.sleep.away().unwrap();
    away.stage = Leaving;
    server.vmm.sleep.set_away(away.clone());
    // A later cleanup left a list, so a new release would have to wait.
    let store = server.service.store().unwrap();
    let block = server.keys("chunks/").pop().unwrap();
    store.lose_cleanup(&block).await;
    server.ask_to_leave().await;
    assert_eq!(server.vmm.sleep.stage(), Some(Removed));

    // But not that of another record.
    away.record_sha256 = "0".repeat(64);
    server.vmm.sleep.set_away(away);
    server.ask_to_leave().await;
    assert_eq!(server.vmm.sleep.stage(), Some(Leaving));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sandbox_can_wake_while_a_cleanup_holds_the_lock() {
    let server = left(Sleep::new()).await;
    let store = server.service.store().unwrap();
    let cleanup = store.acquire(true, None).await.unwrap();
    server.bring_back().await.unwrap();
    cleanup.release().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copy_that_a_lost_cleanup_may_still_damage_stays_here() {
    let server = copied(Sleep::new()).await;
    let store = server.service.store().unwrap();
    store
        .lose_cleanup(&server.keys("chunks/").pop().unwrap())
        .await;
    for _ in 0..2 {
        server.ask_to_leave().await;
        assert_eq!(server.vmm.sleep.stage(), None);
        assert_eq!(server.vmm.sleep.noted()[0].claim, None);
    }
    assert!(
        !server
            .keys("sleep/")
            .contains(&server.copy().key(CopyFile::Released))
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires MinIO and PP_BACKUP_* settings"]
async fn minio_state_backup_round_trip_brings_a_sleeping_sandbox_back() {
    let store = s3::recovery_tests::create_bucket()
        .await
        .for_account(ACCOUNT_ID);
    let mut server = Server::new(Sleep::new()).await;
    server.service = service(store.clone());
    release(&mut server.service);
    server.upload().await.unwrap();
    server.ask_to_leave().await;
    let sleep = &server.vmm.sleep;
    assert_eq!(sleep.stage(), Some(Removed));

    let other = server.twin().await;
    let mut away = sleep.away().unwrap();
    away.claim = Uuid::new_v4();
    other.vmm.sleep.set_away(away);
    let (one, two) = tokio::join!(server.bring_back(), other.bring_back());
    assert!(one.is_ok() != two.is_ok(), "{one:?} {two:?}");
    let winner = if one.is_ok() { sleep } else { &other.vmm.sleep };
    let arrived = winner.arrived();
    assert!(arrived.disk == winner.disk());
    assert!(arrived.memory.unwrap().0 == winner.memory);
}

/// Like `left`, but its files could not be removed yet.
async fn left_with_files(sleep: Arc<Sleep>) -> Server {
    sleep.keeps_files.store(true, Ordering::Release);
    let server = copied(sleep).await;
    server.ask_to_leave().await;
    let sleep = &server.vmm.sleep;
    assert_eq!(sleep.stage(), Some(Away));
    sleep.keeps_files.store(false, Ordering::Release);
    server
}

/// The server must not count such a sandbox as copied. Its own files are all there is.
#[tokio::test(flavor = "multi_thread")]
async fn a_release_says_that_the_copy_is_broken_but_not_that_it_waits() {
    for server in [
        copied(Sleep::new()).await,
        left_with_files(Sleep::new()).await,
    ] {
        let answer = async || {
            let Reply::SleepCopy(answer) = server.ask_for_copy().await else {
                panic!("no answer about the copy")
            };
            server.copy_ended().await;
            answer
        };
        // An outage is no proof.
        server.bucket.lock().unwrap().failing_lookups = true;
        server.bucket.lock().unwrap().failing_reads = usize::MAX;
        for _ in 0..2 {
            assert_eq!(answer().await, SleepCopied::Leaving);
        }
        server.bucket.lock().unwrap().failing_reads = 0;
        let (key, lost) = {
            let mut bucket = server.bucket.lock().unwrap();
            let key = bucket.objects.keys().find(|key| key.contains("chunks/"));
            let key = key.unwrap().clone();
            let lost = bucket.objects.remove(&key).unwrap();
            (key, lost)
        };
        answer().await;
        for _ in 0..2 {
            assert!(matches!(answer().await, SleepCopied::NotNow(_)));
        }
        // Another outage does not make it whole.
        server.bucket.lock().unwrap().failing_reads = usize::MAX;
        for _ in 0..2 {
            assert!(matches!(answer().await, SleepCopied::NotNow(_)));
        }
        {
            let mut bucket = server.bucket.lock().unwrap();
            bucket.failing_reads = 0;
            bucket.objects.insert(key, lost);
        }
        answer().await;
        assert_eq!(server.vmm.sleep.stage(), Some(Removed));
        assert_eq!(answer().await, SleepCopied::Done);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn files_stay_here_while_any_part_in_s3_is_missing() {
    for file in ["/record.json", "/memory/", "/state", "chunks/"] {
        let server = left_with_files(Sleep::new()).await;
        let (key, lost) = {
            let mut bucket = server.bucket.lock().unwrap();
            let key = bucket.objects.keys().find(|key| key.contains(file));
            let key = key.unwrap().clone();
            let lost = bucket.objects.remove(&key).unwrap();
            (key, lost)
        };
        for _ in 0..2 {
            server.ask_to_leave().await;
            assert_eq!(server.vmm.sleep.stage(), Some(Away), "{file}");
            assert!(server.service.status(false).1.check.degraded, "{file}");
        }
        // Another size is another file.
        let mut short = lost.clone();
        short.1.pop();
        server
            .bucket
            .lock()
            .unwrap()
            .objects
            .insert(key.clone(), short);
        server.ask_to_leave().await;
        assert_eq!(server.vmm.sleep.stage(), Some(Away), "{file}");

        server.bucket.lock().unwrap().objects.insert(key, lost);
        server.ask_to_leave().await;
        assert_eq!(server.vmm.sleep.stage(), Some(Removed), "{file}");
        server.bring_back().await.unwrap();
        assert!(server.vmm.sleep.arrived().disk == server.vmm.sleep.disk());
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a reflink XFS mount at PP_BACKUP_TEST_XFS_DIR"]
async fn a_disk_kept_for_the_next_backup_goes_with_the_files() {
    let server = left_with_files(Sleep::new()).await;
    let keep = || {
        let mut backup = crate::backup::tests::manifest();
        backup.source = server.source.clone();
        let directory = std::env::var_os("PP_BACKUP_TEST_XFS_DIR").unwrap();
        let disk = tempfile::tempfile_in(directory).unwrap();
        server.service.bases().retain(disk, backup, Instant::now());
    };
    keep();
    assert!(server.service.bases().take(server.source.id).is_some());
    keep();
    server.ask_to_leave().await;
    assert_eq!(server.vmm.sleep.stage(), Some(Removed));
    assert!(server.service.bases().take(server.source.id).is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn files_stay_here_while_s3_does_not_answer() {
    let server = left_with_files(Sleep::new()).await;
    for request in [("GET", "/record.json"), ("HEAD", "chunks/")] {
        server.bucket.lock().unwrap().deny = Some(request);
        server.ask_to_leave().await;
        assert_eq!(server.vmm.sleep.stage(), Some(Away), "{request:?}");
    }
    server.bucket.lock().unwrap().deny = None;
    server.ask_to_leave().await;
    assert_eq!(server.vmm.sleep.stage(), Some(Removed));
}

#[tokio::test(flavor = "multi_thread")]
async fn files_stay_here_while_the_sandbox_comes_back() {
    let server = left_with_files(Sleep::new()).await;
    let id = server.source.id;
    let running = Progress::Running;
    server.service.sleep_returns().insert(id, running);
    server.ask_to_leave().await;
    assert_eq!(server.vmm.sleep.stage(), Some(Away));
    // One that has failed does not count.
    let failed = || Progress::Failed(Failure::Local);
    server.service.sleep_returns().insert(id, failed());
    server.ask_to_leave().await;
    assert_eq!(server.vmm.sleep.stage(), Some(Removed));

    // The same goes for the answer that its room is free.
    for (progress, away) in [(Progress::Running, None), (failed(), Some(Removed))] {
        server.service.sleep_returns().insert(id, progress);
        assert_eq!(server.reported(), away);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_disk_that_comes_back_during_a_look_is_not_reported_as_gone() {
    let server = left(Sleep::new()).await;
    assert_eq!(server.reported(), Some(Removed));
    let sleep = Arc::clone(&server.vmm.sleep);
    sleep.returns_during_a_look.store(true, Ordering::Release);
    server.ask_to_bring_back().await;
    // The node reads that the files are gone. Before it answers, they are back.
    let (service, vmm) = (Arc::clone(&server.service), Arc::clone(&server.vmm));
    let found = tokio::task::spawn_blocking(move || service.power_inventory(&*vmm));
    assert!(found.await.unwrap().unwrap().away.is_empty());
    assert!(sleep.has_arrived());
    server.returns_ended().await;
    assert_eq!(server.reported(), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn files_stay_here_if_the_checked_record_names_a_block_that_is_gone() {
    let server = left_with_files(Sleep::new()).await;
    let record = server.copy().key(CopyFile::Record);
    let mut other: serde_json::Value = serde_json::from_slice(&server.object(&record)).unwrap();
    let chunks = other["disk"]["chunks"].as_array_mut().unwrap();
    let gone = chunks.pop().unwrap()["sha256"].as_str().unwrap().to_owned();
    server.remove(&s3::chunk_name(&gone));
    // A second read would find a valid record that does not need that block.
    let other = serde_json::to_vec(&other).unwrap();
    server.bucket.lock().unwrap().changes_after_get = Some((format!("test/{record}"), other));
    server.ask_to_leave().await;
    assert!(server.bucket.lock().unwrap().changes_after_get.is_none());
    assert_eq!(server.vmm.sleep.stage(), Some(Away));
}

#[test]
fn a_stage_survives_a_restart() {
    for stage in [Leaving, Away, Removed] {
        let text = serde_json::to_string(&stage).unwrap();
        assert_eq!(serde_json::from_str::<AwayStage>(&text).unwrap(), stage);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sandbox_that_cannot_come_back_shows_in_the_health() {
    let degraded = |server: &Server| server.service.status(false).1.check.degraded;
    // The storage lost a block of the only copy.
    let server = left(Sleep::new()).await;
    let block = server.keys("chunks/").pop().unwrap();
    let block = format!("test/{block}");
    let stored = server
        .bucket
        .lock()
        .unwrap()
        .objects
        .remove(&block)
        .unwrap();
    for failures in 1..3 {
        assert!(matches!(
            server.bring_back().await,
            Err(VmmError::SleepReturn(ReturnFailure::Damaged))
        ));
        assert!(degraded(&server));
        let check = server.service.status(false).1.check;
        assert_eq!(check.consecutive_failures, failures);
    }
    // It still sleeps, so nothing else ends the failure.
    server.ask(Request::SettleSleepCopies).await;
    server.service.record_sleep_storage(Uuid::new_v4(), Ok(()));
    assert!(degraded(&server));
    server.bucket.lock().unwrap().objects.insert(block, stored);
    server.bring_back().await.unwrap();
    assert!(!degraded(&server));

    // Another server has it, or the storage does not answer.
    let server = left(Sleep::new()).await;
    server.bucket.lock().unwrap().deny = Some(("GET", "chunks/"));
    server.bring_back().await.unwrap_err();
    assert!(degraded(&server));
}

#[tokio::test(flavor = "multi_thread")]
async fn one_sandbox_does_not_hide_the_failure_of_another() {
    let server = left_with_files(Sleep::new()).await;
    let block = server.keys("chunks/").pop().unwrap();
    server.remove(&block);
    server.ask_to_leave().await;
    let degraded = || server.service.status(false).1.check.degraded;
    assert!(degraded());
    // The copy of another one succeeds.
    let other = Uuid::new_v4();
    server.service.record_sleep_storage(other, Ok(()));
    assert!(degraded());
    server
        .service
        .record_sleep_storage(server.source.id, Ok(()));
    assert!(!degraded());

    // The other one failed and was then deleted.
    server
        .service
        .record_sleep_storage(other, Err(BackupError::Unavailable));
    assert!(degraded());
    server.ask(Request::SettleSleepCopies).await;
    assert!(!degraded());
}

#[tokio::test]
async fn downloads_share_one_limit() {
    let server = Server::new(Sleep::new()).await;
    let service = &server.service;
    let slot = || service.sleep_return_slots.try_acquire().unwrap();
    let alone = service.restore_rate.saturating_mul(RATE);
    let _first = slot();
    assert_eq!(service.return_rate(), alone);
    let second = slot();
    assert_eq!(service.return_rate(), alone / 2);
    drop(second);
    assert_eq!(service.return_rate(), alone);
}
