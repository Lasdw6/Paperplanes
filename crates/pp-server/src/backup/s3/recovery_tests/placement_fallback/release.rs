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
            None,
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
    // Every sandbox that can sleep has one, and its backups are recorded there.
    let policy = pp_profile::SleepPolicy {
        enabled: true,
        idle_seconds: NonZeroU32::MIN,
        allow_background: false,
        allow_connections: false,
        max_sleep_seconds: NonZeroU32::new(3_600).unwrap(),
    };
    assert!(
        h.runtime
            .store()
            .unwrap()
            .set_profile_sleep_policy(&h.profile, policy)
            .unwrap()
    );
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

/// The order for generation 3 never left, because this server came back first.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local MinIO fixture"]
async fn a_release_can_skip_a_generation_that_was_never_sent() {
    for never_sent_to in ["elsewhere", "next"] {
        let (store, h, id, initial) = sleeper(None).await;
        let (runtime, unused) = (h.runtime.clone(), target(id, 3, "replacement"));
        let released = tokio::task::spawn_blocking(move || {
            let deadline = Instant::now() + Duration::from_secs(20);
            runtime.supersede_placement(&unused, &target(id, 4, "next"), None, deadline, None)
        })
        .await
        .unwrap();
        let (saved, disk) = receipt(released);
        assert_eq!(disk, covered());
        assert_ne!(saved, initial.id);

        let next = host_named(&store, "next").await;
        let saved = store.manifest(saved, Some(id)).await.unwrap();
        let origin = order::Origin::Snapshot {
            snapshot_id: initial.id,
        };
        let chain = Some(vec![(3, never_sent_to, origin)]);
        let ready = place(&next, id, 4, never_sent_to, (&saved, 2), chain)
            .await
            .unwrap();
        assert!(
            matches!(ready, wire::CreateOutcome::Ready { .. }),
            "{ready:?}"
        );
    }
}

/// Only an operator can repair it, and nobody can accept a gap meanwhile.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local MinIO fixture"]
async fn a_disk_that_was_set_aside_is_unknown_also_if_the_sandbox_counts_as_dead() {
    for dead in [false, true] {
        let (_, h, id, _) = sleeper(None).await;
        h.vmm.live.store(false, Ordering::SeqCst);
        h.vmm.quarantined.store(true, Ordering::SeqCst);
        if dead {
            h.runtime.mark_sandbox_dead(id).unwrap();
        }
        match release(&h, id, None).await {
            Ok(Released::NotBackedUp(refusal)) => {
                assert_eq!(refusal.reason, DiskGap::Unknown);
                assert_eq!(refusal.disk_state, None);
            }
            Ok(Released::To(found)) => panic!("released with {found:?}"),
            Err(error) => panic!("{error:?}"),
        }
        assert_eq!(h.vmm.captures.load(Ordering::SeqCst), 0);
        assert_not_released(&h, id);
    }
}

/// Starts generation 3 from the disk that is still here. The server is full.
async fn start_again(h: &Host, id: Uuid) -> wire::CreateOutcome {
    let now = crate::runtime::now_ms().unwrap();
    let ts = crate::runtime::hosted::from_ms;
    let claims = order::Claims {
        iss: "x".into(),
        aud: order::AUDIENCE.into(),
        iat: now / 1000,
        exp: now / 1000 + 100,
        target: target(id, 3, "replacement"),
        boot_id: crate::machine_boot_id().unwrap(),
        order: order::Place {
            operation_id: "again".into(),
            profile_id: h.profile.clone(),
            profile_revision: "rev-1".into(),
            source: order::Source::RetainedDisk,
            predecessor: target(id, 2, "replacement"),
            fence: order::Fence::LocalRetainedDisk,
            fallback: None,
            revision_floor: 10,
            lease_expires_at: ts(h.lease_base + 170_000).unwrap(),
            lease_maximum_at: ts(h.lease_base + 190_000).unwrap(),
            metadata: BTreeMap::new(),
            binding: None,
        },
    };
    let (runtime, enrollment) = (h.runtime.clone(), h.enrollment.clone());
    tokio::task::spawn_blocking(move || {
        let budget = wire::Budget {
            deadline_ms: now + 20_000,
            remaining_ms: 20_000,
        };
        let deadline = Instant::now() + Duration::from_secs(20);
        runtime.place(&enrollment, claims, budget, deadline, None)
    })
    .await
    .unwrap()
    .unwrap()
}

async fn release_third(h: &Host, id: Uuid, accept: Option<Uuid>) -> Result<Released, RuntimeError> {
    let runtime = h.runtime.clone();
    tokio::task::spawn_blocking(move || {
        runtime.supersede_placement(
            &target(id, 3, "replacement"),
            &target(id, 4, "elsewhere"),
            accept,
            Instant::now() + Duration::from_secs(20),
            None,
        )
    })
    .await
    .unwrap()
}

