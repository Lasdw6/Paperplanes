use super::{Backend, Runtime, RuntimeError, now_ms};
use crate::node::{NodeReply, NodeRequest};
use pp_api::power::{CannotSleep, IdleSleepHealth, IdleSleepRefusal, IdleSleepStatus, SleepState};
use pp_store::IdleSleepCandidate;
use pp_vmm::{IdleSleepAttempt, VmmError, create_clock_us};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc, Mutex, MutexGuard, Weak,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::task::JoinSet;
use uuid::Uuid;

const SCAN_INTERVAL: Duration = Duration::from_secs(1);
const CONCURRENT_ATTEMPTS: usize = 4;
// Attempts 2, 4, 8, 16 and 32 seconds after a busy guest was refused.
const BUSY_RETRIES: u32 = 5;
const MAX_BACKOFF: Duration = Duration::from_secs(60);
const MAX_CAPTURE_BACKOFF: Duration = Duration::from_secs(3600);
// A lasting reason is checked a few times, as the first refusal can have the disk
// measured. After that the server only looks again in case its disk got faster.
const LASTING_TRIES: u32 = 3;
const LASTING_RETRY: Duration = Duration::from_secs(3600);
pub(super) const WAIT_FOR_IDLE_SLEEP: Duration = Duration::from_secs(30);
const SLEEP_RETRY: Duration = Duration::from_millis(50);

pub(super) fn retry_sleep_before(deadline: Instant) -> Result<(), VmmError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(VmmError::SleepBusy);
    }
    std::thread::sleep(remaining.min(SLEEP_RETRY));
    Ok(())
}

pub(super) fn lock_sleep_operation<T>(
    lock: &Mutex<T>,
    deadline: Instant,
) -> Result<MutexGuard<'_, T>, RuntimeError> {
    loop {
        match lock.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(std::sync::TryLockError::WouldBlock) => retry_sleep_before(deadline)?,
            Err(std::sync::TryLockError::Poisoned(_)) => return Err(RuntimeError::Poisoned),
        }
    }
}
const START_RETRY: Duration = Duration::from_secs(5);

