use super::{Backend, Runtime, RuntimeError, now_ms};
use crate::node::NodeRequest;
use pp_api::power::{IdleSleepHealth, IdleSleepRefusal, SleepState};
use pp_store::IdleSleepCandidate;
use pp_vmm::{IdleSleepAttempt, VmmError, create_clock_us};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc, Mutex, MutexGuard, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::task::JoinSet;
use uuid::Uuid;

const SCAN_INTERVAL: Duration = Duration::from_secs(1);
const CONCURRENT_ATTEMPTS: usize = 4;
const MAX_BACKOFF: Duration = Duration::from_secs(60);

pub(super) struct IdleSleep {
    enabled: bool,
    tracking: AtomicBool,
    state: Mutex<Schedule>,
}

#[derive(Default)]
struct Schedule {
    entries: HashMap<Uuid, Entry>,
    health: IdleSleepHealth,
}

struct Entry {
    hosted: bool,
    last_activity: Instant,
    active: usize,
    attempt: Option<u64>,
    cancelled: bool,
    retry_at: Instant,
    failures: u32,
    parked: bool,
    check_power: bool,
    woke_during_attempt: bool,
}

impl Entry {
    fn new(now: Instant, hosted: bool) -> Self {
        Self {
            hosted,
            last_activity: now,
            active: 0,
            attempt: None,
            cancelled: false,
            retry_at: now,
            failures: 0,
            parked: false,
            check_power: true,
            woke_during_attempt: false,
        }
    }

    fn activity(&mut self, now: Instant) {
        self.last_activity = now;
        self.retry_at = now;
        self.failures = 0;
    }

    fn due(&self, now: Instant, idle: Duration, jitter: Duration) -> bool {
        self.active == 0
            && self.attempt.is_none()
            && !self.parked
            && now >= self.retry_at
            && now.saturating_duration_since(self.last_activity) >= idle + jitter
    }

    fn refused(&mut self, now: Instant, reason: IdleSleepRefusal, jitter: Duration) {
        if matches!(
            reason,
            IdleSleepRefusal::ActivityUnknown
                | IdleSleepRefusal::Background
                | IdleSleepRefusal::Connections
                | IdleSleepRefusal::CpuBusy
        ) {
            self.last_activity = now;
        }
        self.failures = self.failures.saturating_add(1);
        let delay = Duration::from_secs(1 << self.failures.min(6));
        self.retry_at = now + (delay + jitter).min(MAX_BACKOFF);
    }
}

impl Schedule {
    fn woke(&mut self, id: Uuid, now: Instant) -> bool {
        let Some(entry) = self.entries.get_mut(&id) else {
            return false;
        };
        entry.activity(now);
        entry.woke_during_attempt = entry.attempt.is_some();
        entry.check_power = false;
        let was_parked = std::mem::take(&mut entry.parked);
        self.health.wakes += u64::from(was_parked);
        was_parked
    }

    fn select(&self, candidates: &HashMap<Uuid, IdleSleepCandidate>, now: Instant) -> Option<Uuid> {
        candidates
            .iter()
            .filter_map(|(id, candidate)| {
                let entry = self.entries.get(id)?;
                let idle = Duration::from_secs(candidate.policy.idle_seconds.get().into());
                (candidate.eligible
                    && candidate.policy.enabled
                    && entry.due(now, idle, jitter(*id)))
                .then_some((entry.last_activity, *id))
            })
            .min()
            .map(|(_, id)| id)
    }
}

fn jitter(id: Uuid) -> Duration {
    Duration::from_millis(u64::from(id.as_bytes()[15]) * 12)
}

impl IdleSleep {
    pub(super) fn new(enabled: bool, candidates: HashMap<Uuid, IdleSleepCandidate>) -> Self {
        let now = Instant::now();
        Self {
            enabled,
            tracking: AtomicBool::new(!candidates.is_empty()),
            state: Mutex::new(Schedule {
                entries: candidates
                    .into_iter()
                    .map(|(id, candidate)| (id, Entry::new(now, candidate.hosted)))
                    .collect(),
                ..Default::default()
            }),
        }
    }

