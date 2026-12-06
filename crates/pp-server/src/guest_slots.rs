use pp_vmm::{VmmError, create_clock_us};
use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use uuid::Uuid;

pub(crate) const MAX_GUEST_WORKERS: usize = 128;
const MAX_GUEST_BACKLOG: usize = 1024;
const GUEST_QUEUE_WAIT: Duration = Duration::from_secs(15);

/// Bounds guest work before entering the blocking pool, with a single claim
/// per sandbox across both queued and active operations.
pub(crate) struct GuestSlots {
    layer: &'static str,
    claims: Mutex<HashSet<Uuid>>,
    workers: Arc<Semaphore>,
    backlog: Semaphore,
    worker_limit: usize,
    backlog_limit: usize,
    wait: Duration,
}

impl GuestSlots {
    pub(crate) fn new(layer: &'static str) -> Self {
        Self::with_limits(
            layer,
            MAX_GUEST_WORKERS,
            MAX_GUEST_BACKLOG,
            GUEST_QUEUE_WAIT,
        )
    }

    pub(crate) fn with_limits(
        layer: &'static str,
        workers: usize,
        backlog: usize,
        wait: Duration,
    ) -> Self {
        Self {
            layer,
            claims: Mutex::new(HashSet::new()),
            workers: Arc::new(Semaphore::new(workers)),
            backlog: Semaphore::new(backlog),
            worker_limit: workers,
            backlog_limit: backlog,
            wait,
        }
    }

    pub(crate) async fn acquire(
        self: &Arc<Self>,
        id: Uuid,
        expires_at_us: Option<u64>,
    ) -> Result<GuestPermit, VmmError> {
        let started = Instant::now();
        let claimed = self
            .claims
            .lock()
            .map_err(|_| VmmError::Driver("guest slot lock was poisoned".into()))?
            .insert(id);
        if !claimed {
            self.record(started, Some("sandbox_busy"));
            return Err(VmmError::GuestBusy);
        }
        let claim = GuestClaim(Arc::clone(self), id);
        let now_us = create_clock_us();
        let deadline_us = expires_at_us
            .unwrap_or(u64::MAX)
            .min(now_us.saturating_add(self.wait.as_micros() as u64));
        let remaining = Duration::from_micros(deadline_us.saturating_sub(now_us));
        if remaining.is_zero() {
            self.record(started, Some("timeout"));
            return Err(VmmError::GuestQueueTimeout);
        }
        let queued = self.backlog.try_acquire().map_err(|_| {
            self.record(started, Some("full"));
            VmmError::GuestQueueFull
        })?;
        let deadline = started + remaining;
        // Every request joins the same FIFO semaphore, including when workers
        // are free. Keeping the sandbox claim prevents a busy ID queuing twice.
        let worker =
            tokio::time::timeout_at(deadline.into(), Arc::clone(&self.workers).acquire_owned())
                .await;
        drop(queued);
        match worker {
            Ok(Ok(worker)) if Instant::now() < deadline => {
                self.record(started, None);
                Ok(GuestPermit {
                    _worker: worker,
                    _claim: claim,
                    deadline_us,
                })
            }
            _ => {
                self.record(started, Some("timeout"));
                Err(VmmError::GuestQueueTimeout)
            }
        }
    }

    pub(crate) fn queued(&self) -> usize {
        self.backlog_limit - self.backlog.available_permits()
    }

    fn record(&self, started: Instant, rejection: Option<&str>) {
        tracing::info!(target: "pp_guest_queue", layer = self.layer,
            guest_queue_wait_ms = started.elapsed().as_millis() as u64,
            guest_queue_rejected = rejection.is_some(), reason = rejection,
            guest_queue_slots_in_use = self.queued(),
            guest_workers_in_use = self.worker_limit - self.workers.available_permits());
    }
}

struct GuestClaim(Arc<GuestSlots>, Uuid);

impl Drop for GuestClaim {
    fn drop(&mut self) {
        if let Ok(mut claims) = self.0.claims.lock() {
            claims.remove(&self.1);
        }
    }
}

pub(crate) struct GuestPermit {
    _worker: OwnedSemaphorePermit,
    _claim: GuestClaim,
    pub(crate) deadline_us: u64,
}
