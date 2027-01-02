//! Refuses new work on a node that is about to be retired.
//!
//! A census alone can miss work that starts right after it. The runtime
//! therefore takes this lock inside the transaction that retires the server.
//! The lock is only held while the node is empty, on a server that is closed,
//! so one left behind by a crash has nothing to disturb. Opening the server or
//! restarting the node releases it.
use super::*;
use pp_api::elastic::{BlockReason, Blockers};

#[derive(Default)]
pub(super) struct RetirementGate {
    /// One inventory at a time decides whether the lock stays.
    inventory: Mutex<()>,
    state: Mutex<GateState>,
}

#[derive(Default)]
struct GateState {
    locked: bool,
    running: Blockers,
}

/// Work that has started. Dropped when it has ended, even if its caller left.
pub(super) struct Work {
    gate: Arc<RetirementGate>,
    reason: BlockReason,
}

impl Drop for Work {
    fn drop(&mut self) {
        self.gate.state().running.remove(self.reason);
    }
}

pub(super) struct Locked;

enum Kind {
    /// Reads, checks, and changes to records that hold no sandbox data.
    None,
    /// Can only take data away.
    Remove,
    /// Can put data here, or change data that is here.
    Change(BlockReason),
}

/// Every request is listed, so a new one has to be classified. Guest requests
/// are not work: they need a running machine, and that blocks by itself.
fn kind(request: &NodeRequest) -> Kind {
    use NodeRequest::*;
    match request {
        Create { .. } | HostedCreate { .. } | RestoreDisk { .. } | StartPlacement { .. } => {
            Kind::Change(BlockReason::UnfinishedCreate)
        }
        Backup {
            request: backup::Request::Capture { .. },
        } => Kind::Change(BlockReason::BackupUnfinished),
        SetPaused { .. }
        | IdleSleep { .. }
        | Sleep { .. }
        | Wake { .. }
        | SetHostedLease { .. }
        | Snapshot { .. }
        | Restore { .. }
        | KeepSleepingPlacement { .. } => Kind::Change(BlockReason::Unclassified),
        ReleaseHostedDisk {
            probe_only: true, ..
        } => Kind::None,
        Delete { .. }
        | DeletePlacement { .. }
        | SettlePlacement { .. }
        | SupersedePlacement { .. }
        | Retire { .. }
        | ReleaseHostedDisk { .. } => Kind::Remove,
        Describe
        | PlacementBoot
        | Inventory
        | RetirementCensus
        | RetirementLock { .. }
        | RetirementUnlock
        | Diagnostics
        | VerifyTypeApproval { .. }
        | CheckTypeProfile { .. }
        | AdmissionCapacity { .. }
        | ImageCheck { .. }
        | PlacementGivenUp { .. }
        | PlacementFinalSnapshot { .. }
        | WithdrawStart { .. }
        | Backup { .. }
        | SleepSupported
        | BeginIdleSleep
        | CancelIdleSleep { .. }
        | Power { .. }
        | Activity { .. }
        | HostedLeaseStatus { .. }
        | ConfirmHostedDiskMissing { .. } => Kind::None,
    }
}

impl RetirementGate {
    fn state(&self) -> std::sync::MutexGuard<'_, GateState> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn inventory(&self) -> std::sync::MutexGuard<'_, ()> {
        self.inventory
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// Counted from before the work starts, so an inventory either sees it or
    /// has already locked it out.
    pub(super) fn begin(self: &Arc<Self>, request: &NodeRequest) -> Result<Option<Work>, Locked> {
        let mut state = self.state();
        let reason = match kind(request) {
            Kind::None => return Ok(None),
            Kind::Remove => BlockReason::Deleting,
            Kind::Change(_) if state.locked => return Err(Locked),
            Kind::Change(reason) => reason,
        };
        state.running.add(reason, 1);
        drop(state);
        Ok(Some(Work {
            gate: Arc::clone(self),
            reason,
        }))
    }

    pub(super) fn running(&self) -> Blockers {
        self.state().running.clone()
    }

    /// Runs `census` with new work locked out, and stays locked if nothing
    /// was found.
    fn lock(
        &self,
        expires_at_us: u64,
        census: impl FnOnce() -> Result<Blockers, VmmError>,
    ) -> Result<Blockers, VmmError> {
        /// Restores the earlier state unless the inventory was empty.
        struct Undo<'a>(&'a RetirementGate, bool);
        impl Drop for Undo<'_> {
            fn drop(&mut self) {
                self.0.state().locked = self.1;
            }
        }
        let _inventory = self.inventory();
        // Whoever asked has given up, and may have released this node since.
        if create_clock_us() >= expires_at_us {
            return Err(driver_error("the lock request expired"));
        }
        let mut undo = Undo(self, std::mem::replace(&mut self.state().locked, true));
        let blockers = census()?;
        undo.1 |= blockers.is_empty();
        Ok(blockers)
    }

    fn unlock(&self) {
        let _inventory = self.inventory();
        self.state().locked = false;
    }
}

