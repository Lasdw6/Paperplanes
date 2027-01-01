//! Closing, checking and retiring this server. The store owns every decision.
//! This module adds what only the node and the open connections can say.
use super::*;
use pp_api::elastic::{
    Admission, BlockReason, Blockers, DiskAtLeaseEnd, Outcome, Refusal, Retire, SetAdmission, State,
};
use pp_store::{ElasticCensus, ElasticOrder, ElasticReceipt, ElasticWitness};

const CENSUS_TIMEOUT: Duration = Duration::from_secs(20);
/// For the last check, which holds the store. The node was empty a moment ago.
const LOCK_TIMEOUT: Duration = Duration::from_secs(5);

/// Turns the feature on for one runtime process.
#[derive(Clone, Copy, Debug, Default)]
pub struct ElasticSwitch {
    pub enabled: bool,
    /// No lease on this server may end later than this.
    pub lease_deadline_ms: Option<u64>,
}

impl ElasticSwitch {
    /// Reads `PP_HOSTED_ELASTIC` and `PP_HOSTED_LEASE_DEADLINE`. A deadline
    /// that cannot be enforced stops the server from starting.
    pub fn from_env() -> Result<Self, RuntimeError> {
        let deadline = match std::env::var("PP_HOSTED_LEASE_DEADLINE") {
            Ok(value) => Some(value),
            Err(std::env::VarError::NotPresent) => None,
            Err(_) => return Err(RuntimeError::BadRequest("invalid hosted lease deadline")),
        };
        Self::parse(
            std::env::var("PP_HOSTED_ELASTIC").as_deref() == Ok("1"),
            deadline.as_deref(),
        )
    }

    fn parse(enabled: bool, deadline: Option<&str>) -> Result<Self, RuntimeError> {
        let lease_deadline_ms = deadline
            .map(|value| {
                hosted::parse_ms(value)
                    .filter(|deadline| enabled && *deadline != 0)
                    .ok_or(RuntimeError::BadRequest("invalid hosted lease deadline"))
            })
            .transpose()?;
        Ok(Self {
            enabled,
            lease_deadline_ms,
        })
    }
}

/// Identifies the runtime process and counts the connections it is serving.
pub(crate) struct ElasticCaller<'a> {
    pub instance: Uuid,
    pub boot_id: Uuid,
    pub connections: &'a dyn Fn() -> Result<u32, RuntimeError>,
}

impl Runtime {
    pub(crate) fn enable_elastic(
        &self,
        enrollment: &hosted::HostedEnrollment,
        switch: ElasticSwitch,
    ) -> Result<(), RuntimeError> {
        self.store()?.enable_elastic(
            &enrollment.account_id,
            &enrollment.host_id,
            switch.lease_deadline_ms,
        )?;
        Ok(())
    }

    pub(crate) fn elastic_state(&self) -> Result<State, RuntimeError> {
        self.require_storage()?;
        self.read_store()?
            .elastic_state()?
            .ok_or(RuntimeError::Conflict("server retirement is not enabled"))
    }

    pub(crate) fn disk_at_lease_end(&self, deadline: Instant) -> DiskAtLeaseEnd {
        if !self.release_hosted_disks.load(Ordering::Acquire) {
            return DiskAtLeaseEnd::Kept;
        }
        match self.node_census(false, deadline) {
            Ok((_, _, true, _)) => DiskAtLeaseEnd::DeletedAfterBackup,
            Ok((_, _, false, _)) => DiskAtLeaseEnd::Deleted,
            Err(_) => DiskAtLeaseEnd::Unknown,
        }
    }

    fn node_census(
        &self,
        lock: bool,
        deadline: Instant,
    ) -> Result<(Uuid, Uuid, bool, Blockers), RuntimeError> {
        let Backend::Node(node) = &self.backend else {
            return Err(VmmError::Driver("storage inventory needs a node".into()).into());
        };
        let remaining = deadline
            .saturating_duration_since(Instant::now())
            .min(CENSUS_TIMEOUT);
        if remaining.is_zero() {
            return Err(VmmError::GuestQueueTimeout.into());
        }
        let request = if lock {
            NodeRequest::RetirementLock {
                expires_at_us: pp_vmm::create_clock_us() + remaining.as_micros() as u64,
            }
        } else {
            NodeRequest::RetirementCensus
        };
        // An older node does not know this request, which is also a failure.
        match node.call_with_timeout(request, Some(remaining))? {
            NodeReply::RetirementCensus {
                boot_id,
                instance,
                backups,
                blockers,
            } => Ok((boot_id, instance, backups, blockers)),
            _ => Err(VmmError::Driver("unexpected node inventory response".into()).into()),
        }
    }