pub(super) struct IdleSleep {
    support: AtomicU8,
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
    busy: u32,
    capture_failures: u32,
    parked: bool,
    check_power: bool,
    woke_during_attempt: bool,
    // Why this server cannot put the sandbox to sleep, and since when.
    cannot_sleep: Option<(IdleSleepRefusal, u64)>,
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
            busy: 0,
            capture_failures: 0,
            parked: false,
            check_power: true,
            woke_during_attempt: false,
            cannot_sleep: None,
        }
    }

    // Tries that say nothing about the server leave the last answer in place.
    fn note_reason(&mut self, refusal: Option<IdleSleepRefusal>, now_ms: u64) {
        match refusal {
            Some(reason) if reason.lasting_message().is_some() => {
                if self.cannot_sleep.is_none_or(|(known, _)| known != reason) {
                    self.cannot_sleep = Some((reason, now_ms));
                }
            }
            Some(
                IdleSleepRefusal::Busy
                | IdleSleepRefusal::Lease
                | IdleSleepRefusal::Request
                | IdleSleepRefusal::Failed,
            ) => {}
            // It slept, or was refused after the check of its size and the disk.
            _ => self.cannot_sleep = None,
        }
    }

    fn activity(&mut self, now: Instant) {
        self.last_activity = now;
        self.retry_at = now;
        self.failures = 0;
        self.busy = 0;
        self.capture_failures = 0;
    }

    fn due(&self, now: Instant, idle: Duration, jitter: Duration) -> bool {
        self.active == 0
            && self.attempt.is_none()
            && !self.parked
            && now >= self.retry_at
            && now.saturating_duration_since(self.last_activity) >= idle + jitter
    }

    fn refused(&mut self, now: Instant, reason: IdleSleepRefusal, jitter: Duration) {
        // Activity during the attempt already started a new idle period. A late
        // answer about the time before it must not put a delay back.
        if (self.cancelled || self.woke_during_attempt)
            && !matches!(
                reason,
                IdleSleepRefusal::Failed | IdleSleepRefusal::CaptureFailed
            )
        {
            return;
        }
        if matches!(
            reason,
            IdleSleepRefusal::ActivityUnknown
                | IdleSleepRefusal::Background
                | IdleSleepRefusal::Connections
        ) {
            self.last_activity = now;
        }
        match reason {
            // Often over in a moment. If not, the guest is working: give it a
            // new idle period, or a slow job would soon be caught in a gap.
            IdleSleepRefusal::CpuBusy if self.busy == BUSY_RETRIES => {
                self.last_activity = now;
                self.retry_at = now;
                self.busy = 0;
            }
            IdleSleepRefusal::CpuBusy => {
                self.busy += 1;
                self.retry_at = now + Duration::from_secs(1 << self.busy) + jitter;
            }
            IdleSleepRefusal::Request => {}
            // The node remembers a slow save for some minutes, whichever sandbox it was.
            // That says nothing about this one, so look again until it has passed.
            IdleSleepRefusal::DiskSlow => self.retry_at = now + MAX_BACKOFF + jitter,
            IdleSleepRefusal::Failed | IdleSleepRefusal::CaptureFailed => {
                self.capture_failures = self.capture_failures.saturating_add(1);
                let delay = Duration::from_secs(30 << self.capture_failures.min(7));
                self.retry_at = now + (delay + jitter).min(MAX_CAPTURE_BACKOFF);
            }
            _ if reason.lasting_message().is_some() && self.failures + 1 >= LASTING_TRIES => {
                self.retry_at = now + LASTING_RETRY + jitter;
            }
            _ => {
                self.failures = self.failures.saturating_add(1);
                let delay = Duration::from_secs(1 << self.failures.min(6));
                self.retry_at = now + (delay + jitter).min(MAX_BACKOFF);
            }
        }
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
    pub(super) fn new(
        status: IdleSleepStatus,
        candidates: HashMap<Uuid, IdleSleepCandidate>,
    ) -> Self {
        let now = Instant::now();
        Self {
            support: AtomicU8::new(status as u8),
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

    fn status(&self) -> IdleSleepStatus {
        match self.support.load(Ordering::Acquire) {
            value if value == IdleSleepStatus::Ready as u8 => IdleSleepStatus::Ready,
            value if value == IdleSleepStatus::Starting as u8 => IdleSleepStatus::Starting,
            _ => IdleSleepStatus::Disabled,
        }
    }

    pub(super) fn ready(&self) -> bool {
        self.status() == IdleSleepStatus::Ready
    }

    pub(super) fn enabled(&self) -> bool {
        self.status() != IdleSleepStatus::Disabled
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
        let schedule = self.schedule();
        let mut health = schedule.health.clone();
        for (reason, _) in schedule
            .entries
            .values()
            .filter_map(|entry| entry.cannot_sleep)
        {
            *health
                .cannot_sleep
                .entry(reason.as_str().into())
                .or_default() += 1;
        }
        drop(schedule);
        health.status = self.status();
        Some(health)
    }

    /// Why this server cannot put the sandbox to sleep, if it knows.
    pub(super) fn cannot_sleep(&self, id: Uuid) -> Option<CannotSleep> {
        let (reason, since_ms) = self.schedule().entries.get(&id)?.cannot_sleep?;
        Some(CannotSleep {
            reason: reason.as_str().into(),
            message: reason.lasting_message()?.into(),
            since_ms,
        })
    }

    pub(super) fn track(&self, store: &pp_store::Store, id: Uuid, hosted: bool) {
        if self.enabled()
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
    #[cfg(test)]
    pub(crate) fn seed_idle_request_tracking(&self, id: Uuid, hosted: bool, at: Instant) {
        self.idle_sleep
            .schedule()
            .entries
            .insert(id, Entry::new(at, hosted));
        self.idle_sleep.tracking.store(true, Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) fn idle_last_activity(&self, id: Uuid) -> Instant {
        self.idle_sleep.schedule().entries[&id].last_activity
    }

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
        let request = NodeRequest::CancelIdleSleep {
            id,
            attempt,
            wait: false,
            deleting: false,
        };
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

    // Call under the sandbox lock. A worker that has not yet dispatched
    // cannot pass its recheck, and a dispatched worker is fenced on the node.
    // Keep the disk if the node cannot confirm that its lifecycle lock cleared.
    pub(super) fn wait_for_idle_sleep(
        &self,
        id: Uuid,
        deadline: Instant,
    ) -> Result<(), RuntimeError> {
        self.quiesce_sandbox(id, deadline, false)
    }

    pub(super) fn quiesce_for_delete(
        &self,
        id: Uuid,
        deadline: Instant,
    ) -> Result<(), RuntimeError> {
        self.quiesce_sandbox(id, deadline, true)
    }

    fn quiesce_sandbox(
        &self,
        id: Uuid,
        deadline: Instant,
        deleting: bool,
    ) -> Result<(), RuntimeError> {
        let Backend::Node(node) = &self.backend else {
            return Ok(());
        };
        if !self.idle_sleep.enabled() {
            return Ok(());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if self.idle_sleep.status() != IdleSleepStatus::Ready
            && !self
                .check_sleep_support(remaining)
                .map_err(|_| VmmError::SleepBusy)?
        {
            return Ok(());
        }

        // The node can still be operating after an API restart, or it can
        // be waking or serving an explicit sleep that never had an idle claim.
        let attempt = create_clock_us();
        if self.idle_sleep.tracking()
            && let Some(entry) = self.idle_sleep.schedule().entries.get_mut(&id)
        {
            entry.cancelled = true;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(VmmError::SleepBusy.into());
        }
        let request = NodeRequest::CancelIdleSleep {
            id,
            attempt,
            wait: true,
            deleting,
        };
        match node.call_with_timeout(request, Some(remaining)) {
            Ok(NodeReply::Ok) | Err(VmmError::NotFound(_)) => Ok(()),
            _ => Err(VmmError::SleepBusy.into()),
        }
    }

    pub(super) fn idle_capture_pending(&self, id: Uuid) -> bool {
        self.idle_sleep.tracking()
            && self
                .idle_sleep
                .schedule()
                .entries
                .get(&id)
                .is_some_and(|entry| entry.attempt.is_some())
    }

    pub(super) fn idle_may_need_wake(&self, id: Uuid) -> bool {
        self.idle_sleep.tracking()
            && self
                .idle_sleep
                .schedule()
                .entries
                .get(&id)
                .is_some_and(|entry| entry.attempt.is_some() || entry.check_power || entry.parked)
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
            if crate::upgrade_paused(gate) || pp_vmm::retained_cutover_held() {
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
            let on_wake = store.sandbox_on_wake(id)?;
            let keep_memory = store.sandbox_keeps_memory(id)?;
            drop(store);
            drop(guard);
            self.call_live_vm(NodeRequest::IdleSleep {
                id,
                on_wake,
                keep_memory,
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
            RuntimeError::Driver(VmmError::SleepUnavailable | VmmError::SleepTooSlow { .. }) => {
                IdleSleepRefusal::Unavailable
            }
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
        entry.note_reason(refusal, now_ms().unwrap_or_default());
        match refusal {
            None => {
                entry.parked = !entry.woke_during_attempt;
                entry.capture_failures = 0;
                let woke = entry.woke_during_attempt;
                schedule.health.sleeps += 1;
                schedule.health.wakes += u64::from(woke);
            }
            Some(IdleSleepRefusal::AlreadyParked) => {
                entry.parked = !entry.woke_during_attempt;
            }
            Some(reason) => {
                if matches!(
                    reason,
                    IdleSleepRefusal::Failed | IdleSleepRefusal::CaptureFailed
                ) {
                    entry.check_power = true;
                }
                entry.refused(now, reason, jitter(id));
                *schedule
                    .health
                    .refusals
                    .entry(reason.as_str().into())
                    .or_default() += 1;
            }
        }
    }

    pub(crate) fn idle_sleep_scheduler(self: &Arc<Self>, gate: Option<Arc<PathBuf>>) {
        if !self.idle_sleep.enabled() {
            return;
        }
        let runtime = Arc::downgrade(self);
        tokio::spawn(run_scheduler(runtime, gate));
    }

    pub(crate) fn wake_standalone_idle(&self, id: Uuid) -> Result<(), RuntimeError> {
        self.authorize_guest(id, false, None)?;
        let lock = self.sandbox_lock(id, "wake_standalone_idle")?;
        let _guard = lock.try_lock().map_err(|_| VmmError::SleepBusy)?;
        let sandbox = self.power_target(id, false)?;
        self.wait_for_idle_sleep(id, Instant::now() + WAIT_FOR_IDLE_SLEEP)?;
        let power = self.power(id)?;
        if power.power != SleepState::Awake {
            self.wake_locked(sandbox, false, false, None)?;
        } else if let Some(entry) = self.idle_sleep.schedule().entries.get_mut(&id) {
            entry.check_power = false;
        }
        Ok(())
    }
}

pub(super) fn begin_idle_sleep(backend: &Backend) -> IdleSleepStatus {
    let Backend::Node(node) = backend else {
        return IdleSleepStatus::Disabled;
    };
    match node.call_with_timeout(NodeRequest::BeginIdleSleep, Some(Duration::from_secs(2))) {
        Ok(NodeReply::SleepSupported(true)) => IdleSleepStatus::Ready,
        Ok(NodeReply::SleepSupported(false)) | Err(VmmError::SleepUnavailable) => {
            IdleSleepStatus::Disabled
        }
        _ => IdleSleepStatus::Starting,
    }
}

async fn run_scheduler(runtime: Weak<Runtime>, gate: Option<Arc<PathBuf>>) {
    let mut workers = JoinSet::new();
    let mut retry_at = tokio::time::Instant::now() + START_RETRY;
    let mut ticks = tokio::time::interval(SCAN_INTERVAL);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticks.tick().await;
        while workers.try_join_next().is_some() {}
        let Some(runtime) = runtime.upgrade() else {
            break;
        };
        match runtime.idle_sleep.status() {
            IdleSleepStatus::Starting => {
                if tokio::time::Instant::now() >= retry_at {
                    retry_at = tokio::time::Instant::now() + START_RETRY;
                    let _ = tokio::task::spawn_blocking(move || {
                        let status = begin_idle_sleep(&runtime.backend);
                        if status == IdleSleepStatus::Disabled {
                            runtime.idle_sleep.tracking.store(false, Ordering::Release);
                        }
                        runtime
                            .idle_sleep
                            .support
                            .store(status as u8, Ordering::Release);
                    })
                    .await;
                }
                continue;
            }
            IdleSleepStatus::Disabled => break,
            IdleSleepStatus::Ready => {}
        }
        let gate = gate.clone();
        if workers.len() < CONCURRENT_ATTEMPTS
            && runtime.idle_sleep.tracking.load(Ordering::Acquire)
            && !crate::upgrade_paused(gate.as_deref().map(PathBuf::as_path))
            && !pp_vmm::retained_cutover_held()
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
    fn idle_busy_guest_is_tried_again_soon_before_a_new_idle_period() {
        let start = Instant::now();
        let mut entry = Entry::new(start, false);
        let mut now = start + IDLE;
        for round in 0..2 {
            for seconds in [2, 4, 8, 16, 32] {
                assert!(entry.due(now, IDLE, Duration::ZERO), "{round} {seconds}");
                entry.refused(now, IdleSleepRefusal::CpuBusy, Duration::ZERO);
                let next = now + Duration::from_secs(seconds);
                assert!(!entry.due(next - Duration::from_millis(1), IDLE, Duration::ZERO));
                now = next;
            }
            entry.refused(now, IdleSleepRefusal::CpuBusy, Duration::ZERO);
            now += IDLE;
            assert!(!entry.due(now - Duration::from_millis(1), IDLE, Duration::ZERO));
        }

        // A request restarts the whole period and the count.
        entry.refused(now, IdleSleepRefusal::CpuBusy, Duration::ZERO);
        entry.activity(now);
        assert_eq!(entry.busy, 0);
        assert!(!entry.due(now + IDLE - Duration::from_millis(1), IDLE, Duration::ZERO));
        assert!(entry.due(now + IDLE, IDLE, Duration::ZERO));
    }

    #[test]
    fn idle_late_refusal_does_not_delay_the_period_after_activity() {
        let start = Instant::now();
        for (cancelled, woke) in [(true, false), (false, true)] {
            for reason in [
                IdleSleepRefusal::CpuBusy,
                IdleSleepRefusal::Busy,
                IdleSleepRefusal::ActivityUnknown,
            ] {
                let mut entry = Entry::new(start, false);
                entry.cancelled = cancelled;
                entry.woke_during_attempt = woke;
                entry.activity(start);
                let late = start + IDLE - Duration::from_secs(1);
                entry.refused(late, reason, Duration::ZERO);
                assert!(entry.due(start + IDLE, IDLE, Duration::ZERO), "{reason:?}");
                assert_eq!((entry.busy, entry.failures), (0, 0));
            }
            // A failed save still waits.
            let mut entry = Entry::new(start, false);
            entry.cancelled = cancelled;
            entry.woke_during_attempt = woke;
            entry.refused(start, IdleSleepRefusal::CaptureFailed, Duration::ZERO);
            assert!(!entry.due(start + IDLE, IDLE, Duration::ZERO));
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
    fn idle_lasting_reason_is_shown_and_no_longer_retried_every_minute() {
        let start = Instant::now();
        for reason in [
            IdleSleepRefusal::AbortTooSlow,
            IdleSleepRefusal::Unavailable,
        ] {
            let mut entry = Entry::new(start, false);
            let mut now = start + IDLE;
            for wait in [2, 4, 3600, 3600] {
                assert!(entry.due(now, IDLE, Duration::ZERO), "{wait}");
                entry.refused(now, reason, Duration::ZERO);
                let next = now + Duration::from_secs(wait);
                assert!(!entry.due(next - Duration::from_millis(1), IDLE, Duration::ZERO));
                now = next;
            }
            // Use of the sandbox starts over, after its idle time.
            entry.activity(now);
            assert!(entry.due(now + IDLE, IDLE, Duration::ZERO));
        }
        let mut entry = Entry::new(start, false);
        entry.note_reason(Some(IdleSleepRefusal::CpuBusy), 1);
        assert_eq!(entry.cannot_sleep, None);
        entry.note_reason(Some(IdleSleepRefusal::AbortTooSlow), 2);
        entry.note_reason(Some(IdleSleepRefusal::AbortTooSlow), 3);
        entry.note_reason(Some(IdleSleepRefusal::Request), 4);
        let shown = Some((IdleSleepRefusal::AbortTooSlow, 2));
        assert_eq!(entry.cannot_sleep, shown);
        entry.note_reason(Some(IdleSleepRefusal::Unavailable), 5);
        let shown = Some((IdleSleepRefusal::Unavailable, 5));
        assert_eq!(entry.cannot_sleep, shown);
        // The size and the disk are checked before the guest's activity.
        entry.note_reason(Some(IdleSleepRefusal::CpuBusy), 6);
        assert_eq!(entry.cannot_sleep, None);
        entry.note_reason(Some(IdleSleepRefusal::AbortTooSlow), 7);
        entry.note_reason(None, 8);
        assert_eq!(entry.cannot_sleep, None);
    }

    #[test]
    fn idle_disk_slow_for_now_is_tried_again_every_minute() {
        let start = Instant::now();
        let mut entry = Entry::new(start, false);
        let spread = jitter(Uuid::from_u128(255));
        let mut now = start + IDLE;
        for _ in 0..30 {
            entry.refused(now, IdleSleepRefusal::DiskSlow, spread);
            entry.note_reason(Some(IdleSleepRefusal::DiskSlow), 1);
            assert!(!entry.due(now + MAX_BACKOFF, IDLE, Duration::ZERO));
            now += MAX_BACKOFF + spread;
            assert!(entry.due(now, IDLE, Duration::ZERO));
        }
        // None of it counts against the sandbox, and it is not shown as lasting.
        assert_eq!((entry.failures, entry.capture_failures), (0, 0));
        assert_eq!(entry.cannot_sleep, None);
        entry.refused(now, IdleSleepRefusal::Unavailable, Duration::ZERO);
        assert!(entry.due(now + Duration::from_secs(2), IDLE, Duration::ZERO));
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
    fn idle_capture_failures_back_off_up_to_an_hour() {
        let start = Instant::now();
        let mut entry = Entry::new(start, false);
        for (i, seconds) in [60, 120, 240, 480, 960, 1920, 3600, 3600]
            .into_iter()
            .enumerate()
        {
            let now = start + MAX_CAPTURE_BACKOFF * i as u32;
            entry.refused(now, IdleSleepRefusal::CaptureFailed, Duration::ZERO);
            assert_eq!(entry.retry_at, now + Duration::from_secs(seconds));
        }
        let request = start + MAX_CAPTURE_BACKOFF * 8;
        entry.activity(request);
        entry.refused(request, IdleSleepRefusal::Request, Duration::ZERO);
        assert_eq!(entry.retry_at, request);
        entry.refused(request, IdleSleepRefusal::CaptureFailed, Duration::ZERO);
        assert_eq!(entry.retry_at, request + Duration::from_secs(60));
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