/// The server has room now, so the same order as before starts it.
async fn starts_after_all(h: &Host, id: Uuid) {
    h.vmm.crashed.store(false, Ordering::SeqCst);
    h.vmm.has_room.store(true, Ordering::SeqCst);
    let ready = start_again(h, id).await;
    assert!(
        matches!(ready, wire::CreateOutcome::Ready { .. }),
        "{ready:?}"
    );
}

/// Commits a backup of a copy that had stopped.
async fn stopped_backup(store: &S3, like: &Manifest, generation: u64, at: u64) -> Manifest {
    let mut stopped = like.clone();
    stopped.id = Uuid::new_v4();
    stopped.captured_at_ms = at;
    stopped.source.state = pp_api::SandboxState::Dead;
    let generation = NonZeroU64::new(generation).unwrap();
    let mut guard = store.transfer().await.unwrap();
    guard.commit(&stopped, generation).await.unwrap();
    guard.release().await.unwrap();
    stopped
}

/// The owner gave up what was missing before the sandbox ran, and not what it wrote then.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local MinIO fixture"]
async fn an_approval_for_an_unfinished_start_does_not_count_once_it_ran() {
    let (_, h, id, _) = sleeper(None).await;
    crash(&h);
    h.runtime.mark_sandbox_dead(id).unwrap();
    let pending = start_again(&h, id).await;
    assert!(matches!(pending, wire::CreateOutcome::Pending { .. }));
    h.vmm.capture_fails.store(true, Ordering::SeqCst);
    let Ok(Released::NotBackedUp(before)) = release_third(&h, id, None).await else {
        panic!("no refusal")
    };
    starts_after_all(&h, id).await;
    crash(&h);
    let Ok(Released::NotBackedUp(after)) = release_third(&h, id, before.disk_state).await else {
        panic!("released without asking about what it wrote")
    };
    assert_eq!(after.reason, DiskGap::BackupFailed);
    assert_ne!(after.disk_state.unwrap(), before.disk_state.unwrap());
}

/// It was made for a release, while the start had no answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local MinIO fixture"]
async fn a_backup_from_before_the_start_does_not_cover_what_was_written_since() {
    let (store, h, id, initial) = sleeper(None).await;
    crash(&h);
    h.runtime.mark_sandbox_dead(id).unwrap();
    let pending = start_again(&h, id).await;
    assert!(matches!(pending, wire::CreateOutcome::Pending { .. }));
    stopped_backup(&store, &initial, 3, 30_000).await;
    starts_after_all(&h, id).await;
    // It ran, and then its disk was lost.
    h.vmm.live.store(false, Ordering::SeqCst);
    assert_eq!(
        refusal(release_third(&h, id, None).await),
        (DiskGap::Crashed, at(30_000))
    );
}

/// The node only says that the sandbox has a backup of its stop, and not of which copy.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local MinIO fixture"]
async fn the_cleanup_does_not_take_the_last_backup_of_an_earlier_copy_for_this_one() {
    let (_, h, id, initial) = sleeper(None).await;
    crash(&h);
    h.runtime.mark_sandbox_dead(id).unwrap();
    let mut stopped = initial.clone();
    stopped.source.state = pp_api::SandboxState::Dead;
    let earlier = committed_capture(&h, &stopped, 25_000).await;
    starts_after_all(&h, id).await;
    crash(&h);
    h.runtime.mark_sandbox_dead(id).unwrap();
    let third = target(id, 3, "replacement");
    h.runtime
        .store()
        .unwrap()
        .set_hosted_final_capture(&third, None)
        .unwrap();
    let now = crate::runtime::now_ms().unwrap();
    h.vmm.capture_time.store(now + 1_000, Ordering::SeqCst);
    let runtime = h.runtime.clone();
    tokio::task::spawn_blocking(move || runtime.release_finished_hosted_disks())
        .await
        .unwrap()
        .unwrap();
    let noted = h.runtime.read_store().unwrap().hosted_disk(&third).unwrap();
    assert!(
        matches!(noted, pp_store::HostedDisk::Capture(Some(new)) if new != earlier),
        "{noted:?}"
    );
    let (saved, disk) = receipt(release_third(&h, id, None).await);
    assert_ne!(saved, earlier);
    assert_eq!(disk, covered());
}

/// The backup is there. Only the answer takes longer than a look at the node may.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local MinIO fixture"]
async fn a_slow_storage_is_not_a_failed_backup() {
    let rules = Arc::new(Rules::default());
    let (_, h, id, _) = sleeper(Some(proxy(rules.clone()).await)).await;
    rules.get_delay_ms.store(3_500, Ordering::SeqCst);
    if let Ok(Released::NotBackedUp(refusal)) = release(&h, id, None).await {
        assert_eq!(refusal.reason, DiskGap::InProgress);
    }
}