    pub(super) fn enabled(&self) -> bool {
        self.enabled
    }

    pub(super) fn check_power_on_request(&self, id: Uuid) {
        if self.tracking.load(Ordering::Acquire)
            && let Some(entry) = self.schedule().entries.get_mut(&id)
        {
            entry.check_power = true;
        }
    }

    pub(super) fn tracking(&self) -> bool {
        self.tracking.load(Ordering::Acquire)
    }

    fn schedule(&self) -> MutexGuard<'_, Schedule> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub(super) fn health(&self) -> Option<IdleSleepHealth> {
        self.enabled.then(|| self.schedule().health.clone())
    }

    pub(super) fn track(&self, store: &pp_store::Store, id: Uuid, hosted: bool) {
        if self.enabled
            && matches!(store.sandbox_sleep_policy(id), Ok(Some(policy)) if policy.enabled)
        {
            let mut schedule = self.schedule();
            schedule
                .entries
                .entry(id)
                .or_insert_with(|| Entry::new(Instant::now(), hosted))
                .hosted = hosted;
            self.tracking.store(true, Ordering::Release);
        }
    }
}

pub(crate) struct IdleRequest {
    runtime: Arc<Runtime>,
    id: Uuid,
}

impl IdleRequest {
    pub(crate) fn needs_wake_check(&self) -> bool {
        self.runtime
            .idle_sleep
            .schedule()
            .entries
            .get(&self.id)
            .is_some_and(|entry| entry.check_power || entry.parked || entry.attempt.is_some())
    }
}

impl Drop for IdleRequest {
    fn drop(&mut self) {
        if let Some(entry) = self.runtime.idle_sleep.schedule().entries.get_mut(&self.id) {
            entry.active -= 1;
            entry.activity(Instant::now());
        }
    }
}

impl Runtime {
    pub(crate) fn tracks_idle_requests(&self) -> bool {
        self.idle_sleep.tracking()
    }

    pub(crate) fn track_idle_request(
        self: &Arc<Self>,
        id: Uuid,
        hosted: bool,
    ) -> Option<IdleRequest> {
        if !self.idle_sleep.tracking.load(Ordering::Acquire) {
            return None;
        }
        let attempt = {
            let mut schedule = self.idle_sleep.schedule();
            let entry = schedule
                .entries
                .get_mut(&id)
                .filter(|entry| entry.hosted == hosted)?;
            entry.active += 1;
            entry.activity(Instant::now());
            let attempt = entry.attempt.filter(|_| !entry.cancelled);
            entry.cancelled |= attempt.is_some();
            attempt
        };
        if let Some(attempt) = attempt {
            let runtime = Arc::clone(self);
            tokio::task::spawn_blocking(move || runtime.cancel_idle_attempt(id, attempt));
        }
        Some(IdleRequest {
            runtime: Arc::clone(self),
            id,
        })
    }

    fn cancel_idle_attempt(&self, id: Uuid, attempt: u64) {
        let request = NodeRequest::CancelIdleSleep { id, attempt };
        let result = match &self.backend {
            Backend::Node(node) => node.call_with_timeout(request, Some(Duration::from_secs(3))),
            Backend::Fake(vmm) => crate::node::apply(vmm, request, Default::default()),
        };
        if result.is_err() {
            tracing::debug!(
                attempt,
                "idle sleep cancellation could not reach the sandbox"
            );
        }
    }

    pub(super) fn cancel_idle_sleeps(&self) {
        if !self.idle_sleep.tracking.load(Ordering::Acquire) {
            return;
        }
        let attempts: Vec<_> = self
            .idle_sleep
            .schedule()
            .entries
            .iter_mut()
            .filter_map(|(id, entry)| {
                let attempt = entry.attempt?;
                entry.cancelled = true;
                Some((*id, attempt))
            })
            .collect();
        for (id, attempt) in attempts {
            self.cancel_idle_attempt(id, attempt);
        }
    }

