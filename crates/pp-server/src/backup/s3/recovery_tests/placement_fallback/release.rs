//! A release says whether the newest backup has the last state of the disk, and makes a
//! backup that is missing first.
use super::*;
use crate::runtime::RuntimeError;
use order::DiskGap;

async fn release(
    h: &Host,
    id: Uuid,
    accept_disk_gap: Option<Uuid>,
) -> Result<Released, RuntimeError> {
    let runtime = h.runtime.clone();
    tokio::task::spawn_blocking(move || {
        runtime.supersede_placement(
            &target(id, 2, "replacement"),
            &target(id, 3, "elsewhere"),
            accept_disk_gap,
            Instant::now() + Duration::from_secs(30),
        )
    })
    .await
    .unwrap()
}

/// The disk state that the owner is asked about.
async fn asked(h: &Host, id: Uuid) -> Uuid {
    match release(h, id, None).await {
        Ok(Released::NotBackedUp(refusal)) => refusal.disk_state.expect("a disk state"),
        Ok(Released::To(found)) => panic!("released with {found:?}"),
        Err(error) => panic!("{error:?}"),
    }
}

/// The snapshot of a release, and what it says about the disk.
fn receipt(released: Result<Released, RuntimeError>) -> (Uuid, order::FinalDisk) {
    match released {
        Ok(Released::To(order::FinalSnapshot::Known {
            snapshot_id,
            disk: Some(disk),
            ..
        })) => (snapshot_id, disk),
        Ok(Released::To(found)) => panic!("no snapshot with its disk: {found:?}"),
        Ok(Released::NotBackedUp(refusal)) => panic!("refused: {:?}", refusal.reason),
        Err(error) => panic!("{error:?}"),
    }
}

fn refusal(released: Result<Released, RuntimeError>) -> (DiskGap, Option<String>) {
    match released {
        Ok(Released::NotBackedUp(refusal)) => (refusal.reason, refusal.captured_at),
        Ok(Released::To(found)) => panic!("released with {found:?}"),
        Err(error) => panic!("{error:?}"),
    }
}

fn covered() -> order::FinalDisk {
    order::FinalDisk {
        covered: true,
        captured_at: None,
        reason: None,
    }
}

fn gap(reason: DiskGap, captured_at_ms: u64) -> order::FinalDisk {
    order::FinalDisk {
        covered: false,
        captured_at: at(captured_at_ms),
        reason: Some(reason),
    }
}

fn at(ms: u64) -> Option<String> {
    Some(crate::runtime::hosted::from_ms(ms).unwrap())
}

fn assert_not_released(h: &Host, id: Uuid) {
    let store = h.runtime.read_store().unwrap();
    let local = target(id, 2, "replacement");
    assert!(!store.placement_superseded(&local).unwrap());
    assert!(store.released_disk(&local).unwrap().is_none());
    assert!(h.vmm.given_up.lock().unwrap().is_none());
    assert_eq!(h.vmm.fenced.load(Ordering::SeqCst), 0);
}

/// A sandbox that fell asleep here after it started from a snapshot with an older disk.
async fn sleeper(endpoint: Option<String>) -> (S3, Host, Uuid, Manifest) {
    let store = create_bucket().await;
    let id = Uuid::new_v4();
    let initial = snapshot(&store, &placement(id, 1), 10_000, true).await;
    let h = match endpoint {
        Some(endpoint) => host(&via(&store, ACCOUNT, Some(endpoint)).await).await,
        None => host(&store).await,
    };
    let ready = place(&h, id, 2, "a", (&initial, 1), None).await.unwrap();
    assert!(matches!(ready, wire::CreateOutcome::Ready { .. }));
    h.vmm.capture_time.store(20_000, Ordering::SeqCst);
    (store, h, id, initial)
}