    /// Describes one moment. The node can start new work right after it, such
    /// as a backup or a wake, so by itself this only supports a receipt.
    /// Retirement asks again with `lock`, which stops new work.
    fn elastic_census(
        &self,
        lock: bool,
        caller: &ElasticCaller<'_>,
        deadline: Instant,
    ) -> Result<ElasticCensus, RuntimeError> {
        let (node_instance, backups, mut blockers) = match self.node_census(lock, deadline) {
            Ok((boot_id, instance, backups, blockers)) if boot_id == caller.boot_id => {
                (Some(instance), backups, blockers)
            }
            result => {
                if let Err(error) = result {
                    tracing::warn!(%error, "could not read the node storage inventory");
                }
                let mut blockers = Blockers::default();
                blockers.add(BlockReason::InventoryUnavailable, 1);
                (None, true, blockers)
            }
        };
        blockers.add(BlockReason::AccessActive, (caller.connections)()?);
        Ok(ElasticCensus {
            witness: ElasticWitness {
                boot_id: caller.boot_id,
                runtime_instance: caller.instance,
                node_instance,
            },
            blockers,
            backups,
        })
    }

    pub(crate) fn close_elastic(&self, order: &SetAdmission) -> Result<Outcome, RuntimeError> {
        let fingerprint = hosted::fingerprint(&("close", order))?;
        Ok(self.store()?.close_elastic(
            ElasticOrder {
                operation_id: &order.operation_id,
                fingerprint: &fingerprint,
            },
            order.epoch,
        )?)
    }

    pub(crate) fn open_elastic(
        &self,
        order: &SetAdmission,
        caller: &ElasticCaller<'_>,
        deadline: Instant,
    ) -> Result<Outcome, RuntimeError> {
        let fingerprint = hosted::fingerprint(&("open", order))?;
        let request = || ElasticOrder {
            operation_id: &order.operation_id,
            fingerprint: &fingerprint,
        };
        if let Some(outcome) = self.read_store()?.elastic_replay(&request())? {
            return Ok(outcome);
        }
        if pp_vmm::retained_cutover_held() {
            return Ok(Outcome::Refused {
                operation_id: order.operation_id.clone(),
                reason: Refusal::NotReady,
                blockers: Vec::new(),
            });
        }
        let census = self.elastic_census(false, caller, deadline)?;
        Ok(self
            .store()?
            .open_elastic(request(), order.epoch, &census, || {
                self.unlock_node(deadline)
            })?)
    }

    pub(crate) fn retire_elastic(
        &self,
        order: &Retire,
        caller: &ElasticCaller<'_>,
        deadline: Instant,
    ) -> Result<Outcome, RuntimeError> {
        let fingerprint = hosted::fingerprint(&("retire", order))?;
        let request = || ElasticOrder {
            operation_id: &order.operation_id,
            fingerprint: &fingerprint,
        };
        if let Some(outcome) = self.read_store()?.elastic_replay(&request())? {
            return Ok(outcome);
        }
        let census = self.elastic_census(false, caller, deadline)?;
        Ok(self
            .store()?
            .retire_elastic(request(), order.epoch, &order.receipt, &census, || {
                let deadline = deadline.min(Instant::now() + LOCK_TIMEOUT);
                self.elastic_census(true, caller, deadline).ok()
            })?)
    }

    fn unlock_node(&self, deadline: Instant) -> bool {
        let Backend::Node(node) = &self.backend else {
            return false;
        };
        let remaining = deadline
            .saturating_duration_since(Instant::now())
            .min(LOCK_TIMEOUT);
        !remaining.is_zero()
            && matches!(
                node.call_with_timeout(NodeRequest::RetirementUnlock, Some(remaining)),
                Ok(NodeReply::Ok)
            )
    }

    pub(crate) fn elastic_receipt(
        &self,
        epoch: u64,
        nonce: &str,
        expires_at_ms: u64,
        caller: &ElasticCaller<'_>,
        deadline: Instant,
    ) -> Result<(ElasticReceipt, ElasticWitness), RuntimeError> {
        let conflict = || RuntimeError::Conflict("admission epoch changed");
        let state = self.elastic_state()?;
        if state.epoch != epoch {
            return Err(conflict());
        }
        // A node that restarted after retirement began has to be locked again.
        let retiring = state.admission == Admission::Retiring;
        let census = self.elastic_census(retiring, caller, deadline)?;
        let receipt = self
            .store()?
            .issue_elastic_receipt(epoch, nonce, expires_at_ms, &census)?
            .ok_or_else(conflict)?;
        Ok((receipt, census.witness))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_deadline_that_cannot_be_enforced_stops_startup() {
        let off = ElasticSwitch::parse(false, None).unwrap();
        assert!(!off.enabled && off.lease_deadline_ms.is_none());
        let on = ElasticSwitch::parse(true, Some("2027-01-01T00:00:00Z")).unwrap();
        assert_eq!(on.lease_deadline_ms, Some(1_798_761_600_000));
        for (enabled, deadline) in [
            (false, "2027-01-01T00:00:00Z"),
            (true, ""),
            (true, "tomorrow"),
            (true, "2027-01-01T00:00:00+01:00"),
        ] {
            assert!(
                ElasticSwitch::parse(enabled, Some(deadline)).is_err(),
                "{enabled} {deadline}"
            );
        }
    }
}