    pub(super) fn idle_sleep_woke(&self, id: Uuid) {
        if !self.idle_sleep.tracking.load(Ordering::Acquire) {
            return;
        }
        if self.idle_sleep.schedule().woke(id, Instant::now()) {
            tracing::info!(idle_sleep = "wake", "woke an idle sandbox");
        }
    }

    // Selection takes a clock value so tests can advance time without sleeping.
    pub(crate) fn select_idle_sleep(
        &self,
        now: Instant,
    ) -> Result<Option<(Uuid, IdleSleepCandidate, IdleSleepAttempt)>, RuntimeError> {
        self.require_storage()?;
        // Read the catalog and update membership while holding the reader, in
        // the same lock order as request authorization and publication.
        let store = self.read_store()?;
        let candidates = store.idle_sleep_candidates(self.backend.id(), now_ms()?, None)?;
        let mut schedule = self.idle_sleep.schedule();
        schedule.entries.retain(|id, entry| {
            candidates.contains_key(id) || entry.active > 0 || entry.attempt.is_some()
        });
        for (id, candidate) in &candidates {
            schedule
                .entries
                .entry(*id)
                .or_insert_with(|| Entry::new(now, candidate.hosted));
        }
        self.idle_sleep
            .tracking
            .store(!schedule.entries.is_empty(), Ordering::Release);
        let Some(id) = schedule.select(&candidates, now) else {
            return Ok(None);
        };
        let attempt = create_clock_us().max(1);
        let entry = schedule
            .entries
            .get_mut(&id)
            .expect("selected a tracked sandbox");
        entry.attempt = Some(attempt);
        entry.cancelled = false;
        entry.woke_during_attempt = false;
        let mut candidates = candidates;
        let candidate = candidates
            .remove(&id)
            .expect("selected a catalog candidate");
        let attempt = IdleSleepAttempt {
            number: attempt,
            lease_cutoff_ms: candidate.lease_cutoff_ms,
        };
        Ok(Some((id, candidate, attempt)))
    }

    pub(crate) fn run_idle_sleep(
        &self,
        id: Uuid,
        candidate: IdleSleepCandidate,
        attempt: IdleSleepAttempt,
        gate: Option<&std::path::Path>,
    ) {
        let result = (|| {
            if crate::upgrade_paused(gate) {
                return Err(VmmError::SleepBusy.into());
            }
            let lock = self.sandbox_lock(id, "idle_sleep")?;
            let guard = lock.try_lock().map_err(|_| VmmError::SleepBusy)?;
            let sandbox = self.power_target(id, candidate.hosted)?;
            if sandbox.state != pp_api::SandboxState::Running {
                return Err(VmmError::SleepBusy.into());
            }
            let store = self.read_store()?;
            let catalog = store.idle_sleep_candidates(self.backend.id(), now_ms()?, Some(id))?;
            let Some(current) = catalog.get(&id).filter(|current| current.eligible) else {
                return Err(VmmError::SleepBusy.into());
            };
            if self
                .idle_sleep
                .schedule()
                .entries
                .get(&id)
                .is_none_or(|entry| {
                    entry.attempt != Some(attempt.number) || entry.cancelled || entry.active > 0
                })
            {
                return Err(VmmError::IdleSleepRefused(IdleSleepRefusal::Request).into());
            }
            drop(store);
            drop(guard);
            self.call_live_vm(NodeRequest::IdleSleep {
                id,
                policy: current.policy,
                attempt: IdleSleepAttempt {
                    lease_cutoff_ms: current.lease_cutoff_ms,
                    ..attempt
                },
            })?;
            Ok(sandbox)
        })();
        let refusal = result.as_ref().err().map(|error| match error {
            RuntimeError::Driver(VmmError::IdleSleepRefused(reason)) => *reason,
            RuntimeError::Driver(VmmError::SleepUnavailable) => IdleSleepRefusal::Unavailable,
            RuntimeError::Conflict(_)
            | RuntimeError::SandboxDead
            | RuntimeError::NotFound(_)
            | RuntimeError::Driver(VmmError::SleepBusy | VmmError::InvalidState { .. }) => {
                IdleSleepRefusal::Busy
            }
            _ => IdleSleepRefusal::Failed,
        });
        self.finish_idle_sleep(id, refusal, Instant::now());
        if let Ok(sandbox) = result {
            tracing::info!(
                idle_sleep = "sleep",
                "sandbox slept after its idle interval"
            );
            self.backup_after_sleep(sandbox, candidate.hosted);
        } else if let Some(reason) = refusal {
            tracing::debug!(idle_sleep = "refusal", ?reason, "automatic sleep deferred");
        }
    }

