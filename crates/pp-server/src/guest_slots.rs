use pp_vmm::{ExecPhase, VmmError, create_clock_us};
use std::{
    collections::{HashMap, hash_map::Entry},
    num::NonZeroUsize,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::{OwnedRwLockWriteGuard, OwnedSemaphorePermit, RwLock, Semaphore};
use uuid::Uuid;

const MAX_GUEST_ADMISSIONS: usize = 128;
const MAX_ACTIVE_GUEST_EXECS: usize = 128;
const MAX_ACTIVE_SHORT_EXECS: usize = 32;
const MAX_ACTIVE_FILE_OPERATIONS: usize = 128;
const MAX_EXEC_BACKLOG: usize = 512;
const MAX_SHORT_BACKLOG_PER_CLASS: usize = 256;
const MAX_GUEST_METADATA_WAITERS: usize = MAX_EXEC_BACKLOG + 2 * MAX_SHORT_BACKLOG_PER_CLASS;
const SHORT_EXEC_TIMEOUT_MS: u32 = 5_000;
const DEFAULT_SANDBOX_OPERATIONS: usize = 4;
const MAX_PENDING_PER_SANDBOX: usize = 4;
const GUEST_QUEUE_WAIT: Duration = Duration::from_secs(15);

#[derive(Clone, Copy)]
pub(crate) enum GuestClass {
    Exec,
    ShortExec,
    File,
}

impl GuestClass {
    pub(crate) fn for_request(request: &pp_guest::Request) -> Self {
        match request {
            pp_guest::Request::Exec {
                timeout_ms: Some(timeout),
                ..
            } if *timeout <= SHORT_EXEC_TIMEOUT_MS => Self::ShortExec,
            pp_guest::Request::Exec { .. } => Self::Exec,
            _ => Self::File,
        }
    }
}

struct Lane {
    active: Arc<Semaphore>,
    backlog: Semaphore,
    backlog_limit: usize,
    active_limit: usize,
}

impl Lane {
    fn new(active: usize, backlog: usize) -> Self {
        Self {
            active: Arc::new(Semaphore::new(active)),
            backlog: Semaphore::new(backlog),
            backlog_limit: backlog,
            active_limit: active,
        }
    }

    fn queued(&self) -> usize {
        self.backlog_limit - self.backlog.available_permits()
    }
}

/// Queue each work class independently so a saturated exec lane cannot delay
/// file operations. Reserve execution capacity before taking an admission slot.
pub(crate) struct GuestSlots {
    layer: &'static str,
    claims: Mutex<HashMap<Uuid, SandboxQueue>>,
    sandbox_active_limit: usize,
    sandbox_pending_limit: usize,
    admission: Arc<Semaphore>,
    metadata_backlog: Semaphore,
    exec: Lane,
    short_exec: Lane,
    file: Lane,
    wait: Duration,
}

struct SandboxQueue {
    requests: usize,
    request_limit: usize,
    slots: Arc<Semaphore>,
    file_order: Arc<RwLock<()>>,
}

fn sandbox_limit() -> usize {
    match std::env::var("PP_GUEST_MAX_CONCURRENT_OPERATIONS") {
        Ok(value) => match value.parse::<usize>() {
            Ok(value) if (1..=pp_guest::MAX_CONCURRENT_GUEST_OPERATIONS).contains(&value) => value,
            _ => {
                tracing::warn!(
                    default = DEFAULT_SANDBOX_OPERATIONS,
                    maximum = pp_guest::MAX_CONCURRENT_GUEST_OPERATIONS,
                    "invalid PP_GUEST_MAX_CONCURRENT_OPERATIONS"
                );
                DEFAULT_SANDBOX_OPERATIONS
            }
        },
        Err(_) => DEFAULT_SANDBOX_OPERATIONS,
    }
}

impl GuestSlots {
    pub(crate) fn new(layer: &'static str) -> Self {
        Self::with_lanes(
            layer,
            MAX_GUEST_ADMISSIONS,
            Lane::new(MAX_ACTIVE_GUEST_EXECS, MAX_EXEC_BACKLOG),
            Lane::new(MAX_ACTIVE_SHORT_EXECS, MAX_SHORT_BACKLOG_PER_CLASS),
            Lane::new(MAX_ACTIVE_FILE_OPERATIONS, MAX_SHORT_BACKLOG_PER_CLASS),
            GUEST_QUEUE_WAIT,
        )
        .with_sandbox_limits(sandbox_limit(), MAX_PENDING_PER_SANDBOX)
    }

    #[cfg(test)]
    pub(crate) fn with_limits(
        layer: &'static str,
        active: usize,
        backlog: usize,
        wait: Duration,
    ) -> Self {
        Self::with_lanes(
            layer,
            1,
            Lane::new(active, backlog),
            Lane::new(active, backlog),
            Lane::new(active, backlog),
            wait,
        )
    }

    fn with_lanes(
        layer: &'static str,
        admission: usize,
        exec: Lane,
        short_exec: Lane,
        file: Lane,
        wait: Duration,
    ) -> Self {
        Self {
            layer,
            claims: Mutex::new(HashMap::new()),
            sandbox_active_limit: 1,
            sandbox_pending_limit: 0,
            admission: Arc::new(Semaphore::new(admission)),
            metadata_backlog: Semaphore::new(MAX_GUEST_METADATA_WAITERS),
            exec,
            short_exec,
            file,
            wait,
        }
    }

    pub(crate) fn with_sandbox_limits(mut self, active: usize, pending: usize) -> Self {
        self.sandbox_active_limit = active;
        self.sandbox_pending_limit = pending;
        self
    }

    // Running plus waiting operations accepted for one sandbox.
    pub(crate) fn sandbox_capacity(&self) -> usize {
        self.sandbox_active_limit + self.sandbox_pending_limit
    }

    fn claim(
        self: &Arc<Self>,
        id: Uuid,
        class: GuestClass,
        active_limit: usize,
        pending_limit: usize,
    ) -> Result<GuestClaim, VmmError> {
        let waiting = self.exec_phase(id, class, "guest_claims_lock_wait");
        let mut claims = self
            .claims
            .lock()
            .map_err(|_| VmmError::Driver("guest slot lock was poisoned".into()))?;
        drop(waiting);
        // The first claim fixes capacity until this sandbox's queue drains.
        let queue = claims.entry(id).or_insert_with(|| SandboxQueue {
            requests: 0,
            request_limit: active_limit + pending_limit,
            slots: Arc::new(Semaphore::new(active_limit)),
            file_order: Arc::new(RwLock::new(())),
        });
        if queue.requests >= queue.request_limit {
            return Err(VmmError::GuestBusy);
        }
        queue.requests += 1;
        Ok(GuestClaim {
            owner: Arc::clone(self),
            id,
            slots: Arc::clone(&queue.slots),
            file_order: Arc::clone(&queue.file_order),
        })
    }

    #[cfg(test)]
    pub(crate) async fn acquire(
        self: &Arc<Self>,
        id: Uuid,
        class: GuestClass,
        expires_at_us: Option<u64>,
    ) -> Result<GuestPermit, VmmError> {
        self.acquire_bounded(
            id,
            class,
            expires_at_us,
            self.sandbox_active_limit,
            self.sandbox_pending_limit,
        )
        .await
    }

    fn exec_phase(&self, id: Uuid, class: GuestClass, phase: &'static str) -> Option<ExecPhase> {
        (!matches!(class, GuestClass::File)).then(|| ExecPhase::begin(id, self.layer, phase))
    }

    fn lane(&self, class: GuestClass) -> &Lane {
        match class {
            GuestClass::Exec => &self.exec,
            GuestClass::ShortExec => &self.short_exec,
            GuestClass::File => &self.file,
        }
    }

    pub(crate) async fn acquire_from_metadata<E: From<VmmError>>(
        self: &Arc<Self>,
        id: Uuid,
        class: GuestClass,
        authorize: impl Future<Output = Result<(), E>>,
        lookup: impl Future<Output = Result<NonZeroUsize, VmmError>>,
    ) -> Result<GuestPermit, E> {
        let started = Instant::now();
        let deadline_us = create_clock_us().saturating_add(self.wait.as_micros() as u64);
        let limit = {
            let _queued = self
                .metadata_backlog
                .try_acquire()
                .map_err(|_| VmmError::GuestQueueFull)?;
            tokio::time::timeout(self.wait, async {
                let waiting = self.exec_phase(id, class, "metadata_admission_wait");
                let _admission = self
                    .admission
                    .acquire()
                    .await
                    .map_err(|_| VmmError::GuestQueueFull)?;
                drop(waiting);
                let authorization = self.exec_phase(id, class, "initial_authorization");
                authorize.await?;
                drop(authorization);
                let full = {
                    let waiting = self.exec_phase(id, class, "metadata_claims_lock_wait");
                    let claims = self
                        .claims
                        .lock()
                        .map_err(|_| VmmError::Driver("guest slot lock was poisoned".into()))?;
                    drop(waiting);
                    claims
                        .get(&id)
                        .is_some_and(|queue| queue.requests >= queue.request_limit)
                };
                if full {
                    self.record(self.lane(class), started, Some("sandbox_busy"));
                    return Err(VmmError::GuestBusy.into());
                }
                let _lookup = self.exec_phase(id, class, "guest_limit_rpc");
                lookup.await.map_err(E::from)
            })
            .await
            .map_err(|_| VmmError::GuestQueueTimeout)??
        };
        self.acquire_with_limit(id, class, Some(deadline_us), limit)
            .await
            .map_err(Into::into)
    }

    pub(crate) async fn acquire_with_limit(
        self: &Arc<Self>,
        id: Uuid,
        class: GuestClass,
        expires_at_us: Option<u64>,
        guest_limit: NonZeroUsize,
    ) -> Result<GuestPermit, VmmError> {
        // Preserve single-claim semantics for images that serialize guest work.
        let pending_limit = if guest_limit == NonZeroUsize::MIN {
            0
        } else {
            self.sandbox_pending_limit
        };
        self.acquire_bounded(
            id,
            class,
            expires_at_us,
            self.sandbox_active_limit.min(guest_limit.get()),
            pending_limit,
        )
        .await
    }

    async fn acquire_bounded(
        self: &Arc<Self>,
        id: Uuid,
        class: GuestClass,
        expires_at_us: Option<u64>,
        active_limit: usize,
        pending_limit: usize,
    ) -> Result<GuestPermit, VmmError> {
        let started = Instant::now();
        let lane = self.lane(class);
        let claim = self
            .claim(id, class, active_limit, pending_limit)
            .inspect_err(|_| {
                self.record(lane, started, Some("sandbox_busy"));
            })?;
        let now_us = create_clock_us();
        let deadline_us = expires_at_us
            .unwrap_or(u64::MAX)
            .min(now_us.saturating_add(self.wait.as_micros() as u64));
        let remaining = Duration::from_micros(deadline_us.saturating_sub(now_us));
        if remaining.is_zero() {
            self.record(lane, started, Some("timeout"));
            return Err(VmmError::GuestQueueTimeout);
        }
        let queued = lane.backlog.try_acquire().map_err(|_| {
            self.record(lane, started, Some("full"));
            VmmError::GuestQueueFull
        })?;
        let deadline = started + remaining;
        let permits = tokio::time::timeout_at(deadline.into(), async {
            // File operations serialize. An exec waits for earlier file
            // operations to finish and then releases the ordering lock so
            // later file operations can proceed during execution.
            let file = if matches!(class, GuestClass::File) {
                Some(Arc::clone(&claim.file_order).write_owned().await)
            } else {
                let _waiting = self.exec_phase(id, class, "guest_file_order_wait");
                drop(claim.file_order.read().await);
                None
            };
            let (sandbox, active) = loop {
                let waiting = self.exec_phase(id, class, "guest_sandbox_slot_wait");
                let sandbox = Arc::clone(&claim.slots).acquire_owned().await?;
                drop(waiting);
                if let Ok(active) = Arc::clone(&lane.active).try_acquire_owned() {
                    break (sandbox, active);
                }
                // A queued request must not reserve capacity in one pool
                // while waiting for the other. The semaphores wake their
                // respective waiters in FIFO order.
                drop(sandbox);
                let waiting = self.exec_phase(id, class, "guest_lane_wait");
                let active = Arc::clone(&lane.active).acquire_owned().await?;
                drop(waiting);
                if let Ok(sandbox) = Arc::clone(&claim.slots).try_acquire_owned() {
                    break (sandbox, active);
                }
                drop(active);
            };
            let _waiting = self.exec_phase(id, class, "guest_dispatch_admission_wait");
            let admission = Arc::clone(&self.admission).acquire_owned().await?;
            Ok::<_, tokio::sync::AcquireError>((file, sandbox, active, admission))
        })
        .await;
        drop(queued);
        match permits {
            Ok(Ok((file, sandbox, active, admission))) if Instant::now() < deadline => {
                self.record(lane, started, None);
                Ok(GuestPermit {
                    admission: Some(admission),
                    _active: active,
                    _sandbox: sandbox,
                    _file: file,
                    _claim: claim,
                    deadline_us,
                })
            }
            _ => {
                self.record(lane, started, Some("timeout"));
                Err(VmmError::GuestQueueTimeout)
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn queued(&self) -> usize {
        self.exec.queued() + self.short_exec.queued() + self.file.queued()
    }

    fn record(&self, lane: &Lane, started: Instant, rejection: Option<&str>) {
        tracing::info!(target: "pp_guest_queue", layer = self.layer,
            guest_queue_wait_ms = started.elapsed().as_millis() as u64,
            guest_queue_rejected = rejection.is_some(), reason = rejection,
            guest_queue_slots_in_use = lane.queued(),
            guest_active_in_use = lane.active_limit - lane.active.available_permits());
    }
}

struct GuestClaim {
    owner: Arc<GuestSlots>,
    id: Uuid,
    slots: Arc<Semaphore>,
    file_order: Arc<RwLock<()>>,
}

impl Drop for GuestClaim {
    fn drop(&mut self) {
        if let Ok(mut claims) = self.owner.claims.lock()
            && let Entry::Occupied(mut entry) = claims.entry(self.id)
        {
            entry.get_mut().requests -= 1;
            if entry.get().requests == 0 {
                entry.remove();
            }
        }
    }
}

pub(crate) struct GuestPermit {
    admission: Option<OwnedSemaphorePermit>,
    _active: OwnedSemaphorePermit,
    _sandbox: OwnedSemaphorePermit,
    _file: Option<OwnedRwLockWriteGuard<()>>,
    _claim: GuestClaim,
    pub(crate) deadline_us: u64,
}

impl GuestPermit {
    pub(crate) fn dispatch(&mut self) -> Result<(), VmmError> {
        if create_clock_us() >= self.deadline_us {
            return Err(VmmError::GuestQueueTimeout);
        }
        drop(self.admission.take());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        future::{Future, poll_fn},
        task::Poll,
    };

    #[test]
    fn migration_fixture_matches_runtime_concurrency() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../contracts/sdk-migration/v1/compatibility.json"
        ))
        .unwrap();
        assert_eq!(
            fixture["runtime_constraints"]["max_concurrent_guest_operations_per_sandbox"],
            DEFAULT_SANDBOX_OPERATIONS,
        );
    }

    #[tokio::test]
    async fn busy_sandbox_cannot_fill_the_host_backlog() {
        let slots = Arc::new(
            GuestSlots::with_limits("test", 3, 4, Duration::from_secs(2)).with_sandbox_limits(2, 1),
        );
        let busy = Uuid::new_v4();
        let idle = Uuid::new_v4();
        let mut first = slots.acquire(busy, GuestClass::Exec, None).await.unwrap();
        first.dispatch().unwrap();
        let mut second = slots.acquire(busy, GuestClass::Exec, None).await.unwrap();
        second.dispatch().unwrap();
        let queued = slots.acquire(busy, GuestClass::Exec, None);
        tokio::pin!(queued);
        poll_fn(|cx| {
            assert!(queued.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        assert!(matches!(
            slots.acquire(busy, GuestClass::Exec, None).await,
            Err(VmmError::GuestBusy)
        ));
        let mut unrelated = slots.acquire(idle, GuestClass::Exec, None).await.unwrap();
        unrelated.dispatch().unwrap();
        drop(first);
        assert!(queued.await.is_ok());
    }

    #[tokio::test]
    async fn queued_exec_does_not_reserve_a_sandbox_execution_slot() {
        let slots = Arc::new(
            GuestSlots::with_limits("test", 1, 2, Duration::from_secs(2)).with_sandbox_limits(1, 2),
        );
        let mut running = slots
            .acquire(Uuid::new_v4(), GuestClass::Exec, None)
            .await
            .unwrap();
        running.dispatch().unwrap();
        let id = Uuid::new_v4();
        let waiting = slots.acquire(id, GuestClass::Exec, None);
        tokio::pin!(waiting);
        poll_fn(|cx| {
            assert!(waiting.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        assert!(slots.acquire(id, GuestClass::File, None).await.is_ok());
    }

    #[tokio::test]
    async fn exec_waits_for_an_earlier_file_operation() {
        let slots = Arc::new(
            GuestSlots::with_limits("test", 2, 2, Duration::from_secs(2)).with_sandbox_limits(2, 1),
        );
        let id = Uuid::new_v4();
        let mut file = slots.acquire(id, GuestClass::File, None).await.unwrap();
        file.dispatch().unwrap();
        let exec = slots.acquire(id, GuestClass::Exec, None);
        tokio::pin!(exec);
        poll_fn(|cx| {
            assert!(exec.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        drop(file);
        let mut exec = exec.await.unwrap();
        exec.dispatch().unwrap();
        assert!(slots.acquire(id, GuestClass::File, None).await.is_ok());
    }
}
