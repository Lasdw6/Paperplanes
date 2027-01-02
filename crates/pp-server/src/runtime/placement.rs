use super::*;
use crate::backup::{HostedSource, SnapshotType};
use crate::node::PlacementSource;
use hosted::{HostedEnrollment, continuation, from_ms, identifier, parse_ms};
use pp_api::{hosted as wire, placement as wire_placement};
use pp_store::{HostedRecord, OrderSigner, PlacementAdmission};
use pp_vmm::{PlacementLease, VmLease};
use serde::Serialize;
use std::collections::{BTreeSet, HashMap};
use std::num::NonZeroU64;

const MAX_WIRE_INTEGER: u64 = 9_007_199_254_740_991;

/// Why orders did not start yet. Each reason is logged once for an order, because the
/// order comes again about every minute.
#[derive(Default)]
pub(crate) struct WaitingPlacements(HashMap<Uuid, (u64, BTreeSet<String>)>);

impl WaitingPlacements {
    /// Whether the reason is new for this order.
    fn note(&mut self, target: &wire::Target, reason: &str) -> bool {
        if self.0.len() >= 1_000 && !self.0.contains_key(&target.sandbox_id) {
            self.0.clear();
        }
        let (generation, reasons) = self.0.entry(target.sandbox_id).or_default();
        if *generation != target.generation {
            *generation = target.generation;
            reasons.clear();
        }
        reasons.len() < 20 && reasons.insert(reason.to_owned())
    }

    #[cfg(test)]
    pub(crate) fn reasons(&self, id: Uuid) -> Vec<String> {
        let reasons = self.0.get(&id).map(|(_, reasons)| reasons);
        reasons.into_iter().flatten().cloned().collect()
    }
}

/// Starts that were sent to the node and may still run there, by the ID of the sent order.
/// Each stays until the node answers, or until it cannot run any more.
#[derive(Default)]
pub(crate) struct SentStarts(HashMap<Uuid, SentStart>);

#[derive(Clone)]
struct SentStart {
    target: wire::Target,
    signer: Option<OrderSigner>,
    register_by_us: u64,
    expires_at_us: u64,
}

/// Whether the order may still change something. The caller keeps the store until it has
/// recorded the change, so that no revocation comes in between. Only tests have orders
/// without a signer.
fn signer_active(
    store: &Store,
    target: &wire::Target,
    signer: Option<&OrderSigner>,
) -> Result<bool, StoreError> {
    match signer {
        Some(signer) => store.order_signer_active(target, signer),
        None => Ok(cfg!(test)),
    }
}

fn require_signer(
    store: &Store,
    target: &wire::Target,
    signer: Option<&OrderSigner>,
) -> Result<(), RuntimeError> {
    if signer_active(store, target, signer)? {
        Ok(())
    } else {
        Err(RuntimeError::Forbidden("placement order denied"))
    }
}

/// How long a start without an answer waits for its order to come again. The Console repeats
/// it after the time of the order is over, and then only asks for the result.
const REPEAT_WAIT_MS: u64 = 10 * 60 * 1000;

#[derive(Serialize)]
pub(super) struct PlacementStart {
    pub target: wire::Target,
    previous: wire::Target,
    profile_id: String,
    profile_revision: String,
    source: wire_placement::Source,
    fence: wire_placement::Fence,
    #[serde(skip_serializing_if = "Option::is_none")]
    fallback: Option<wire_placement::SnapshotFallback>,
    #[serde(skip)]
    boot_id: Uuid,
    #[serde(skip)]
    signer: Option<OrderSigner>,
    revision: u64,
    expires_at_ms: u64,
    maximum_at_ms: u64,
}

pub(super) fn placement_conflict(error: StoreError) -> RuntimeError {
    match error {
        StoreError::PlacementConflict => {
            RuntimeError::Conflict("placement conflicts with local state")
        }
        error => error.into(),
    }
}

impl PlacementStart {
    /// What is left of it if it does not start, but its disk is here. The grant is for the
    /// case that it did start and only the answer got lost.
    pub(super) fn stopped(
        &self,
        enrollment: &HostedEnrollment,
        request: &wire::Create,
    ) -> Result<HostedRecord, RuntimeError> {
        let now = now_ms()?;
        Ok(HostedRecord {
            sandbox: wire::Sandbox {
                target: self.target.clone(),
                profile_id: request.profile_id.clone(),
                profile_revision: request.profile_revision.clone(),
                revision: self.revision,
                state: wire::SandboxState::Stopped,
                metadata: request.metadata.clone(),
                data_origin: enrollment.data_origin.clone(),
                observed_at: from_ms(now)?,
                lease: wire::Lease {
                    ready_at: from_ms(now.min(self.expires_at_ms))?,
                    expires_at: from_ms(self.expires_at_ms)?,
                    maximum_expires_at: from_ms(self.maximum_at_ms)?,
                },
            },
            grant: request
                .binding
                .clone()
                .map(|binding| {
                    Ok::<_, RuntimeError>(continuation(
                        enrollment,
                        self.target.clone(),
                        binding,
                        from_ms(self.expires_at_ms)?,
                    ))
                })
                .transpose()?,
            expires_at_ms: self.expires_at_ms,
            boot_id: Some(self.boot_id),
        })
    }