    fn finish_idle_sleep(&self, id: Uuid, refusal: Option<IdleSleepRefusal>, now: Instant) {
        let mut schedule = self.idle_sleep.schedule();
        let Some(entry) = schedule.entries.get_mut(&id) else {
            return;
        };
        entry.attempt = None;
        match refusal {
            None => {
                entry.parked = !entry.woke_during_attempt;
                let woke = entry.woke_during_attempt;
                schedule.health.sleeps += 1;
                schedule.health.wakes += u64::from(woke);
            }
            Some(IdleSleepRefusal::AlreadyParked) => {
                entry.parked = !entry.woke_during_attempt;
            }
            Some(reason) => {
                entry.refused(now, reason, jitter(id));
                *schedule.health.refusals.entry(reason).or_default() += 1;
            }
        }
    }

    pub(crate) fn idle_sleep_scheduler(self: &Arc<Self>, gate: Option<Arc<PathBuf>>) {
        if !self.idle_sleep.enabled {
            return;
        }
        let runtime = Arc::downgrade(self);
        tokio::spawn(run_scheduler(runtime, gate));
    }

    pub(crate) fn wake_standalone_idle(&self, id: Uuid) -> Result<(), RuntimeError> {
        self.authorize_guest(id, false, None)?;
        let power = self.power(id)?;
        if power.power != SleepState::Awake {
            self.wake(id, false, false)?;
        } else if let Some(entry) = self.idle_sleep.schedule().entries.get_mut(&id) {
            entry.check_power = false;
        }
        Ok(())
    }
}