fn crash(h: &Host) {
    h.vmm.live.store(false, Ordering::SeqCst);
    h.vmm.crashed.store(true, Ordering::SeqCst);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local MinIO fixture"]
async fn a_sleeper_without_a_backup_is_backed_up_before_its_release() {
    let (store, h, id, initial) = sleeper(None).await;
    let (saved, disk) = receipt(release(&h, id, None).await);
    assert_ne!(saved, initial.id);
    assert_eq!(disk, covered());
    let (manifest, _) = store.read_manifest(saved, Some(id)).await.unwrap();
    assert_eq!(manifest.captured_at_ms, 20_000);
    assert_catalog_stopped(&h, id, 2);
    assert_eq!(receipt(release(&h, id, None).await), (saved, covered()));
    assert_eq!(h.vmm.captures.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local MinIO fixture"]
async fn a_release_that_cannot_back_up_changes_nothing_until_the_owner_gives_them_up() {
    let (_, h, id, initial) = sleeper(None).await;
    h.vmm.capture_fails.store(true, Ordering::SeqCst);
    for _ in 0..2 {
        assert_eq!(
            refusal(release(&h, id, None).await),
            (DiskGap::BackupFailed, at(10_000))
        );
        assert_not_released(&h, id);
    }
    assert!(h.vmm.live.load(Ordering::SeqCst));
    let seen = asked(&h, id).await;
    assert_eq!(asked(&h, id).await, seen);
    let given_up = (initial.id, gap(DiskGap::NotBackedUp, 10_000));
    assert_eq!(receipt(release(&h, id, Some(seen)).await), given_up);
    assert_catalog_stopped(&h, id, 2);
    // The receipt stays the same, whatever the next order says.
    h.vmm.capture_fails.store(false, Ordering::SeqCst);
    assert_eq!(receipt(release(&h, id, None).await), given_up);
}

/// The owner saw one state of the disk and gave up only that one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local MinIO fixture"]
async fn what_was_written_after_the_question_needs_another_answer() {
    let (_, h, id, initial) = sleeper(None).await;
    h.vmm.capture_fails.store(true, Ordering::SeqCst);
    let mut answers = vec![Uuid::new_v4(), asked(&h, id).await];
    // It slept again, and crashed in the end.
    for change in [2_000, 2_001, 0] {
        match change {
            0 => crash(&h),
            at => h.vmm.parked.store(at, Ordering::SeqCst),
        }
        for answer in &answers {
            let refused = release(&h, id, Some(*answer)).await;
            assert_eq!(refusal(refused), (DiskGap::BackupFailed, at(10_000)));
            assert_not_released(&h, id);
        }
        answers.push(asked(&h, id).await);
    }
    let last = answers.pop();
    assert_eq!(
        receipt(release(&h, id, last).await),
        (initial.id, gap(DiskGap::NotBackedUp, 10_000))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local MinIO fixture"]
async fn a_wrong_answer_takes_nothing_that_can_still_be_backed_up() {
    let (_, h, id, initial) = sleeper(None).await;
    let (saved, disk) = receipt(release(&h, id, Some(Uuid::new_v4())).await);
    assert_ne!(saved, initial.id);
    assert_eq!(disk, covered());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local MinIO fixture"]
async fn a_release_succeeds_once_the_storage_takes_the_backup() {
    let rules = Arc::new(Rules::default());
    let (_, h, id, initial) = sleeper(Some(proxy(rules.clone()).await)).await;
    rules.manifest_put.store(403, Ordering::SeqCst);
    assert_eq!(
        refusal(release(&h, id, None).await).0,
        DiskGap::BackupFailed
    );
    assert_not_released(&h, id);
    rules.manifest_put.store(0, Ordering::SeqCst);
    let (saved, disk) = receipt(release(&h, id, None).await);
    assert_ne!(saved, initial.id);
    assert_eq!(disk, covered());
    assert_eq!(h.vmm.captures.load(Ordering::SeqCst), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local MinIO fixture"]
async fn a_release_during_another_backup_is_refused_until_its_turn() {
    let (_, h, id, _) = sleeper(None).await;
    let other = h.service.transfer.clone().try_acquire_owned().unwrap();
    assert_eq!(
        refusal(release(&h, id, None).await),
        (DiskGap::InProgress, None)
    );
    assert_not_released(&h, id);
    drop(other);
    assert_eq!(receipt(release(&h, id, None).await).1, covered());
}

/// The backup has the disk of the first sleep. What was written since then is not in it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local MinIO fixture"]
async fn a_sandbox_that_woke_during_its_backup_is_not_released_with_it() {
    let (_, h, id, _) = sleeper(None).await;
    h.vmm.parks_again.store(2_000, Ordering::SeqCst);
    assert!(matches!(
        release(&h, id, None).await,
        Err(RuntimeError::Backup(BackupError::Busy))
    ));
    assert_not_released(&h, id);
    assert!(h.vmm.live.load(Ordering::SeqCst));
    h.vmm.capture_time.store(30_000, Ordering::SeqCst);
    let (saved, disk) = receipt(release(&h, id, None).await);
    assert_eq!(disk, covered());
    assert_eq!(h.vmm.captures.load(Ordering::SeqCst), 2);
    let manifest = h.service.store().unwrap().read_manifest(saved, Some(id));
    assert_eq!(manifest.await.unwrap().0.captured_at_ms, 30_000);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local MinIO fixture"]
async fn an_awake_sandbox_is_neither_backed_up_nor_released() {
    let (_, h, id, _) = sleeper(None).await;
    h.vmm.parked.store(0, Ordering::SeqCst);
    for accept in [None, Some(Uuid::new_v4())] {
        assert!(matches!(
            release(&h, id, accept).await,
            Err(RuntimeError::Driver(VmmError::PlacementAwake))
        ));
        assert_not_released(&h, id);
    }
    assert_eq!(h.vmm.captures.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local MinIO fixture"]
async fn a_sandbox_that_crashed_after_its_last_backup_is_backed_up_again() {
    let (store, h, id, initial) = sleeper(None).await;
    let before = committed_capture(&h, &initial, 15_000).await;
    h.vmm.capture_time.store(20_000, Ordering::SeqCst);
    crash(&h);
    let (saved, disk) = receipt(release(&h, id, None).await);
    assert_ne!(saved, before);
    assert_eq!(disk, covered());
    let (manifest, _) = store.read_manifest(saved, Some(id)).await.unwrap();
    assert_eq!(manifest.captured_at_ms, 20_000);
    assert_eq!(manifest.source.state, pp_api::SandboxState::Dead);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local MinIO fixture"]
async fn a_lost_disk_is_reported_and_a_lost_answer_keeps_the_report() {
    let (_, h, id, initial) = sleeper(None).await;
    let last = committed_capture(&h, &initial, 15_000).await;
    h.vmm.live.store(false, Ordering::SeqCst);
    assert_eq!(
        refusal(release(&h, id, None).await),
        (DiskGap::Crashed, at(15_000))
    );
    assert_not_released(&h, id);
    let seen = asked(&h, id).await;
    h.vmm.lose_answer.store(true, Ordering::SeqCst);
    assert!(release(&h, id, Some(seen)).await.is_err());
    for accept in [None, Some(seen), Some(Uuid::new_v4())] {
        assert_eq!(
            receipt(release(&h, id, accept).await),
            (last, gap(DiskGap::Crashed, 15_000))
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local MinIO fixture"]
async fn a_lost_answer_keeps_the_backup_of_the_first_release() {
    let (_, h, id, _) = sleeper(None).await;
    h.vmm.lose_answer.store(true, Ordering::SeqCst);
    assert!(release(&h, id, None).await.is_err());
    let first = receipt(release(&h, id, None).await);
    assert_eq!(first.1, covered());
    assert_eq!(receipt(release(&h, id, Some(Uuid::new_v4())).await), first);
    assert_eq!(h.vmm.captures.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local MinIO fixture"]
async fn a_copy_that_never_started_loses_nothing() {
    let store = create_bucket().await;
    let id = Uuid::new_v4();
    let older = snapshot(&store, &placement(id, 1), 10_000, true).await;
    let newer = snapshot(&store, &placement(id, 1), 20_000, true).await;
    let h = host(&store).await;
    let refused = place(&h, id, 2, "source", (&older, 1), None).await.unwrap();
    assert!(matches!(refused, wire::CreateOutcome::Failed { .. }));
    assert_eq!(receipt(release(&h, id, None).await), (newer.id, covered()));
}

/// The sandbox may run elsewhere by now, so this copy must not start. Its disk can still be
/// read.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local MinIO fixture"]
async fn a_release_after_a_reboot_backs_up_without_a_confirmation() {
    for crashed in [false, true] {
        let (_, h, id, initial) = sleeper(None).await;
        let (earlier, held) = (Uuid::new_v4(), target(id, 2, "replacement"));
        {
            let store = h.runtime.store().unwrap();
            store
                .require_boot_confirmation(ACCOUNT, "replacement")
                .unwrap();
            assert!(store.confirm_placement(&held, earlier).unwrap());
        }
        if crashed {
            crash(&h);
        } else {
            let runtime = h.runtime.clone();
            let other = move || runtime.capture_scoped(id, Some(ACCOUNT.into()));
            assert!(matches!(
                tokio::task::spawn_blocking(other).await.unwrap(),
                Err(RuntimeError::Driver(VmmError::BootConfirmationRequired))
            ));
        }
        let (saved, disk) = receipt(release(&h, id, None).await);
        assert_ne!(saved, initial.id);
        assert_eq!(disk, covered());
        let store = h.runtime.read_store().unwrap();
        let record = store.hosted_record(&held).unwrap().unwrap();
        assert_eq!(record.boot_id, Some(earlier));
    }
}

/// The old copy is saved late, when the sandbox already runs elsewhere and was backed up there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local MinIO fixture"]
async fn the_late_backup_of_an_old_copy_never_replaces_one_of_the_new_server() {
    let (store, h, id, initial) = sleeper(None).await;
    let current = snapshot(&store, &placement(id, 3), 15_000, true).await;
    let (late, disk) = receipt(release(&h, id, None).await);
    assert_eq!(disk, covered());
    let late = store.manifest(late, Some(id)).await.unwrap();
    assert!(late.captured_at_ms > current.captured_at_ms);

    let next = host(&store).await;
    let origin = order::Origin::Snapshot {
        snapshot_id: initial.id,
    };
    let chain = Some(vec![(3, "b", origin)]);
    let refused = place(&next, id, 4, "b", (&late, 2), chain).await.unwrap();
    assert!(
        matches!(&refused, wire::CreateOutcome::Failed { reason, .. }
            if *reason == format!("newer_snapshot:{}", current.id)),
        "{refused:?}"
    );
    let next = host(&store).await;
    let ready = place(&next, id, 4, "b", (&current, 3), None).await.unwrap();
    assert!(
        matches!(ready, wire::CreateOutcome::Ready { .. }),
        "{ready:?}"
    );
}

/// The server saw it running, so it did not ask about the disk.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local MinIO fixture"]
async fn a_sandbox_that_crashes_during_its_release_is_not_given_up_unasked() {
    let (_, h, id, _) = sleeper(None).await;
    h.vmm.parked.store(0, Ordering::SeqCst);
    h.vmm.crashes_before_fence.store(true, Ordering::SeqCst);
    let first = release(&h, id, None).await;
    assert!(first.is_err(), "the disk was not saved");
    assert_not_released(&h, id);
    let (saved, disk) = receipt(release(&h, id, None).await);
    assert_eq!(disk, covered());
    assert_eq!(h.vmm.captures.load(Ordering::SeqCst), 1);
    assert!(!saved.is_nil());
}

/// The backup that it started from was made after an earlier copy stopped.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local MinIO fixture"]
async fn the_last_backup_of_an_earlier_copy_does_not_cover_this_one() {
    let store = create_bucket().await;
    let id = Uuid::new_v4();
    let mut stopped = snapshot(&store, &placement(id, 1), 10_000, true).await;
    stopped.id = Uuid::new_v4();
    stopped.captured_at_ms = 11_000;
    stopped.source.state = pp_api::SandboxState::Dead;
    let mut guard = store.transfer().await.unwrap();
    guard
        .commit(&stopped, placement(id, 1).generation)
        .await
        .unwrap();
    guard.release().await.unwrap();
    let h = host(&store).await;
    let ready = place(&h, id, 2, "a", (&stopped, 1), None).await.unwrap();
    assert!(matches!(ready, wire::CreateOutcome::Ready { .. }));
    // It ran, and then its disk was lost.
    h.vmm.live.store(false, Ordering::SeqCst);
    assert_eq!(
        refusal(release(&h, id, None).await),
        (DiskGap::Crashed, at(11_000))
    );
    assert_not_released(&h, id);
}