    pub(super) fn admission<'a>(
        &'a self,
        if_stopped: Option<&'a HostedRecord>,
        order_ends_at_ms: u64,
    ) -> PlacementAdmission<'a> {
        PlacementAdmission {
            target: &self.target,
            retained_predecessor: matches!(self.source, wire_placement::Source::RetainedDisk)
                .then_some(&self.previous),
            revision_floor: self.revision - 1,
            started_from: self.source.origin(),
            profile_id: &self.profile_id,
            profile_revision: &self.profile_revision,
            if_stopped,
            order_ends_at_ms,
        }
    }

    pub(super) fn check_placement_source(&self, store: &Store) -> Result<(), RuntimeError> {
        store
            .verify_placement_target(&self.previous)
            .map_err(placement_conflict)?;
        if let Some(proof) = &self.fallback {
            store
                .verify_placement_provenance(proof)
                .map_err(placement_conflict)?;
        }
        if matches!(self.source, wire_placement::Source::RetainedDisk)
            && let Some(previous) = store.hosted_record(&self.previous)?
            && (self.expires_at_ms > previous.expires_at_ms
                || !parse_ms(&previous.sandbox.lease.maximum_expires_at)
                    .is_some_and(|maximum| self.maximum_at_ms <= maximum))
        {
            return Err(RuntimeError::Conflict(
                "placement would extend the retained lease",
            ));
        }
        Ok(())
    }

    pub(super) fn expires_at_ms(&self) -> u64 {
        self.expires_at_ms
    }

    pub(super) fn valid_lease(&self, now: u64, maximum_seconds: u32) -> bool {
        now < self.expires_at_ms
            && self.expires_at_ms <= self.maximum_at_ms
            && self.maximum_at_ms <= now.saturating_add(u64::from(maximum_seconds) * 1000)
    }
}

fn valid_snapshot_source(
    snapshot: Uuid,
    generation: u64,
    predecessor: &wire::Target,
    fallback: Option<&wire_placement::SnapshotFallback>,
) -> bool {
    match fallback {
        None => generation == predecessor.generation,
        Some(proof) => {
            let Some(hops) = predecessor.generation.checked_sub(generation) else {
                return false;
            };
            generation != 0
                && (1..=32).contains(&hops)
                && proof.latest_confirmed_snapshot_id == snapshot
                && proof.snapshot_release.target.generation == generation
                && proof.snapshot_release.target.account_id == predecessor.account_id
                && proof.snapshot_release.target.sandbox_id == predecessor.sandbox_id
                && identifier(&proof.snapshot_release.target.host_id)
                && proof
                    .snapshot_release
                    .fence
                    .remote_evidence()
                    .is_some_and(identifier)
                && proof.superseded.len() as u64 == hops
                && proof
                    .superseded
                    .last()
                    .is_some_and(|last| last.target == *predecessor)
                && proof.superseded.iter().enumerate().all(|(index, item)| {
                    item.target.account_id == predecessor.account_id
                        && item.target.sandbox_id == predecessor.sandbox_id
                        && item.target.generation == generation + index as u64 + 1
                        && item.started_from.valid()
                        && identifier(&item.target.host_id)
                        && item.fence.remote_evidence().is_some_and(identifier)
                })
        }
    }
}

impl Runtime {
    pub(crate) fn placement_boot_id(&self) -> Option<Uuid> {
        let Backend::Node(node) = &self.backend else {
            return None;
        };
        node.placement_boot_id()
            .filter(|boot| crate::machine_boot_id() == Some(*boot))
    }

