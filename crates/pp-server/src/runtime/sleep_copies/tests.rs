use super::*;
use crate::{
    backup::Policy,
    node::lifecycle_tests::{IdleTestRuntime, create_idle_hosted_attempt, idle_enrollment},
};
use std::sync::{Arc, atomic::Ordering};

const MINUTE: Duration = Duration::from_secs(60);

fn policy(sleep_copies: bool) -> Policy {
    Policy {
        hosted: true,
        sleep_copies,
        ..Policy::default()
    }
}

async fn tick(fixture: &IdleTestRuntime) {
    let runtime = Arc::clone(&fixture.state.runtime);
    tokio::task::spawn_blocking(move || runtime.tick_sleep_copies())
        .await
        .unwrap()
        .unwrap();
}

/// Lets `time` pass for everything that the schedule remembers.
fn pass(fixture: &IdleTestRuntime, time: Duration) {
    let mut copies = fixture.state.runtime.sleep_copies();
    copies.settle_at = copies.settle_at.map(|at| at - time);
    for sleeper in copies.sleepers.values_mut() {
        sleeper.next -= time;
        if let Some(trouble) = &mut sleeper.trouble {
            trouble.since -= time;
        }
    }
}

fn asked(fixture: &IdleTestRuntime) -> Vec<(Uuid, u64)> {
    let mut copies = fixture.control.copies.lock().unwrap();
    copies
        .drain(..)
        .map(|copy| (copy.sandbox.id, copy.parked_at_ms))
        .collect()
}