impl NodeState {
    fn retirement_blockers(&self) -> Result<Blockers, VmmError> {
        // Running work is counted before the disks it might still write, and
        // an upload is listed before the request that started it ends.
        let mut blockers = self.retirement.running();
        if let Some(backup) = &self.backup {
            blockers.merge(&backup.retirement_blockers().map_err(driver_error)?);
        }
        blockers.merge(&self.vmm.retirement_census()?);
        Ok(blockers)
    }

    /// With `lock_until_us`, the time by which the lock has to be taken, an empty
    /// answer also means that new work is refused.
    pub(super) fn retirement_census(
        &self,
        lock_until_us: Option<u64>,
    ) -> Result<NodeReply, VmmError> {
        let boot_id = self
            .vmm
            .placement_boot_id()
            .ok_or_else(|| driver_error("machine boot ID is unavailable"))?;
        let blockers = match lock_until_us {
            Some(expires) => self
                .retirement
                .lock(expires, || self.retirement_blockers())?,
            None => self.retirement_blockers()?,
        };
        Ok(NodeReply::RetirementCensus {
            boot_id,
            instance: self.instance,
            backups: self.backup.is_some(),
            blockers,
        })
    }

    pub(super) fn retirement_unlock(&self) -> NodeReply {
        self.retirement.unlock();
        NodeReply::Ok
    }
}

pub(super) fn refused(request: &NodeRequest) -> NodeReply {
    match request {
        NodeRequest::Backup { .. } => NodeReply::Backup(backup::Reply::Error(BackupError::Busy)),
        _ => NodeReply::Error("this server is being retired".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: Uuid = Uuid::from_u128(1);

    fn gate() -> Arc<RetirementGate> {
        Arc::default()
    }

    fn wake() -> NodeRequest {
        NodeRequest::Wake {
            id: ID,
            allow_memory_loss: false,
            management: false,
            generation: None,
        }
    }

    fn lock(gate: &RetirementGate) -> Blockers {
        gate.lock(u64::MAX, || Ok(gate.running())).unwrap()
    }

    #[test]
    fn an_empty_node_refuses_new_work_until_it_is_released() {
        let gate = gate();
        assert!(lock(&gate).is_empty());
        for _ in 0..2 {
            assert!(gate.begin(&wake()).is_err());
            assert!(gate.begin(&NodeRequest::Snapshot { id: ID }).is_err());
            // Removing and reading stay possible.
            assert!(matches!(
                gate.begin(&NodeRequest::Delete { id: ID }),
                Ok(Some(_))
            ));
            assert!(matches!(gate.begin(&NodeRequest::Inventory), Ok(None)));
            // A repeated lock changes nothing.
            assert!(lock(&gate).is_empty());
        }
        gate.unlock();
        assert!(gate.begin(&wake()).is_ok());
    }

    #[test]
    fn work_that_started_first_blocks_and_leaves_the_node_usable() {
        let gate = gate();
        let running = gate.begin(&wake()).ok().flatten().unwrap();
        assert_eq!(lock(&gate).count(BlockReason::Unclassified), 1);
        let second = gate.begin(&wake()).ok().flatten().unwrap();
        assert_eq!(gate.running().count(BlockReason::Unclassified), 2);
        drop((running, second));
        assert!(gate.running().is_empty());
        assert!(lock(&gate).is_empty());
    }

    #[test]
    fn work_is_refused_while_the_inventory_runs_and_a_failed_one_releases() {
        let gate = gate();
        let failed = gate.lock(u64::MAX, || {
            assert!(gate.begin(&wake()).is_err());
            Err(driver_error("inventory"))
        });
        assert!(failed.is_err());
        assert!(gate.begin(&wake()).is_ok());
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            gate.lock(u64::MAX, || panic!("inventory"))
        }));
        assert!(panicked.is_err());
        assert!(gate.begin(&wake()).is_ok());
        assert!(lock(&gate).is_empty());
    }

    #[test]
    fn a_request_that_arrives_late_does_not_lock_an_opened_server() {
        let gate = gate();
        let expires = create_clock_us() + 1_000;
        gate.unlock();
        std::thread::sleep(Duration::from_millis(2));
        let late = gate.lock(expires, || panic!("no inventory is needed"));
        assert!(late.is_err());
        assert!(gate.begin(&wake()).is_ok());
    }

    #[test]
    fn no_work_slips_between_the_inventory_and_the_lock() {
        let gate = gate();
        let started = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    while let Ok(work) = gate.begin(&wake()) {
                        started.fetch_add(1, Ordering::SeqCst);
                        drop(work);
                    }
                });
            }
            while !lock(&gate).is_empty() {}
            let before = started.load(Ordering::SeqCst);
            assert!(gate.running().is_empty());
            std::thread::sleep(Duration::from_millis(20));
            // A worker may still have to count what it began before the lock.
            assert!(started.load(Ordering::SeqCst) <= before + 4);
            assert!(gate.running().is_empty());
        });
    }
}