    pub(crate) fn place(
        &self,
        enrollment: &HostedEnrollment,
        claims: wire_placement::Claims<wire_placement::Place>,
        budget: wire::Budget,
        deadline: Instant,
        signer: Option<OrderSigner>,
    ) -> Result<wire::CreateOutcome, RuntimeError> {
        self.require_storage()?;
        if pp_vmm::retained_cutover_held() {
            return Err(RuntimeError::Driver(VmmError::SleepBusy));
        }
        let wire_placement::Claims {
            target,
            boot_id,
            order,
            ..
        } = claims;
        let previous = order.predecessor;
        if !enrollment.owns(&target.account_id, &target.host_id)
            || previous.account_id != target.account_id
            || previous.sandbox_id != target.sandbox_id
            || target.sandbox_id.is_nil()
            || previous.generation == 0
            || previous.generation.checked_add(1) != Some(target.generation)
            || target.generation > MAX_WIRE_INTEGER
            || order.revision_floor >= MAX_WIRE_INTEGER
            || !identifier(&previous.host_id)
            || !identifier(&order.operation_id)
            || !identifier(&order.profile_id)
            || !identifier(&order.profile_revision)
        {
            return Err(RuntimeError::BadRequest("invalid hosted placement"));
        }
        if crate::machine_boot_id() != Some(boot_id) {
            return Err(VmmError::BootConfirmationRequired.into());
        }
        let snapshot = match (&order.source, &order.fence) {
            (wire_placement::Source::RetainedDisk, wire_placement::Fence::LocalRetainedDisk)
                if previous.host_id == target.host_id && order.fallback.is_none() =>
            {
                None
            }
            (
                wire_placement::Source::Snapshot {
                    snapshot_id,
                    generation,
                },
                fence,
            ) if (previous.host_id != target.host_id || order.fallback.is_some())
                && !snapshot_id.is_nil()
                && fence.remote_evidence().is_some_and(identifier)
                && valid_snapshot_source(
                    *snapshot_id,
                    *generation,
                    &previous,
                    order.fallback.as_ref(),
                ) =>
            {
                Some(backup::SnapshotSource {
                    snapshot_id: *snapshot_id,
                    sandbox_id: target.sandbox_id,
                    profile_revision: None,
                })
            }
            _ => {
                return Err(RuntimeError::BadRequest(
                    "placement does not prove its predecessor is fenced",
                ));
            }
        };
        let expires_at_ms = parse_ms(&order.lease_expires_at)
            .ok_or(RuntimeError::BadRequest("invalid placement lease"))?;
        let maximum_at_ms = parse_ms(&order.lease_maximum_at)
            .ok_or(RuntimeError::BadRequest("invalid placement lease limit"))?;

        let placement = PlacementStart {
            target: target.clone(),
            previous,
            profile_id: order.profile_id.clone(),
            profile_revision: order.profile_revision.clone(),
            source: order.source,
            fence: order.fence,
            fallback: order.fallback,
            boot_id,
            signer,
            revision: order.revision_floor + 1,
            expires_at_ms,
            maximum_at_ms,
        };
        let request = wire::Create {
            attempt: wire::Attempt {
                account_id: target.account_id,
                host_id: target.host_id,
                attempt_key: order.operation_id.clone(),
                operation_id: order.operation_id,
            },
            budget,
            profile_id: order.profile_id,
            profile_revision: order.profile_revision,
            timeout_seconds: None,
            metadata: order.metadata,
            binding: order.binding,
        };
        let outcome =
            self.hosted_create_inner(enrollment, request, snapshot, deadline, Some(&placement))?;
        if !matches!(outcome, wire::CreateOutcome::Pending { .. }) {
            self.waiting_placements()
                .0
                .remove(&placement.target.sandbox_id);
        }
        Ok(outcome)
    }

    pub(crate) fn waiting_placements(&self) -> std::sync::MutexGuard<'_, WaitingPlacements> {
        self.waiting_placements
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    fn sent_starts(&self) -> std::sync::MutexGuard<'_, SentStarts> {
        self.sent_starts
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// Call this after a signer may have lost its rights, without the store. Its starts that
    /// still run are stopped. Other orders ask for their signer before they take effect.
    /// After an error, call it again.
    pub(crate) fn withdraw_orders(&self) -> Result<(), RuntimeError> {
        let Backend::Node(node) = &self.backend else {
            return Ok(());
        };
        let sent: Vec<_> = {
            let now = pp_vmm::create_clock_us();
            let mut sent = self.sent_starts();
            sent.0.retain(|_, start| start.expires_at_us > now);
            let starts = sent.0.iter();
            starts
                .map(|(order, start)| (*order, start.clone()))
                .collect()
        };
        let mut failed = None;
        for (order, start) in sent {
            if signer_active(&*self.read_store()?, &start.target, start.signer.as_ref())? {
                continue;
            }
            let id = start.target.sandbox_id;
            tracing::warn!(sandbox = %id, "stopping a start because its signer was revoked");
            let request = NodeRequest::WithdrawStart {
                id,
                order,
                register_by_us: start.register_by_us,
            };
            // If it starts anyway, it gets no grant.
            if let Err(error) = node.call_with_timeout(request, Some(Duration::from_secs(3))) {
                tracing::warn!(sandbox = %id, %error, "could not stop the start of a revoked signer");
                failed = Some(error);
            }
        }
        failed.map_or(Ok(()), |error| Err(error.into()))
    }

