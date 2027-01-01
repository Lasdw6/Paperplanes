use super::*;
use crate::{
    backup::Policy,
    node::lifecycle_tests::{IdleTestRuntime, create_idle_hosted_attempt},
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
async fn nothing_is_asked_for_while_the_switch_is_off() {
    for policy in [
        policy(false),
        Policy {
            hosted: false,
            ..policy(true)
        },
    ] {
        let fixture = IdleTestRuntime::new(Some(policy), false).await;
        let id = create_idle_hosted_attempt(&fixture, "a".into())
            .await
            .sandbox_id;
        fixture.control.parked.lock().unwrap().insert(id, 1);
        tick(&fixture).await;
        assert_eq!(asked(&fixture), []);
        assert_eq!(fixture.control.settled.load(Ordering::Acquire), 0);
    }
}

#[test]
fn the_longest_asleep_goes_first_and_failures_wait_longer_each_time() {
    let now = Instant::now();
    let sleeper = |parked_at_ms, next| Sleeper {
        parked_at_ms,
        next,
        tries: 0,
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
        failing.answered(SleepCopied::Started, now);
        let pause = failing.next - now;
        assert!(pause >= last && pause <= LAST_RETRY);
        last = pause;
    }
    assert_eq!(last, LAST_RETRY);
    failing.answered(SleepCopied::Done, now);
    assert_eq!(failing.next - now, CHECK_AGAIN);
    assert_eq!(failing.tries, 0);
}