fn answer(fixture: &IdleTestRuntime, answers: impl IntoIterator<Item = SleepCopied>) {
    let answers = answers.into_iter().map(Reply::SleepCopy);
    fixture.control.copy_answers.lock().unwrap().extend(answers);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sandboxes_are_copied_one_by_one_once_they_slept_for_a_while() {
    let fixture = IdleTestRuntime::new(Some(policy(true)), false).await;
    let mut ids = Vec::new();
    for name in ["a", "b", "awake"] {
        ids.push(
            create_idle_hosted_attempt(&fixture, name.into())
                .await
                .sandbox_id,
        );
    }
    let now = now_ms().unwrap();
    let long = now - 10 * 60_000;
    fixture
        .control
        .parked
        .lock()
        .unwrap()
        .extend([(ids[0], now - 60_000), (ids[1], long)]);
    answer(&fixture, [SleepCopied::Started]);
    tick(&fixture).await;
    assert_eq!(asked(&fixture), [(ids[1], long)]);
    assert_eq!(fixture.control.settled.load(Ordering::Acquire), 1);

    // The other one has slept for a minute. It is its turn after four more.
    pass(&fixture, MINUTE);
    answer(&fixture, [SleepCopied::Done]);
    tick(&fixture).await;
    assert_eq!(asked(&fixture), [(ids[1], long)]);
    assert_eq!(fixture.control.settled.load(Ordering::Acquire), 2);
    tick(&fixture).await;
    assert_eq!(asked(&fixture), []);
    assert_eq!(fixture.control.settled.load(Ordering::Acquire), 2);
    pass(&fixture, 4 * MINUTE);
    answer(&fixture, [SleepCopied::Done]);
    tick(&fixture).await;
    assert_eq!(asked(&fixture), [(ids[0], now - 60_000)]);

    // It woke, and its next sleep is a new one.
    fixture.control.parked.lock().unwrap().remove(&ids[1]);
    tick(&fixture).await;
    fixture
        .control
        .parked
        .lock()
        .unwrap()
        .insert(ids[1], long + 1);
    answer(&fixture, [SleepCopied::Started]);
    tick(&fixture).await;
    assert_eq!(asked(&fixture), [(ids[1], long + 1)]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_busy_server_is_asked_again_and_a_restore_goes_first() {
    let fixture = IdleTestRuntime::new(Some(policy(true)), false).await;
    let id = create_idle_hosted_attempt(&fixture, "a".into())
        .await
        .sandbox_id;
    fixture.control.parked.lock().unwrap().insert(id, 1);
    for _ in 0..3 {
        let busy = Reply::Error(BackupError::Busy);
        fixture.control.copy_answers.lock().unwrap().push_back(busy);
        tick(&fixture).await;
        assert_eq!(asked(&fixture), [(id, 1)]);
    }
    fixture.state.runtime.let_restore_go_first(MINUTE).unwrap();
    tick(&fixture).await;
    assert_eq!(asked(&fixture), []);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_is_copied_while_the_switch_is_off() {
    let no_bucket = Policy {
        hosted: false,
        ..policy(true)
    };
    // Copies from before are still finished.
    for (policy, settled) in [(policy(false), 1), (no_bucket, 0)] {
        let fixture = IdleTestRuntime::new(Some(policy), false).await;
        let id = create_idle_hosted_attempt(&fixture, "a".into())
            .await
            .sandbox_id;
        fixture.control.parked.lock().unwrap().insert(id, 1);
        for _ in 0..2 {
            tick(&fixture).await;
        }
        assert_eq!(asked(&fixture), []);
        assert_eq!(fixture.control.settled.load(Ordering::Acquire), settled);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sandbox_in_the_storage_still_wakes_after_the_switch_was_turned_off() {
    let (fixture, id) = sleeper().await;
    let whole = disk_mib(&fixture);
    leave(&fixture, id);
    answer(&fixture, [SleepCopied::Done]);
    tick(&fixture).await;
    let _ = asked(&fixture);
    let runtime = &fixture.state.runtime;
    *fixture.control.backup_policy.lock().unwrap() = Some(policy(false));
    runtime.update_backup_policy(Some(policy(false)));
    pass(&fixture, LAST_RETRY);
    tick(&fixture).await;
    assert_eq!(asked(&fixture), []);
    assert_eq!(disk_mib(&fixture), 0);
    wake(&fixture, id).await.unwrap();
    assert_eq!(disk_mib(&fixture), whole);

    // Whatever was noted, a sandbox that runs counts.
    runtime.store().unwrap().set_disk_in_storage(id).unwrap();
    assert_eq!(disk_mib(&fixture), 0);
    tick(&fixture).await;
    assert_eq!(disk_mib(&fixture), whole);
}

/// The switch was turned off while it left.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sandbox_that_began_to_leave_leaves_without_the_switch_too() {
    let (fixture, id) = sleeper().await;
    let whole = disk_mib(&fixture);
    *fixture.control.backup_policy.lock().unwrap() = Some(policy(false));
    let runtime = &fixture.state.runtime;
    runtime.update_backup_policy(Some(policy(false)));
    tick(&fixture).await;
    assert_eq!(asked(&fixture), []);
    for stage in [AwayStage::Leaving, AwayStage::Away] {
        fixture.control.away.lock().unwrap().insert(id, stage);
        answer(&fixture, [SleepCopied::Started]);
        tick(&fixture).await;
        assert_eq!(asked(&fixture), [(id, 1)], "{stage:?}");
        assert_eq!(disk_mib(&fixture), whole);
        pass(&fixture, LAST_RETRY);
    }
    leave(&fixture, id);
    tick(&fixture).await;
    assert_eq!(asked(&fixture), []);
    assert_eq!(disk_mib(&fixture), 0);
}

/// A server with one sandbox that has slept for long.
async fn sleeper() -> (IdleTestRuntime, Uuid) {
    let fixture = IdleTestRuntime::new(Some(policy(true)), false).await;
    let id = create_idle_hosted_attempt(&fixture, "a".into())
        .await
        .sandbox_id;
    sleep(&fixture, id).await;
    (fixture, id)
}

async fn sleep(fixture: &IdleTestRuntime, id: Uuid) {
    let runtime = Arc::clone(&fixture.state.runtime);
    let slept = tokio::task::spawn_blocking(move || runtime.sleep(id, true));
    slept.await.unwrap().unwrap();
    // Since long ago.
    *fixture.control.parked.lock().unwrap().get_mut(&id).unwrap() = 1;
}

/// The node removed the files of this sleep.
fn leave(fixture: &IdleTestRuntime, id: Uuid) {
    let mut away = fixture.control.away.lock().unwrap();
    away.insert(id, AwayStage::Removed);
}

fn limit_disk(fixture: &IdleTestRuntime, disk_mib: u64) {
    let enrollment = crate::HostedEnrollment {
        retained_disk_limit_mib: u32::try_from(disk_mib).unwrap().try_into().unwrap(),
        ..idle_enrollment(&fixture.profile_id)
    };
    fixture.state.runtime.pin_hosted(&enrollment).unwrap();
}

fn disk_mib(fixture: &IdleTestRuntime) -> u64 {
    let store = fixture.state.runtime.read_store().unwrap();
    let usage = store.hosted_capacity_usage("acct", "host", "node", &fixture.profile_id);
    usage.unwrap().disk_mib
}

async fn wake(fixture: &IdleTestRuntime, id: Uuid) -> Result<(), RuntimeError> {
    let runtime = Arc::clone(&fixture.state.runtime);
    let woke = tokio::task::spawn_blocking(move || runtime.wake_for_request(id, 1));
    woke.await.unwrap().map(drop)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sandbox_in_the_storage_is_counted_again_before_it_wakes() {
    let (fixture, id) = sleeper().await;
    let whole = disk_mib(&fixture);
    assert!(whole > 0);
    for copied in [
        SleepCopied::Started,
        SleepCopied::Done,
        SleepCopied::NotNow("no".into()),
    ] {
        answer(&fixture, [copied]);
        tick(&fixture).await;
        assert_eq!(disk_mib(&fixture), whole);
        pass(&fixture, LAST_RETRY);
    }
    leave(&fixture, id);
    answer(&fixture, [SleepCopied::Done]);
    tick(&fixture).await;
    assert_eq!(disk_mib(&fixture), 0);

    // Another sandbox has taken the room.
    limit_disk(&fixture, whole - 1);
    let refused = wake(&fixture, id).await;
    assert!(matches!(refused, Err(RuntimeError::WakeCapacity)));
    // The server was not even asked.
    assert!(fixture.control.parked.lock().unwrap().contains_key(&id));
    assert_eq!(disk_mib(&fixture), 0);

    limit_disk(&fixture, whole);
    wake(&fixture, id).await.unwrap();
    assert_eq!(disk_mib(&fixture), whole);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wake_order_counts_the_disk_again_too() {
    let (fixture, id) = sleeper().await;
    let whole = disk_mib(&fixture);
    leave(&fixture, id);
    answer(&fixture, [SleepCopied::Done]);
    tick(&fixture).await;
    assert_eq!(disk_mib(&fixture), 0);
    let runtime = Arc::clone(&fixture.state.runtime);
    let woke = tokio::task::spawn_blocking(move || {
        let target = runtime.read_store().unwrap().hosted_target(id).unwrap();
        runtime.wake_hosted(&target.unwrap(), false).map(drop)
    });
    woke.await.unwrap().unwrap();
    assert_eq!(disk_mib(&fixture), whole);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wake_that_fails_keeps_the_room_until_the_server_says_otherwise() {
    let (fixture, id) = sleeper().await;
    let whole = disk_mib(&fixture);
    leave(&fixture, id);
    answer(&fixture, [SleepCopied::Done]);
    tick(&fixture).await;
    fixture.control.full.store(true, Ordering::Release);
    assert!(wake(&fixture, id).await.is_err());
    // The download could still be running.
    assert_eq!(disk_mib(&fixture), whole);
    tick(&fixture).await;
    assert_eq!(disk_mib(&fixture), 0);
}

/// Two sandboxes in the storage, and room for one of them. No copies are made any more.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wake_that_failed_does_not_keep_another_sandbox_asleep() {
    let fixture = IdleTestRuntime::new(Some(policy(false)), false).await;
    let mut ids = Vec::new();
    for name in ["a", "b"] {
        let created = create_idle_hosted_attempt(&fixture, name.into()).await;
        sleep(&fixture, created.sandbox_id).await;
        leave(&fixture, created.sandbox_id);
        ids.push(created.sandbox_id);
    }
    let whole = disk_mib(&fixture) / 2;
    // Nothing was written down before, as after a restart at the wrong moment.
    tick(&fixture).await;
    assert_eq!(disk_mib(&fixture), 0);
    limit_disk(&fixture, whole);
    let not_back = &fixture.control.not_back;
    *not_back.lock().unwrap() = Some(pp_vmm::ReturnFailure::StorageUnavailable);
    assert!(wake(&fixture, ids[0]).await.is_err());
    *not_back.lock().unwrap() = None;
    let refused = wake(&fixture, ids[1]).await;
    assert!(matches!(refused, Err(RuntimeError::WakeCapacity)));
    tick(&fixture).await;
    wake(&fixture, ids[1]).await.unwrap();
    assert_eq!(disk_mib(&fixture), whole);
    assert_eq!(asked(&fixture), []);
}

/// The download goes on after the wake that began it was answered.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_disk_that_came_back_without_a_wake_counts() {
    let (fixture, id) = sleeper().await;
    let whole = disk_mib(&fixture);
    leave(&fixture, id);
    answer(&fixture, [SleepCopied::Done]);
    tick(&fixture).await;
    assert_eq!(disk_mib(&fixture), 0);
    fixture.control.away.lock().unwrap().remove(&id);
    tick(&fixture).await;
    assert_eq!(disk_mib(&fixture), whole);
    // Only files that are gone make room.
    for stage in [AwayStage::Leaving, AwayStage::Away] {
        fixture.control.away.lock().unwrap().insert(id, stage);
        tick(&fixture).await;
        assert_eq!(disk_mib(&fixture), whole);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_answer_from_before_a_wake_frees_nothing() {
    let (fixture, id) = sleeper().await;
    let whole = disk_mib(&fixture);
    let runtime = Arc::clone(&fixture.state.runtime);
    // It was true when the server decided on it.
    let (woke, wakes) = std::sync::mpsc::channel();
    *fixture.control.before_inventory.lock().unwrap() = Some(Box::new(move || {
        woke.send(runtime.wake_for_request(id, 1).is_ok()).unwrap();
    }));
    leave(&fixture, id);
    answer(&fixture, [SleepCopied::Done]);
    tick(&fixture).await;
    assert!(wakes.recv().unwrap());
    assert!(!fixture.control.parked.lock().unwrap().contains_key(&id));
    assert_eq!(disk_mib(&fixture), whole);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_disk_counts_while_its_sandbox_wakes() {
    let (fixture, id) = sleeper().await;
    let whole = disk_mib(&fixture);
    let runtime = &fixture.state.runtime;
    leave(&fixture, id);
    answer(&fixture, [SleepCopied::Done]);
    tick(&fixture).await;
    assert_eq!(disk_mib(&fixture), 0);
    let wakes = [(); 2].map(|()| runtime.take_storage_room(id).unwrap());
    for waking in wakes {
        tick(&fixture).await;
        assert_eq!(disk_mib(&fixture), whole);
        drop(waking);
    }
    tick(&fixture).await;
    assert_eq!(disk_mib(&fixture), 0);
    assert!(runtime.storage_room().waking.is_empty());
    assert!(runtime.storage_room().woken.is_empty());
}

#[test]
fn the_longest_asleep_goes_first_and_failures_wait_longer_each_time() {
    let now = Instant::now();
    let sleeper = |parked_at_ms, next| Sleeper {
        parked_at_ms,
        ..Sleeper::new(next)
    };
    let id = Uuid::from_u128;
    let sleepers = HashMap::from([
        (id(1), sleeper(Some(30), now)),
        (id(2), sleeper(Some(10), now)),
        (id(3), sleeper(Some(1), now + MINUTE)),
        (id(4), sleeper(None, now)),
    ]);
    assert_eq!(due(&sleepers, now), [(id(2), 10), (id(1), 30)]);

    let mut failing = sleeper(Some(1), now);
    let mut last = Duration::ZERO;
    for _ in 0..20 {
        failing.answered(id(1), SleepCopied::Started, now);
        let pause = failing.next - now;
        assert!(pause >= last && pause <= LAST_RETRY);
        last = pause;
    }
    assert_eq!(last, LAST_RETRY);
    failing.answered(id(1), SleepCopied::Done, now);
    assert_eq!(failing.next - now, CHECK_AGAIN);
    assert_eq!(failing.tries, 0);
}

/// The warnings of this thread, with the sandbox and the reason.
#[derive(Clone, Default)]
struct Warnings(Arc<std::sync::Mutex<Vec<String>>>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Warnings {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        struct Fields(String);
        impl tracing::field::Visit for Fields {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.0 += &format!("{field}={value:?} ");
            }
        }
        if *event.metadata().level() == tracing::Level::WARN {
            let mut fields = Fields(String::new());
            event.record(&mut fields);
            self.0.lock().unwrap().push(fields.0);
        }
    }
}

fn warned(look: impl FnOnce()) -> Vec<String> {
    use tracing_subscriber::layer::SubscriberExt;
    let warnings = Warnings::default();
    let subscriber = tracing_subscriber::registry().with(warnings.clone());
    tracing::subscriber::with_default(subscriber, look);
    std::mem::take(&mut *warnings.0.lock().unwrap())
}

/// A cleanup can hold up the release for long, but nothing would be lost with this server.
#[test]
fn a_finished_copy_is_no_trouble_while_its_sandbox_waits_to_leave() {
    let id = Uuid::from_u128(7);
    let start = Instant::now();
    let mut sleeper = Sleeper::new(start);
    sleeper.sleeps_since(1);
    sleeper.answered(id, SleepCopied::NotNow("busy".into()), start);
    let warnings = warned(|| {
        for minutes in 0..40 {
            sleeper.answered(id, SleepCopied::Leaving, start + minutes * MINUTE);
        }
    });
    assert!(warnings.is_empty(), "{warnings:?}");
    assert!(sleeper.trouble.is_none() && sleeper.tries > 1);
}

#[test]
fn the_log_says_once_why_a_sleeping_sandbox_is_not_copied() {
    let id = Uuid::from_u128(7);
    let not_now = || SleepCopied::NotNow("the disk is on fire".into());
    for (answer, reason) in [
        (not_now as fn() -> SleepCopied, "the disk is on fire"),
        (|| SleepCopied::Started, "never finished"),
    ] {
        let start = Instant::now();
        let mut sleeper = Sleeper::new(start);
        sleeper.sleeps_since(1);
        // The first copy that is begun is no trouble yet.
        sleeper.answered(id, answer(), start);
        sleeper.answered(id, answer(), start);
        let early = warned(|| sleeper.answered(id, answer(), start + WARN_AFTER - MINUTE));
        assert!(early.is_empty(), "{early:?}");
        let late = warned(|| {
            for minutes in 0..3 {
                sleeper.answered(id, answer(), start + WARN_AFTER + minutes * MINUTE);
            }
        });
        assert_eq!(late.len(), 1, "{late:?}");
        assert!(late[0].contains(&id.to_string()) && late[0].contains(reason));

        // Another sleep has its own 15 minutes, and a copy ends the trouble.
        let later = start + 2 * WARN_AFTER;
        sleeper.sleeps_since(2);
        assert!(sleeper.trouble.is_none() && !sleeper.started);
        sleeper.answered(id, answer(), later);
        sleeper.answered(id, answer(), later);
        sleeper.answered(id, SleepCopied::Done, later);
        assert!(sleeper.trouble.is_none());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backup_health_counts_sandboxes_that_are_not_copied() {
    let (fixture, id) = sleeper().await;
    let count = || {
        let health = fixture.state.runtime.recovery_health();
        health.backup.unwrap().sleepers_not_copied
    };
    let maintain = || {
        let runtime = Arc::clone(&fixture.state.runtime);
        tokio::task::spawn_blocking(move || runtime.maintain(false))
    };
    maintain().await.unwrap().unwrap();
    for minutes in [0, 14] {
        pass(&fixture, minutes * MINUTE);
        answer(&fixture, [SleepCopied::NotNow("no".into())]);
        tick(&fixture).await;
        assert_eq!(asked(&fixture).len(), 1);
        assert_eq!(count(), 0);
    }
    pass(&fixture, 2 * MINUTE);
    answer(&fixture, [SleepCopied::NotNow("no".into())]);
    tick(&fixture).await;
    assert_eq!(asked(&fixture), [(id, 1)]);
    assert_eq!(count(), 1);
    wake(&fixture, id).await.unwrap();
    tick(&fixture).await;
    assert_eq!(count(), 0);
}