async fn run_scheduler(runtime: Weak<Runtime>, gate: Option<Arc<PathBuf>>) {
    let mut workers = JoinSet::new();
    let mut ticks = tokio::time::interval(SCAN_INTERVAL);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticks.tick().await;
        while workers.try_join_next().is_some() {}
        let Some(runtime) = runtime.upgrade() else {
            break;
        };
        let gate = gate.clone();
        if workers.len() < CONCURRENT_ATTEMPTS
            && runtime.idle_sleep.tracking.load(Ordering::Acquire)
            && !crate::upgrade_paused(gate.as_deref().map(PathBuf::as_path))
        {
            workers.spawn_blocking(move || {
                let now = Instant::now();
                match runtime.select_idle_sleep(now) {
                    Ok(Some((id, candidate, attempt))) => runtime.run_idle_sleep(
                        id,
                        candidate,
                        attempt,
                        gate.as_deref().map(PathBuf::as_path),
                    ),
                    Ok(None) => {}
                    Err(error) => {
                        runtime.observe_store_error(error);
                        tracing::debug!("idle sleep catalog check failed");
                    }
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroU32;

    const IDLE: Duration = Duration::from_secs(10);

    fn candidate(enabled: bool) -> IdleSleepCandidate {
        IdleSleepCandidate {
            policy: pp_profile::SleepPolicy {
                enabled,
                idle_seconds: NonZeroU32::new(IDLE.as_secs() as u32).unwrap(),
                allow_background: false,
                allow_connections: false,
                max_sleep_seconds: NonZeroU32::new(60).unwrap(),
            },
            eligible: true,
            hosted: false,
            lease_cutoff_ms: None,
        }
    }

    #[test]
    fn idle_clock_runs_from_operation_end() {
        let start = Instant::now();
        let mut entry = Entry::new(start, false);
        let end = start + 5 * IDLE;
        entry.active = 1;
        assert!(!entry.due(end, IDLE, Duration::ZERO));
        entry.active = 0;
        entry.activity(end);
        assert!(!entry.due(end + IDLE - Duration::from_millis(1), IDLE, Duration::ZERO));
        assert!(entry.due(end + IDLE, IDLE, Duration::ZERO));
    }

    #[test]
    fn idle_clock_restarts_on_wake() {
        let start = Instant::now();
        let id = Uuid::nil();
        let mut entry = Entry::new(start, false);
        entry.parked = true;
        let wake = start + 10 * IDLE;
        assert!(!entry.due(wake, IDLE, Duration::ZERO));
        let mut schedule = Schedule {
            entries: HashMap::from([(id, entry)]),
            ..Default::default()
        };
        assert!(schedule.woke(id, wake));
        assert_eq!(schedule.health.wakes, 1);
        assert!(!schedule.entries[&id].due(wake, IDLE, Duration::ZERO));
        assert!(schedule.entries[&id].due(wake + IDLE, IDLE, Duration::ZERO));
    }

    #[test]
    fn idle_sample_activity_restarts_the_idle_clock() {
        let start = Instant::now();
        for reason in [
            IdleSleepRefusal::ActivityUnknown,
            IdleSleepRefusal::Background,
            IdleSleepRefusal::Connections,
            IdleSleepRefusal::CpuBusy,
        ] {
            let mut entry = Entry::new(start, false);
            let sampled = start + IDLE;
            entry.refused(sampled, reason, Duration::ZERO);
            assert!(!entry.due(
                sampled + IDLE - Duration::from_millis(1),
                IDLE,
                Duration::ZERO
            ));
            assert!(entry.due(sampled + IDLE, IDLE, Duration::ZERO));
        }
    }

    #[test]
    fn idle_refusal_backoff_increases_and_caps() {
        let start = Instant::now();
        let mut entry = Entry::new(start, false);
        for (index, seconds) in [2, 4, 8, 16, 32, 60, 60].into_iter().enumerate() {
            let sampled = start + IDLE + index as u32 * MAX_BACKOFF;
            entry.refused(sampled, IdleSleepRefusal::DiskSpace, Duration::ZERO);
            assert!(!entry.due(
                sampled + Duration::from_millis(seconds * 1000 - 1),
                IDLE,
                Duration::ZERO
            ));
            assert!(entry.due(sampled + Duration::from_secs(seconds), IDLE, Duration::ZERO));
        }
    }

    #[test]
    fn idle_selection_uses_policy_and_oldest_activity() {
        let start = Instant::now();
        let disabled = Uuid::from_u128(0);
        let blocked = Uuid::from_u128(1);
        let newer = Uuid::from_u128(2);
        let oldest = Uuid::from_u128(200);
        let mut candidates = HashMap::from([
            (disabled, candidate(false)),
            (
                blocked,
                IdleSleepCandidate {
                    eligible: false,
                    ..candidate(true)
                },
            ),
            (newer, candidate(true)),
            (oldest, candidate(true)),
        ]);
        let schedule = Schedule {
            entries: HashMap::from([
                (disabled, Entry::new(start, false)),
                (blocked, Entry::new(start, false)),
                (newer, Entry::new(start + Duration::from_secs(5), false)),
                (oldest, Entry::new(start + Duration::from_secs(3), false)),
            ]),
            ..Default::default()
        };
        assert_eq!(schedule.select(&candidates, start + IDLE), None);
        assert_eq!(schedule.select(&candidates, start + 2 * IDLE), Some(oldest));
        candidates.remove(&oldest);
        assert_eq!(schedule.select(&candidates, start + 2 * IDLE), Some(newer));
    }

    #[test]
    fn idle_jitter_spreads_simultaneous_deadlines() {
        let start = Instant::now();
        let entry = Entry::new(start, false);
        let early = jitter(Uuid::from_u128(0));
        let late = jitter(Uuid::from_u128(255));
        assert!(entry.due(start + IDLE, IDLE, early));
        assert!(!entry.due(start + IDLE, IDLE, late));
        assert!(entry.due(start + IDLE + late, IDLE, late));
    }
}