/// The time of an order is only enough for one answer. Each new order would end the same way.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local MinIO fixture"]
async fn a_saved_backup_is_looked_up_only_once() {
    let rules = Arc::new(Rules::default());
    let (_, h, id, _) = sleeper(Some(proxy(rules.clone()).await)).await;
    // Longer than an order waits, so the first one only leaves its backup in the storage.
    rules.get_delay_ms.store(5_500, Ordering::SeqCst);
    refusal(release(&h, id, None).await);
    let pending = |job: &pp_api::StateSnapshot| job.status == pp_api::BackupStatus::Pending;
    tokio::time::timeout(Duration::from_secs(20), async {
        while h.service.jobs().iter().any(pending) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the backup ends");
    // The lookups of the first order still run until they get their answer.
    tokio::time::sleep(Duration::from_secs(6)).await;
    rules.get_delay_ms.store(3_500, Ordering::SeqCst);
    assert_eq!(receipt(release(&h, id, None).await).1, covered());
}

/// Its new start here has no answer yet, and the disk was not backed up.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local MinIO fixture"]
async fn an_unfinished_start_from_the_kept_disk_can_be_released() {
    for storage_works in [true, false] {
        let (_, h, id, initial) = sleeper(None).await;
        crash(&h);
        h.runtime.mark_sandbox_dead(id).unwrap();
        let pending = start_again(&h, id).await;
        assert!(
            matches!(pending, wire::CreateOutcome::Pending { .. }),
            "{pending:?}"
        );
        h.vmm.capture_fails.store(!storage_works, Ordering::SeqCst);
        let released = release_third(&h, id, None).await;
        if storage_works {
            let (saved, disk) = receipt(released);
            assert_ne!(saved, initial.id);
            assert_eq!(disk, covered());
            continue;
        }
        let Ok(Released::NotBackedUp(refusal)) = released else {
            panic!("no refusal")
        };
        assert_eq!(refusal.reason, DiskGap::BackupFailed);
        let (saved, disk) = receipt(release_third(&h, id, refusal.disk_state).await);
        assert_eq!(
            (saved, disk),
            (initial.id, gap(DiskGap::NotBackedUp, 10_000))
        );
    }
}

/// A server that restarted stops a copy that it cannot keep, before anybody releases it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local MinIO fixture"]
async fn a_copy_that_was_only_stopped_is_backed_up_before_its_release() {
    let (_, h, id, initial) = sleeper(None).await;
    h.vmm.retire_placement_through(id, 2, None).unwrap();
    h.vmm.crashed.store(true, Ordering::SeqCst);
    let (saved, disk) = receipt(release(&h, id, None).await);
    assert_ne!(saved, initial.id);
    assert_eq!(disk, covered());
}

/// There is only one place for uploads, and scheduled backups want it too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local MinIO fixture"]
async fn a_release_waits_for_its_turn_to_back_up() {
    for crashed in [false, true] {
        let (_, h, id, _) = sleeper(None).await;
        if crashed {
            crash(&h);
        }
        let other = h.service.transfer.clone().try_acquire_owned().unwrap();
        assert!(!h.runtime.restores_go_first());
        let end = async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            assert!(h.runtime.restores_go_first());
            drop(other);
        };
        let (released, ()) = tokio::join!(release(&h, id, None), end);
        assert_eq!(receipt(released).1, covered());
    }
}

/// Otherwise nobody learns that the storage does not work.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local MinIO fixture"]
async fn a_storage_that_hangs_again_after_a_failure_is_reported_as_failed() {
    const HANGS: usize = 3;
    for crashed in [false, true] {
        let rules = Arc::new(Rules::default());
        let (_, h, id, _) = sleeper(Some(proxy(rules.clone()).await)).await;
        if crashed {
            crash(&h);
        }
        rules.manifest_put.store(HANGS, Ordering::SeqCst);
        let first = refusal(release(&h, id, None).await).0;
        assert_eq!(first, DiskGap::InProgress);
        rules.manifest_put.store(403, Ordering::SeqCst);
        let failed = |job: &pp_api::StateSnapshot| job.status == pp_api::BackupStatus::Failed;
        tokio::time::timeout(Duration::from_secs(20), async {
            while !h.service.jobs().iter().all(failed) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("the first backup ends");
        rules.manifest_put.store(HANGS, Ordering::SeqCst);
        for _ in 0..2 {
            let again = refusal(release(&h, id, None).await).0;
            assert_eq!(again, DiskGap::BackupFailed);
        }
        rules.manifest_put.store(0, Ordering::SeqCst);
        // The upload that hung still needs to end.
        let started = Instant::now();
        let released = loop {
            let released = release(&h, id, None).await;
            if !matches!(released, Ok(Released::NotBackedUp(_)))
                || started.elapsed() > Duration::from_secs(60)
            {
                break released;
            }
        };
        assert_eq!(receipt(released).1, covered());
    }
}
