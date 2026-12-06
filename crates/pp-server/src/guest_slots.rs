use pp_vmm::{VmmError, create_clock_us};
use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use uuid::Uuid;

const MAX_GUEST_ADMISSIONS: usize = 128;
const MAX_ACTIVE_GUEST_EXECS: usize = 128;
const MAX_ACTIVE_SHORT_EXECS: usize = 32;
const MAX_ACTIVE_FILE_OPERATIONS: usize = 128;
const MAX_EXEC_BACKLOG: usize = 512;
const MAX_SHORT_BACKLOG_PER_CLASS: usize = 256;
const SHORT_EXEC_TIMEOUT_MS: u32 = 5_000;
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
    claims: Mutex<HashSet<Uuid>>,
    admission: Arc<Semaphore>,
    exec: Lane,
    short_exec: Lane,
    file: Lane,
    wait: Duration,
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
            claims: Mutex::new(HashSet::new()),
            admission: Arc::new(Semaphore::new(admission)),
            exec,
            short_exec,
            file,
            wait,
        }
    }

    pub(crate) async fn acquire(
        self: &Arc<Self>,
        id: Uuid,
        class: GuestClass,
        expires_at_us: Option<u64>,
    ) -> Result<GuestPermit, VmmError> {
        let started = Instant::now();
        let lane = match class {
            GuestClass::Exec => &self.exec,
            GuestClass::ShortExec => &self.short_exec,
            GuestClass::File => &self.file,
        };
        let claimed = self
            .claims
            .lock()
            .map_err(|_| VmmError::Driver("guest slot lock was poisoned".into()))?
            .insert(id);
        if !claimed {
            self.record(lane, started, Some("sandbox_busy"));
            return Err(VmmError::GuestBusy);
        }
        let claim = GuestClaim(Arc::clone(self), id);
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
        // Tokio's semaphores grant permits in arrival order inside each lane.
        let permits = tokio::time::timeout_at(deadline.into(), async {
            let active = Arc::clone(&lane.active).acquire_owned().await?;
            let admission = Arc::clone(&self.admission).acquire_owned().await?;
            Ok::<_, tokio::sync::AcquireError>((active, admission))
        })
        .await;
        drop(queued);
        match permits {
            Ok(Ok((active, admission))) if Instant::now() < deadline => {
                self.record(lane, started, None);
                Ok(GuestPermit {
                    admission: Some(admission),
                    _active: active,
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

struct GuestClaim(Arc<GuestSlots>, Uuid);

impl Drop for GuestClaim {
    fn drop(&mut self) {
        if let Ok(mut claims) = self.0.claims.lock() {
            claims.remove(&self.1);
        }
    }
}

pub(crate) struct GuestPermit {
    admission: Option<OwnedSemaphorePermit>,
    _active: OwnedSemaphorePermit,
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