    pub(super) fn launch_placement(
        &self,
        enrollment: &HostedEnrollment,
        request: wire::Create,
        placement: &PlacementStart,
        profile: &Profile,
        versioned: bool,
        deadline: Instant,
    ) -> Result<wire::CreateOutcome, RuntimeError> {
        let Backend::Node(node) = &self.backend else {
            return Err(RuntimeError::Conflict("placement requires a node"));
        };
        let id = placement.target.sandbox_id;
        let register_by_us = node.create_deadline_us();
        let pending = |reason: &str| {
            if self.waiting_placements().note(&placement.target, reason) {
                tracing::warn!(sandbox = %id, generation = placement.target.generation, reason,
                    "a start order has no final answer yet");
            }
            wire::CreateOutcome::Pending {
                attempt: request.attempt.clone(),
            }
        };
        const FENCED: &str = "the sandbox was given up here in the meantime";
        let sent = Uuid::new_v4();
        let expires_at_us = {
            let store = self.store()?;
            if !signer_active(&store, &placement.target, placement.signer.as_ref())? {
                return Ok(pending("the key that signed the order was revoked"));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            store.repeat_placement_order(
                &placement.target,
                now_ms()?.saturating_add(left.as_millis() as u64),
                placement.signer.as_ref(),
            )?;
            if store.placement_fenced(&placement.target)? {
                return Ok(pending(FENCED));
            }
            if left.is_zero() {
                return Ok(pending("the time of the order was over before the start"));
            }
            let expires_at_us = node.bounded_restore_deadline_us(left);
            // While the store is locked, so that a revocation after this finds it here.
            let start = SentStart {
                target: placement.target.clone(),
                signer: placement.signer.clone(),
                register_by_us,
                expires_at_us,
            };
            self.sent_starts().0.insert(sent, start);
            expires_at_us
        };
        let source = match placement.source {
            wire_placement::Source::Snapshot {
                snapshot_id,
                generation,
            } => PlacementSource::Snapshot {
                id: snapshot_id,
                generation: NonZeroU64::new(generation).expect("validated source"),
                hosted: Box::new(HostedSource {
                    account_id: enrollment.account_id.clone(),
                    sandbox_id: id,
                    sandbox_type: versioned.then(|| SnapshotType {
                        id: request.profile_id.clone(),
                        revision: request.profile_revision.clone(),
                    }),
                    revision_switch: None,
                    host_id: Some(enrollment.host_id.clone()),
                }),
            },
            wire_placement::Source::RetainedDisk => PlacementSource::RetainedDisk,
        };
        let result = node.call(NodeRequest::StartPlacement {
            id,
            order: sent,
            source,
            profile: Box::new(profile.clone()),
            lease: PlacementLease {
                generation: placement.target.generation,
                boot_id: placement.boot_id,
                lease: VmLease {
                    revision: placement.revision,
                    expires_at_ms: placement.expires_at_ms,
                },
                maximum_expires_at_ms: placement.maximum_at_ms,
            },
            register_by_us,
            expires_at_us,
        });
        // Without an answer it may still run.
        if result.is_ok() {
            self.sent_starts().0.remove(&sent);
        }
        let (ready_at, stopped, retained, reason) = match result {
            Ok(NodeReply::HostedReady { ready_at_ms }) => (ready_at_ms, false, true, None),
            Ok(NodeReply::PlacementUnreadableSnapshot { snapshot_id }) => {
                let mut store = self.store()?;
                if store.placement_fenced(&placement.target)? {
                    return Ok(pending(FENCED));
                }
                return store
                    .fail_hosted(
                        id,
                        &format!("unreadable_snapshot:{snapshot_id}"),
                        from_ms(now_ms()?)?,
                    )?
                    .ok_or(RuntimeError::Conflict("placement reservation disappeared"));
            }
            Ok(NodeReply::PlacementNewerSnapshot { snapshot_id }) => {
                let mut store = self.store()?;
                if store.placement_fenced(&placement.target)? {
                    return Ok(pending(FENCED));
                }
                return store
                    .fail_hosted(
                        id,
                        &format!("newer_snapshot:{snapshot_id}"),
                        from_ms(now_ms()?)?,
                    )?
                    .ok_or(RuntimeError::Conflict("placement reservation disappeared"));
            }
            Ok(NodeReply::PlacementStopped { retained, reason }) => (
                now_ms()?.min(placement.expires_at_ms),
                true,
                retained,
                reason,
            ),
            Ok(NodeReply::PlacementWaits { reason }) => return Ok(pending(&reason)),
            Ok(NodeReply::SleepBusy) | Err(VmmError::SleepBusy) => {
                return Ok(pending("the node still works on this sandbox"));
            }
            Ok(NodeReply::RegistrationExpired) => {
                return Ok(pending("the node got the order too late"));
            }
            Ok(_) => return Ok(pending("the node gave an unexpected answer")),
            Err(error) => return Ok(pending(&error.to_string())),
        };
        let mut store = self.store()?;
        if store.placement_fenced(&placement.target)? {
            return Ok(pending(FENCED));
        }
        let reason = reason.as_deref().unwrap_or("placement_interrupted");
        if stopped && !retained {
            return store
                .fail_hosted(id, reason, from_ms(now_ms()?)?)?
                .ok_or(RuntimeError::Conflict("placement reservation disappeared"));
        }
        let target = placement.target.clone();
        let grant = if !stopped {
            let expires_at = from_ms(placement.expires_at_ms)?;
            request
                .binding
                .map(|binding| continuation(enrollment, target.clone(), binding, expires_at))
        } else {
            None
        };
        // A revocation can arrive during the restore. Publish the disk without
        // access if it did, just as a customer without a binding has no grant.
        let signed = signer_active(&store, &placement.target, placement.signer.as_ref())?;
        let grant = match grant {
            Some(grant) if signed && !store.hosted_grant_revoked(&grant, None)? => Some(grant),
            _ => None,
        };
        let record = HostedRecord {
            sandbox: wire::Sandbox {
                target,
                profile_id: request.profile_id,
                profile_revision: request.profile_revision,
                revision: placement.revision,
                state: if stopped {
                    wire::SandboxState::Stopped
                } else {
                    wire::SandboxState::Running
                },
                metadata: request.metadata,
                data_origin: enrollment.data_origin.clone(),
                observed_at: from_ms(now_ms()?)?,
                lease: wire::Lease {
                    ready_at: from_ms(ready_at)?,
                    expires_at: from_ms(placement.expires_at_ms)?,
                    maximum_expires_at: from_ms(placement.maximum_at_ms)?,
                },
            },
            grant,
            expires_at_ms: placement.expires_at_ms,
            boot_id: Some(placement.boot_id),
        };
        if stopped {
            Ok(store.publish_stopped_placement(&request.attempt, &record, reason)?)
        } else {
            self.idle_sleep.track(&store, id, true);
            Ok(store.publish_hosted(&request.attempt, &record)?)
        }
    }

    /// Nobody sends the order of such a start again, so it would keep its room forever. The
    /// caller holds the sandbox lock, so no order runs.
    pub(super) fn settle_unanswered_placement(&self, id: Uuid) -> Result<(), RuntimeError> {
        let now = now_ms()?;
        let (attempt, mut record, signer) = {
            let store = self.read_store()?;
            let ended_by = now.saturating_sub(REPEAT_WAIT_MS);
            let Some(found) = store.unanswered_placement(id, now, ended_by)? else {
                return Ok(());
            };
            if store.placement_fenced(&found.1.sandbox.target)? {
                return Ok(());
            }
            found
        };
        let target = record.sandbox.target.clone();
        let reply = self.backend.call(NodeRequest::SettlePlacement {
            id,
            generation: target.generation,
        });
        // Without one of these answers the node does not know what is there. So its room
        // stays taken, and the next pass asks again.
        let (retained, reason) = match reply {
            Ok(NodeReply::PlacementRuns {
                ready_at_ms,
                boot_id,
            }) => {
                // The order is from the boot that it first came to. A later boot can have
                // started it.
                record.boot_id = Some(boot_id);
                return self.publish_started_placement(&attempt, record, signer, ready_at_ms);
            }
            Ok(NodeReply::PlacementStopped { retained, reason }) => (
                retained,
                reason.unwrap_or_else(|| "placement_interrupted".into()),
            ),
            Ok(NodeReply::PlacementNewerSnapshot { snapshot_id }) => {
                (false, format!("newer_snapshot:{snapshot_id}"))
            }
            Ok(NodeReply::PlacementUnreadableSnapshot { snapshot_id }) => {
                (false, format!("unreadable_snapshot:{snapshot_id}"))
            }
            // Its last start has not ended yet.
            Ok(NodeReply::SleepBusy) | Err(RuntimeError::Driver(VmmError::SleepBusy)) => {
                return Ok(());
            }
            Ok(_) => {
                return Err(VmmError::Driver("unexpected placement settlement".into()).into());
            }
            Err(error) => return Err(error.into()),
        };
        let mut store = self.store()?;
        if store.placement_fenced(&target)? {
            return Ok(());
        }
        if retained {
            record.grant = None;
            record.sandbox.observed_at = from_ms(now)?;
            record.sandbox.lease.ready_at = from_ms(now.min(record.expires_at_ms))?;
            store.publish_stopped_placement(&attempt, &record, &reason)?;
        } else {
            store.fail_hosted(id, &reason, from_ms(now)?)?;
        }
        drop(store);
        self.waiting_placements().0.remove(&id);
        tracing::warn!(sandbox = %id, generation = target.generation, retained, reason,
            "ended a start because its order did not come again");
        Ok(())
    }

    /// It did start, but nobody got the answer.
    fn publish_started_placement(
        &self,
        attempt: &wire::Attempt,
        mut record: HostedRecord,
        signer: Option<OrderSigner>,
        ready_at_ms: u64,
    ) -> Result<(), RuntimeError> {
        let id = record.sandbox.target.sandbox_id;
        let mut store = self.store()?;
        if store.placement_fenced(&record.sandbox.target)? {
            return Ok(());
        }
        // As for every start, a grant that was revoked in the meantime is left out, and
        // also one whose order has no valid signer any more.
        let signed = signer_active(&store, &record.sandbox.target, signer.as_ref())?;
        record.grant = match record.grant.take() {
            Some(grant) if signed && !store.hosted_grant_revoked(&grant, None)? => Some(grant),
            _ => None,
        };
        record.sandbox.state = wire::SandboxState::Running;
        record.sandbox.observed_at = from_ms(now_ms()?)?;
        record.sandbox.lease.ready_at = from_ms(ready_at_ms)?;
        self.idle_sleep.track(&store, id, true);
        store.publish_hosted(attempt, &record)?;
        drop(store);
        self.waiting_placements().0.remove(&id);
        tracing::warn!(sandbox = %id, "recorded a start whose answer got lost");
        Ok(())
    }

    pub(crate) fn confirm_placement(
        &self,
        target: &wire::Target,
        boot_id: Uuid,
        signer: Option<&OrderSigner>,
    ) -> Result<(), RuntimeError> {
        let lock = self.sandbox_lock(target.sandbox_id, "confirm_placement")?;
        let _guard = lock.lock().map_err(|_| RuntimeError::Poisoned)?;
        self.require_storage()?;
        if crate::machine_boot_id() != Some(boot_id) {
            return Err(VmmError::BootConfirmationRequired.into());
        }
        let record = self
            .read_store()?
            .hosted_record(target)?
            .ok_or(RuntimeError::NotFound("sandbox not found"))?;
        if self.read_store()?.placement_fenced(target)? {
            return Err(RuntimeError::Conflict("placement is fenced"));
        }
        let deadline = Instant::now() + Duration::from_secs(15);
        // The node may have released it while its answer was lost.
        if self.placement_given_up(target, deadline)?.is_some() {
            return Err(RuntimeError::Conflict("placement is fenced"));
        }
        if record.boot_id != Some(boot_id) && record.sandbox.state == wire::SandboxState::Running {
            // A previous boot's memory can never be used, but its disk can. The
            // sandbox stays asleep, or counts as asleep if it was awake, and its
            // next request starts it. Without a disk ready here it is retired, and
            // starting it again requires a new placement order.
            require_signer(&*self.store()?, target, signer)?;
            if !self.keep_sleeping_placement(&record, deadline)? {
                self.stop_placement(target, None, deadline)?;
            }
        }
        let store = self.store()?;
        require_signer(&store, target, signer)?;
        if !store.confirm_placement(target, boot_id)? {
            return Err(RuntimeError::Conflict("placement is fenced"));
        }
        Ok(())
    }

    /// After a reboot, moves the sandboxes of a control plane that never sent an
    /// order to this boot. It cannot have started them elsewhere, and it would never
    /// confirm them. They stay asleep until a request comes.
    pub(crate) fn confirm_unordered_placements(&self) -> Result<(), RuntimeError> {
        if !self.has_hosted() || pp_vmm::retained_cutover_held() {
            return Ok(());
        }
        let Some(boot_id) = crate::machine_boot_id() else {
            return Ok(());
        };
        // Taken before the loop, which must not hold the store while it works.
        let waiting = self.read_store()?.unconfirmed_placements(boot_id)?;
        for target in waiting {
            let id = target.sandbox_id;
            let lock = self.sandbox_lock(id, "confirm_unordered")?;
            let Ok(_guard) = lock.try_lock() else {
                continue;
            };
            if let Err(error) = self.confirm_unordered(&target, boot_id) {
                self.handle_reconciliation_error(id, error)?;
            }
        }
        Ok(())
    }

    fn confirm_unordered(&self, target: &wire::Target, boot_id: Uuid) -> Result<(), RuntimeError> {
        let record = {
            let store = self.read_store()?;
            if store.boot_confirmation_required(&target.account_id, &target.host_id)?
                || store.placement_fenced(target)?
            {
                return Ok(());
            }
            store.hosted_record(target)?
        };
        let Some(record) = record.filter(|record| {
            record.sandbox.state == wire::SandboxState::Running && !placement_boot_current(record)
        }) else {
            return Ok(());
        };
        if self.keep_sleeping_placement(&record, Instant::now() + Duration::from_secs(5))? {
            // An order that arrived meanwhile decides instead.
            self.store()?.confirm_unordered_placement(target, boot_id)?;
            return Ok(());
        }
        // Its lease ended, or no disk is ready to start here.
        self.observe_hosted_stop(target.sandbox_id)
    }

    pub(crate) fn supersede_placement(
        &self,
        target: &wire::Target,
        successor: &wire::Target,
        accept_disk_gap: Option<Uuid>,
        deadline: Instant,
        signer: Option<&OrderSigner>,
    ) -> Result<Released, RuntimeError> {
        let lock = self.sandbox_lock(target.sandbox_id, "supersede_placement")?;
        let _guard = lock.lock().map_err(|_| RuntimeError::Poisoned)?;
        self.require_storage()?;
        let id = target.sandbox_id;
        let store = self.store()?;
        if !store.placement_retirement_confirmed(target, successor)? {
            let local = store.hosted_target(id)?.or(store.pending_placement(id)?);
            if local.as_ref().is_some_and(|current| {
                current.account_id != target.account_id
                    || current.host_id != target.host_id
                    || current.generation > target.generation
            }) {
                return Err(RuntimeError::Conflict(
                    "placement conflicts with local state",
                ));
            }
            if let Some((sandbox, _)) = store.sandbox(id)? {
                ensure_unprotected(&sandbox)?;
                if local.is_none() {
                    return Err(RuntimeError::Conflict(
                        "placement conflicts with local state",
                    ));
                }
            }
            let earlier = local
                .as_ref()
                .filter(|current| current.generation < target.generation);
            if !store.placement_can_be_superseded(target, successor)? {
                return Err(placement_conflict(StoreError::PlacementConflict));
            }
            // A release that has taken effect still ends. Any other one changes nothing
            // without a valid signer.
            if !store.placement_release_recorded(target, successor)? {
                require_signer(&store, target, signer)?;
            }
            drop(store);

            let release = match self.prepare_release(
                target,
                successor,
                local.as_ref(),
                accept_disk_gap,
                deadline,
            )? {
                Ok(release) => release,
                Err(refusal) => return Ok(Released::NotBackedUp(refusal)),
            };
            // The last backup can take long. The key may have been revoked meanwhile.
            {
                let store = self.store()?;
                if !store.placement_release_recorded(target, successor)? {
                    require_signer(&store, target, signer)?;
                }
            }
            // The node decides before anything is written here, because a wake does not
            // take this lock. It refuses a sandbox that is awake, and it keeps its own
            // fence, so an answer that got lost is settled by the same order.
            // It also rules out a local VM whose placement receipt was lost or whose
            // registration was delayed.
            let saved = self
                .stop_placement(target, Some(&release), deadline)
                .map_err(|error| match error {
                    RuntimeError::Driver(VmmError::PlacementAwake) => error,
                    error => {
                        tracing::warn!(sandbox=%id, ?error, "placement retirement was not confirmed");
                        RuntimeError::Backup(pp_api::BackupError::Busy)
                    }
                })?;
            let mut store = self.store()?;
            store.save_released_disk(target, saved.unwrap_or(release).disk)?;
            store
                .supersede_placement(target, successor, earlier)
                .map_err(placement_conflict)?;
        } else {
            drop(store);
        }
        drop(_guard);
        let final_snapshot = self.placement_final_snapshot(target, deadline);
        Ok(Released::To(self.with_last_disk(
            target,
            final_snapshot,
            deadline,
        )?))
    }

    pub(super) fn placement_final_snapshot(
        &self,
        target: &wire::Target,
        deadline: Instant,
    ) -> wire_placement::FinalSnapshot {
        use wire_placement::FinalSnapshot;

        let unknown = |reason: &str| FinalSnapshot::Unknown {
            reason: reason.into(),
        };
        let Backend::Node(node) = &self.backend else {
            return unknown("storage_unavailable");
        };
        let timeout = deadline.saturating_duration_since(Instant::now());
        // Leave time to return the confirmed stop even if the lookup runs out of budget.
        let Some(work) = timeout.checked_sub(Duration::from_millis(100)) else {
            return unknown("deadline");
        };
        let result = node.call_with_timeout(
            NodeRequest::PlacementFinalSnapshot {
                id: target.sandbox_id,
                generation: target.generation,
                deadline_us: pp_vmm::create_clock_us().saturating_add(work.as_micros() as u64),
            },
            Some(timeout),
        );
        match result {
            Ok(NodeReply::PlacementFinalSnapshot(snapshot)) => snapshot,
            _ if Instant::now() >= deadline => unknown("deadline"),
            other => {
                tracing::warn!(sandbox=%target.sandbox_id, error=?other.err(), "placement snapshot lookup did not reply");
                unknown("storage_unavailable")
            }
        }
    }

    fn keep_sleeping_placement(
        &self,
        record: &HostedRecord,
        deadline: Instant,
    ) -> Result<bool, RuntimeError> {
        let Backend::Node(node) = &self.backend else {
            return Ok(false);
        };
        let id = record.sandbox.target.sandbox_id;
        let request = NodeRequest::KeepSleepingPlacement {
            id,
            kept: pp_vmm::KeptPlacement {
                generation: record.sandbox.target.generation,
                lease_maximum_ms: parse_ms(&record.sandbox.lease.maximum_expires_at),
                on_wake: self.read_store()?.sandbox_on_wake(id)?,
            },
        };
        match node.call_with_timeout(
            request,
            Some(deadline.saturating_duration_since(Instant::now())),
        ) {
            Ok(NodeReply::PlacementKept { asleep }) => Ok(asleep),
            // An older node does not know this request, so it cannot say whether
            // the sandbox is asleep. Stopping it could stop a sleeper. The
            // confirmation succeeds once both services run the same release.
            Err(VmmError::SleepUnavailable) => Err(RuntimeError::NodeOutdated),
            Err(error) => Err(error.into()),
            Ok(_) => Err(RuntimeError::Conflict(
                "node did not confirm the sleeping placement",
            )),
        }
    }

    /// A release whose answer got lost is known to the node only. Save it before a
    /// delete, which removes it there. Then the same release can still be answered.
    pub(super) fn settle_release(&self, target: &wire::Target) -> Result<(), RuntimeError> {
        {
            let store = self.read_store()?;
            // Without a signed order, nothing was ever released here.
            if !store.boot_confirmation_required(&target.account_id, &target.host_id)?
                || store.placement_superseded(target)?
            {
                return Ok(());
            }
        }
        let Some(pp_vmm::GivenUp {
            released: Some(release),
        }) = self.placement_given_up(target, Instant::now() + Duration::from_secs(5))?
        else {
            return Ok(());
        };
        let successor = wire::Target {
            host_id: release.host_id,
            generation: target.generation + 1,
            ..target.clone()
        };
        let mut store = self.store()?;
        store.save_released_disk(target, release.disk)?;
        store
            .supersede_placement(target, &successor, None)
            .map_err(placement_conflict)
    }

    pub(super) fn placement_given_up(
        &self,
        target: &wire::Target,
        deadline: Instant,
    ) -> Result<Option<pp_vmm::GivenUp>, RuntimeError> {
        let Backend::Node(node) = &self.backend else {
            return Ok(None);
        };
        match node.call_with_timeout(
            NodeRequest::PlacementGivenUp {
                id: target.sandbox_id,
                generation: target.generation,
            },
            Some(deadline.saturating_duration_since(Instant::now())),
        )? {
            NodeReply::PlacementGivenUp(given_up) => Ok(given_up),
            _ => Err(RuntimeError::Conflict(
                "node did not answer for the placement",
            )),
        }
    }

    /// Refused by the node if the sandbox is awake. Returns the release that the node has
    /// saved, which is the first one.
    fn stop_placement(
        &self,
        target: &wire::Target,
        release: Option<&pp_vmm::Release>,
        deadline: Instant,
    ) -> Result<Option<pp_vmm::Release>, RuntimeError> {
        let id = target.sandbox_id;
        if pp_vmm::retained_cutover_held() {
            return Err(RuntimeError::Driver(VmmError::SleepBusy));
        }
        let Backend::Node(node) = &self.backend else {
            return Err(RuntimeError::Backup(pp_api::BackupError::Busy));
        };
        let timeout = deadline.saturating_duration_since(Instant::now());
        if timeout.is_zero() {
            return Err(RuntimeError::Backup(pp_api::BackupError::Busy));
        }
        match node.call_with_timeout(
            NodeRequest::SupersedePlacement {
                id,
                generation: target.generation,
                deadline_us: pp_vmm::create_clock_us().saturating_add(timeout.as_micros() as u64),
                release: release.cloned(),
            },
            Some(timeout),
        )? {
            NodeReply::PlacementRetired {
                stopped_current,
                release,
            } => {
                if stopped_current {
                    self.mark_sandbox_dead(id)?;
                }
                Ok(release)
            }
            _ => Err(RuntimeError::Conflict(
                "node did not confirm placement retirement",
            )),
        }
    }

    pub(crate) fn require_placement_boot(&self, target: &wire::Target) -> Result<(), RuntimeError> {
        let store = self.read_store()?;
        let record = store
            .hosted_record(target)?
            .ok_or(RuntimeError::NotFound("sandbox not found"))?;
        if store.placement_fenced(target)? {
            return Err(RuntimeError::Conflict("placement is fenced"));
        }
        if !placement_boot_current(&record) {
            return Err(VmmError::BootConfirmationRequired.into());
        }
        Ok(())
    }
}

/// Whether this copy is known to be the current one. A control plane that never sent
/// an order cannot have another.
pub(crate) fn placement_confirmed(
    store: &pp_store::Store,
    record: &HostedRecord,
) -> Result<bool, RuntimeError> {
    let target = &record.sandbox.target;
    Ok(placement_boot_current(record)
        || !store.boot_confirmation_required(&target.account_id, &target.host_id)?)
}

pub(crate) fn placement_boot_current(record: &HostedRecord) -> bool {
    match record.boot_id {
        Some(boot) => crate::machine_boot_id() == Some(boot),
        None => !cfg!(target_os = "linux") && record.sandbox.target.generation == 1,
    }
}
