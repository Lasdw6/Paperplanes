use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use pp_api::hosted as wire;
use pp_store::{
    HostedAdmission, HostedLeaseChange, HostedLimits, HostedMutation, HostedReceipt, HostedRecord,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

const GENERATION: u64 = 1;
const MIB: u64 = 1024 * 1024;

#[derive(Serialize)]
pub(crate) struct ReclaimCapacity {
    pub eligible_disk_bytes: u64,
    pub retained_disk_limit_bytes: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostedEnrollment {
    pub account_id: String,
    pub host_id: String,
    pub data_origin: String,
    pub trust_root_id: String,
    pub profiles: BTreeMap<String, HostedProfile>,
    #[serde(default = "default_disk_limit_mib")]
    pub retained_disk_limit_mib: NonZeroU32,
    #[serde(skip)]
    pub reclaim_finished_sandboxes: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostedProfile {
    pub revision: String,
    pub lease: wire::LeasePolicy,
}

const MAX_RECLAIM_VICTIMS: usize = 256;

fn reclaim_capacity_error() -> RuntimeError {
    RuntimeError::Capacity(CapacityDetails {
        scope: CapacityScope::Host,
        limit: 0,
        current: 0,
        resource: Some("disk".into()),
    })
}

fn default_disk_limit_mib() -> NonZeroU32 {
    NonZeroU32::new(500 * 1024).expect("positive disk quota")
}

impl HostedEnrollment {
    pub fn validate(&self) -> Result<(), RuntimeError> {
        let origin = self.data_origin.parse::<axum::http::Uri>().ok();
        if !identifier(&self.account_id)
            || !identifier(&self.host_id)
            || !identifier(&self.trust_root_id)
            || !origin.is_some_and(|origin| {
                origin.scheme_str() == Some("https")
                    && origin.path() == "/"
                    && origin.query().is_none()
                    && origin.authority().is_some_and(|a| {
                        !a.as_str().contains('@') && a.as_str() == a.as_str().to_ascii_lowercase()
                    })
                    && !self.data_origin.ends_with('/')
            })
            || self.profiles.is_empty()
            || self.profiles.iter().any(|(id, profile)| {
                !identifier(id)
                    || !identifier(&profile.revision)
                    || profile.lease.default_seconds == 0
                    || profile.lease.default_seconds > profile.lease.maximum_seconds
            })
        {
            return Err(RuntimeError::BadRequest("invalid hosted enrollment"));
        }
        Ok(())
    }

    pub(crate) fn owns(&self, account: &str, host: &str) -> bool {
        self.account_id == account && self.host_id == host
    }

    pub(crate) fn target(&self, id: Uuid) -> wire::Target {
        wire::Target {
            account_id: self.account_id.clone(),
            host_id: self.host_id.clone(),
            sandbox_id: id,
            generation: GENERATION,
        }
    }
}

pub(crate) fn identifier(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-._".contains(&byte))
}

fn metadata_valid(metadata: &BTreeMap<String, String>) -> bool {
    metadata.len() <= 32
        && !metadata.contains_key(PROTECTED_LABEL)
        && metadata.iter().all(|(key, value)| {
            key.len() <= 64
                && identifier(key)
                && key
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-._".contains(&byte))
                && value.chars().count() <= 256
        })
}

pub(crate) fn from_ms(ms: u64) -> Result<String, RuntimeError> {
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
        .map_err(|_| RuntimeError::Clock)?
        .format(&Rfc3339)
        .map_err(|_| RuntimeError::Clock)
}

pub(crate) fn parse_ms(timestamp: &str) -> Option<u64> {
    let date = OffsetDateTime::parse(timestamp, &Rfc3339).ok()?;
    if !timestamp.ends_with('Z') {
        return None;
    }
    (date.unix_timestamp_nanos() / 1_000_000).try_into().ok()
}

fn deadline(budget: &wire::Budget, now: u64) -> Instant {
    Instant::now()
        + Duration::from_millis(
            budget
                .deadline_ms
                .saturating_sub(now)
                .min(budget.remaining_ms.into()),
        )
}

pub(crate) fn fingerprint(value: &impl Serialize) -> Result<[u8; 32], RuntimeError> {
    Ok(Sha256::digest(serde_json::to_vec(value).map_err(StoreError::from)?).into())
}

const EMPTY_BUDGET: wire::Budget = wire::Budget {
    remaining_ms: 0,
    deadline_ms: 0,
};

impl Runtime {
    pub(crate) fn hosted_capacity(
        &self,
        enrollment: &HostedEnrollment,
    ) -> Result<Option<pp_api::hosted::AdmissionCapacity>, RuntimeError> {
        // Guided installations enroll one profile. A multi-profile enrollment
        // has no default unless it explicitly enrolls a profile named default.
        let profile_id = if enrollment.profiles.len() == 1 {
            enrollment.profiles.keys().next().map(String::as_str)
        } else {
            enrollment
                .profiles
                .get_key_value("default")
                .map(|(id, _)| id.as_str())
        };
        let Some(profile) = profile_id.and_then(|id| self.profiles.get(id)) else {
            return Ok(None);
        };
        let NodeReply::AdmissionCapacity(Some(mut report)) =
            self.backend.call(NodeRequest::AdmissionCapacity {
                profile: Box::new(profile.clone()),
            })?
        else {
            return Ok(None);
        };
        let usage = self.read_store()?.hosted_capacity_usage(
            &enrollment.account_id,
            &enrollment.host_id,
            self.backend.id(),
            &profile.id,
        )?;
        let server_limit = u64::from(self.max_sandboxes.get());
        let profile_limit = u64::from(profile.admission.max_per_node.get());
        let disk_limit = u64::from(enrollment.retained_disk_limit_mib.get());
        let disk_remaining = disk_limit.saturating_sub(usage.disk_mib);
        let disk_per_vm = u64::from(profile.resources.disk_mb.get());
        report.capacity.slots = report
            .capacity
            .slots
            .min(server_limit)
            .min(profile_limit)
            .min(disk_limit / disk_per_vm);
        report.capacity.disk_bytes = report.capacity.disk_bytes.min(disk_limit * 1024 * 1024);
        report.headroom.slots = report
            .headroom
            .slots
            .min(report.capacity.slots)
            .min(server_limit.saturating_sub(u64::from(usage.active)))
            .min(profile_limit.saturating_sub(u64::from(usage.profile_active)))
            .min(disk_remaining / disk_per_vm);
        if !usage.admitting {
            report.headroom.slots = 0;
        }
        report.headroom.disk_bytes = report.headroom.disk_bytes.min(disk_remaining * 1024 * 1024);
        Ok(Some(report))
    }

    pub(crate) fn reclaim_capacity(
        &self,
        enrollment: &HostedEnrollment,
    ) -> Result<ReclaimCapacity, RuntimeError> {
        let retained_disk_limit_bytes = u64::from(enrollment.retained_disk_limit_mib.get()) * MIB;
        if !enrollment.reclaim_finished_sandboxes {
            return Ok(ReclaimCapacity {
                eligible_disk_bytes: 0,
                retained_disk_limit_bytes,
            });
        }
        let candidates = self.read_store()?.hosted_reclaim_candidates(
            &enrollment.account_id,
            &enrollment.host_id,
            self.backend.id(),
        )?;
        let mut eligible_disk_bytes = 0;
        let mut eligible = 0;
        for candidate in candidates {
            let lock = self.sandbox_lock(candidate.id, "reclaim_capacity")?;
            let Ok(_guard) = lock.try_lock() else {
                continue;
            };
            if self.reclaim_node(candidate.id, candidate.backup_owed)? {
                eligible_disk_bytes += candidate.disk_mib * MIB;
                eligible += 1;
                if eligible == MAX_RECLAIM_VICTIMS {
                    break;
                }
            }
        }
        Ok(ReclaimCapacity {
            eligible_disk_bytes: eligible_disk_bytes.min(retained_disk_limit_bytes),
            retained_disk_limit_bytes,
        })
    }

    pub(crate) fn hosted_terminal(
        &self,
        target: &wire::Target,
    ) -> Result<Option<wire::TerminalObservation>, RuntimeError> {
        self.read_store()?
            .hosted_terminal(target)?
            .map(|terminal| {
                Ok(wire::TerminalObservation {
                    sandbox_id: target.sandbox_id,
                    generation: target.generation,
                    state: if terminal.finished_state == "expired" {
                        wire::SandboxState::Expired
                    } else {
                        wire::SandboxState::Stopped
                    },
                    finished_at: terminal.finished_at_ms.map(from_ms).transpose()?,
                    deleted_at: terminal.reclaimed_at_ms.map(from_ms).transpose()?,
                    disk_bytes: terminal.disk_mib * MIB,
                })
            })
            .transpose()
    }

    pub(crate) fn pin_hosted(&self, enrollment: &HostedEnrollment) -> Result<(), RuntimeError> {
        enrollment.validate()?;
        if !self.store()?.pin_hosted_enrollment(
            &enrollment.account_id,
            &enrollment.host_id,
            &enrollment.data_origin,
        )? {
            return Err(RuntimeError::Conflict(
                "runtime store already belongs to another hosted enrollment",
            ));
        }
        self.hosted_enabled.store(true, Ordering::Release);
        Ok(())
    }

    pub(crate) fn hosted_create(
        &self,
        enrollment: &HostedEnrollment,
        mut request: wire::Create,
        snapshot: Option<super::backup::SnapshotSource>,
        deadline: Instant,
    ) -> Result<wire::CreateOutcome, RuntimeError> {
        self.storage.require_available()?;
        let attempt = &request.attempt;
        let now = now_ms()?;
        request.budget = EMPTY_BUDGET;
        if let Some(binding) = &mut request.binding {
            binding.operations.sort();
        }
        let digest = match &snapshot {
            Some(snapshot) => fingerprint(&(&request, snapshot))?,
            None => fingerprint(&request)?,
        };
        let policy = enrollment
            .profiles
            .get(&request.profile_id)
            .filter(|profile| profile.revision == request.profile_revision);
        let profile = self.profiles.get(&request.profile_id);
        let id = Uuid::new_v4();
        let local = PreparedReservation::new(&Sandbox {
            id,
            template_id: request.profile_id.clone(),
            profile_id: request.profile_id.clone(),
            node_id: self.backend.id().into(),
            state: SandboxState::Running,
            labels: request.metadata.clone(),
            created_at_ms: now,
        })?;
        let lease_seconds = policy.map_or(0, |profile| {
            request
                .timeout_seconds
                .unwrap_or(profile.lease.default_seconds)
        });
        let _admission_guard = self.hosted_capacity_guard(enrollment.reclaim_finished_sandboxes)?;
        let lock = self.sandbox_lock(id, "hosted_create")?;
        let _guard = lock.lock().map_err(|_| RuntimeError::Poisoned)?;
        let limits = HostedLimits {
            max_per_node: profile.map_or(0, |profile| profile.admission.max_per_node.get()),
            max_sandboxes: self.max_sandboxes.get(),
            disk_mib: profile.map_or(0, |profile| profile.resources.disk_mb.get()),
            max_disk_mib: enrollment.retained_disk_limit_mib.get(),
            reclaim_finished: enrollment.reclaim_finished_sandboxes,
        };
        let store = self.store()?;
        self.storage.require_available()?;
        let binding_revoked = match &request.binding {
            Some(binding) => store.hosted_grant_revoked(
                &continuation(enrollment, id, binding.clone(), String::new()),
                None,
            )?,
            None => false,
        };
        let rejection = || {
            use wire::RejectionReason::*;
            let reason = if Instant::now() >= deadline {
                Some(DeadlineExceeded)
            } else if binding_revoked
                || !metadata_valid(&request.metadata)
                || request
                    .binding
                    .as_ref()
                    .is_some_and(|binding| !binding_valid(binding))
            {
                Some(PolicyDenied)
            } else {
                let (Some(policy), Some(profile)) = (policy, profile) else {
                    return Ok(Some(ProfileUnavailable));
                };
                profile.resources.validate_vcpu()?;
                (lease_seconds == 0 || lease_seconds > policy.lease.maximum_seconds)
                    .then_some(InvalidLease)
            };
            Ok(reason)
        };
        drop(store);
        let disk_needed = match self
            .store()?
            .admit_hosted(attempt, &digest, &local, limits, rejection)?
        {
            HostedAdmission::Outcome(outcome) => return Ok(outcome),
            HostedAdmission::Launch => 0,
            HostedAdmission::DiskPressure(disk_needed) => disk_needed,
        };
        let profile = profile.expect("admitted profile");
        let expires_at_us = match &self.backend {
            Backend::Node(node) => {
                node.bounded_create_deadline_us(deadline.saturating_duration_since(Instant::now()))
            }
            Backend::Fake(_) => 0,
        };
        let max = policy.expect("admitted lease policy").lease.maximum_seconds;
        let start = |reclaim| match (&snapshot, &self.backend) {
            (Some(snapshot), Backend::Node(node)) => node
                .call(NodeRequest::RestoreDisk {
                    id,
                    snapshot: snapshot.snapshot_id,
                    hosted: Some(crate::backup::HostedSource {
                        account_id: enrollment.account_id.clone(),
                        sandbox_id: snapshot.sandbox_id,
                    }),
                    lease: Some((lease_seconds, max)),
                    profile: Box::new(profile.clone()),
                    reclaim,
                    register_by_us: node.create_deadline_us(),
                    expires_at_us: node.bounded_restore_deadline_us(
                        deadline.saturating_duration_since(Instant::now()),
                    ),
                })
                .map_err(RuntimeError::from)
                .and_then(Self::check_host_capacity),
            (Some(_), Backend::Fake(_)) => Err(RuntimeError::Backup(pp_api::BackupError::Disabled)),
            (None, _) => self
                .backend
                .call(NodeRequest::HostedCreate {
                    id,
                    profile: Box::new(profile.clone()),
                    expires_at_us,
                    lease_seconds,
                    maximum_lease_seconds: max,
                    reclaim,
                })
                .and_then(Self::check_host_capacity),
        };
        let result = if disk_needed > 0 {
            self.start_with_reclaim(
                enrollment,
                id,
                disk_needed,
                deadline,
                snapshot.as_ref(),
                &start,
            )
        } else {
            match start(None) {
                Err(RuntimeError::Capacity(ref details))
                    if enrollment.reclaim_finished_sandboxes
                        && details.resource.as_deref() == Some("disk") =>
                {
                    self.start_with_reclaim(enrollment, id, 0, deadline, snapshot.as_ref(), &start)
                }
                result => result,
            }
        };
        let ready_ms = match result {
            Ok(NodeReply::HostedReady { ready_at_ms }) if Instant::now() < deadline => ready_at_ms,
            result => {
                self.backend.delete(id)?;
                let mut store = self.store()?;
                let outcome = if matches!(result, Err(RuntimeError::Capacity(_))) {
                    store.refuse_hosted_capacity(id)?
                } else {
                    store.fail_hosted(id, "readiness_failed", from_ms(now_ms()?)?)?
                };
                return outcome.ok_or(RuntimeError::Conflict(
                    "hosted attempt is no longer pending",
                ));
            }
        };
        let expires_at_ms = ready_ms + u64::from(lease_seconds) * 1000;
        let sandbox = wire::Sandbox {
            target: enrollment.target(id),
            profile_id: request.profile_id,
            profile_revision: request.profile_revision,
            revision: 1,
            state: wire::SandboxState::Running,
            metadata: request.metadata,
            data_origin: enrollment.data_origin.clone(),
            observed_at: from_ms(ready_ms)?,
            lease: wire::Lease {
                ready_at: from_ms(ready_ms)?,
                expires_at: from_ms(expires_at_ms)?,
                maximum_expires_at: from_ms(ready_ms + u64::from(max) * 1000)?,
            },
        };
        let grant = request
            .binding
            .map(|binding| continuation(enrollment, id, binding, sandbox.lease.expires_at.clone()));
        let mut store = self.store()?;
        if let Some(grant) = &grant
            && store.hosted_grant_revoked(grant, None)?
        {
            drop(store);
            self.backend.delete(id)?;
            return self
                .store()?
                .fail_hosted(id, "policy_denied", from_ms(now_ms()?)?)?
                .ok_or(RuntimeError::Conflict(
                    "hosted attempt is no longer pending",
                ));
        }
        Ok(store.publish_hosted(
            attempt,
            &HostedRecord {
                sandbox,
                grant,
                expires_at_ms,
            },
        )?)
    }

    fn hosted_capacity_guard(
        &self,
        reclaim: bool,
    ) -> Result<Option<MutexGuard<'_, ()>>, RuntimeError> {
        reclaim
            .then(|| {
                self.hosted_capacity_lock
                    .lock()
                    .map_err(|_| RuntimeError::Poisoned)
            })
            .transpose()
    }

    fn start_with_reclaim(
        &self,
        enrollment: &HostedEnrollment,
        create_id: Uuid,
        disk_needed: u64,
        deadline: Instant,
        source: Option<&super::backup::SnapshotSource>,
        start: &impl Fn(Option<pp_vmm::HostedReclaimPlan>) -> Result<NodeReply, RuntimeError>,
    ) -> Result<NodeReply, RuntimeError> {
        self.finish_pending_hosted_reclaims()?;
        let candidates = self.read_store()?.hosted_reclaim_candidates(
            &enrollment.account_id,
            &enrollment.host_id,
            self.backend.id(),
        )?;
        let mut selected = Vec::new();
        for candidate in candidates {
            if source.is_some_and(|source| source.sandbox_id == candidate.id) {
                continue;
            }
            let lock = self.sandbox_lock(candidate.id, "hosted_reclaim")?;
            selected.push((candidate, lock));
        }
        let mut plan = pp_vmm::HostedReclaimPlan {
            required_mib: disk_needed,
            victims: Vec::new(),
        };
        let mut held = Vec::new();
        let mut disk = 0;
        let fake = matches!(&self.backend, Backend::Fake(_));
        for (candidate, lock) in &selected {
            if Instant::now() >= deadline || plan.victims.len() == MAX_RECLAIM_VICTIMS {
                break;
            }
            let Ok(guard) = lock.try_lock() else { continue };
            if self.reclaim_node(candidate.id, candidate.backup_owed)? {
                if candidate.backup_owed {
                    self.store()?.acknowledge_hosted_stop_backup(candidate.id)?;
                }
                disk += candidate.disk_mib;
                plan.victims.push(pp_vmm::HostedReclaimVictim {
                    id: candidate.id,
                    disk_mib: candidate.disk_mib,
                });
                held.push(guard);
                if fake && disk >= disk_needed {
                    break;
                }
            }
        }
        if Instant::now() >= deadline {
            return Err(VmmError::Driver("sandbox create deadline expired".into()).into());
        }
        if disk < disk_needed || plan.victims.is_empty() {
            return Err(reclaim_capacity_error());
        }
        let mut proposed = Vec::new();
        for victim in &plan.victims {
            if !self.store()?.begin_hosted_reclaim(
                &enrollment.account_id,
                &enrollment.host_id,
                self.backend.id(),
                victim.id,
                Some(create_id),
            )? {
                for (id, _) in proposed {
                    self.store()?.cancel_hosted_reclaim(id)?;
                }
                return Err(reclaim_capacity_error());
            }
            proposed.push((victim.id, victim.disk_mib));
        }
        let mut result = start(Some(plan));
        if result.is_err() {
            // Fence and join any node work before clearing unselected intents.
            self.backend.delete(create_id)?;
        }
        let mut freed = 0;
        for (id, charge) in proposed {
            if fake && matches!(result, Ok(NodeReply::HostedReady { .. })) {
                self.backend.delete(id)?;
            }
            if self.resolve_reclaim_intent(id)? {
                freed += charge;
            }
        }
        if result.is_ok() && freed < disk_needed {
            result = Err(reclaim_capacity_error());
        }
        result
    }

    fn reclaim_node(&self, id: Uuid, backup_owed: bool) -> Result<bool, RuntimeError> {
        if matches!(&self.backend, Backend::Fake(_)) {
            return Ok(!backup_owed);
        }
        let capture = self.read_store()?.hosted_stop_capture(id)?;
        match self.backend.call(NodeRequest::ReclaimRetired {
            id,
            capture,
            backup_owed,
        })? {
            NodeReply::Ok => Ok(true),
            NodeReply::GuestBusy => Ok(false),
            _ => Err(VmmError::Driver("unexpected hosted reclaim response".into()).into()),
        }
    }

    fn resolve_reclaim_intent(&self, id: Uuid) -> Result<bool, RuntimeError> {
        let removed = match &self.backend {
            Backend::Fake(_) => matches!(
                self.backend.call(NodeRequest::HostedLeaseStatus { id })?,
                NodeReply::LeaseStatus(pp_vmm::LeaseStatus::Missing)
            ),
            _ => match self.backend.call(NodeRequest::ReclaimCompleted { id })? {
                NodeReply::LeaseUpdated(removed) => removed,
                _ => {
                    return Err(VmmError::Driver("unexpected hosted reclaim receipt".into()).into());
                }
            },
        };
        if removed {
            self.store()?.finish_hosted_reclaim(id, now_ms()?)?;
        } else {
            self.store()?.cancel_hosted_reclaim(id)?;
        }
        Ok(removed)
    }

    pub(super) fn resume_hosted_reclaims(&self) -> Result<(), RuntimeError> {
        let Ok(_admission_guard) = self.hosted_capacity_lock.try_lock() else {
            return Ok(());
        };
        self.finish_pending_hosted_reclaims()
    }

    fn finish_pending_hosted_reclaims(&self) -> Result<(), RuntimeError> {
        let pending = self.read_store()?.pending_hosted_reclaims()?;
        let mut fenced = std::collections::HashSet::new();
        for (id, create_id) in pending {
            let lock = self.sandbox_lock(id, "resume_hosted_reclaim")?;
            let Ok(_guard) = lock.try_lock() else {
                continue;
            };
            if let Some(create_id) = create_id
                && fenced.insert(create_id)
            {
                // A server crash can leave the node processing the request.
                self.backend.delete(create_id)?;
            }
            self.resolve_reclaim_intent(id)?;
        }
        Ok(())
    }

    fn hosted_node(&self, request: NodeRequest) -> Result<(), RuntimeError> {
        match self.backend.call(request)? {
            NodeReply::Ok => Ok(()),
            _ => Err(VmmError::Driver("unexpected hosted node response".into()).into()),
        }
    }

    fn retire_hosted(&self, id: Uuid) -> Result<(), RuntimeError> {
        self.hosted_node(NodeRequest::Retire { id })
    }

    pub(crate) fn expire_hosted(&self) -> Result<(), RuntimeError> {
        if !self.has_hosted() {
            return Ok(());
        }
        let due = self.read_store()?.due_hosted(now_ms()?)?;
        for target in due {
            if let Err(error) = self.expire_hosted_target(&target) {
                self.handle_reconciliation_error(target.sandbox_id, error)?;
            }
        }
        Ok(())
    }

    fn expire_hosted_target(&self, target: &wire::Target) -> Result<(), RuntimeError> {
        let id = target.sandbox_id;
        let lock = self.sandbox_lock(id, "expire_hosted")?;
        let Ok(_guard) = lock.try_lock() else {
            return Ok(());
        };
        self.resolve_hosted_lease(id)?;
        let record = self.read_store()?.hosted_record(target)?;
        let now = now_ms()?;
        if !record.is_some_and(|record| {
            matches!(
                record.sandbox.state,
                wire::SandboxState::Running | wire::SandboxState::Expired
            ) && now >= record.expires_at_ms
        }) {
            return Ok(());
        }
        if matches!(self.backend, Backend::Fake(_)) {
            self.retire_hosted(id)?;
            self.store()?.finish_hosted_expiry(id)?;
            return Ok(());
        }
        self.observe_hosted_stop(id)
    }

    pub(super) fn observe_hosted_stop(&self, id: Uuid) -> Result<(), RuntimeError> {
        use pp_vmm::LeaseStatus;
        match self.backend.call(NodeRequest::HostedLeaseStatus { id })? {
            NodeReply::LeaseStatus(LeaseStatus::Live) => Ok(()),
            NodeReply::LeaseStatus(LeaseStatus::Retired { expired: true, .. }) => {
                self.record_stop_capture(id)?;
                Ok(self.store()?.finish_hosted_expiry(id)?)
            }
            NodeReply::LeaseStatus(LeaseStatus::Retired { .. }) => {
                self.record_stop_capture(id)?;
                Ok(self.store()?.mark_sandbox_dead(id)?)
            }
            NodeReply::LeaseStatus(LeaseStatus::Missing) => {
                self.record_stop_capture(id)?;
                match self.store()?.mark_sandbox_dead(id) {
                    Ok(()) | Err(StoreError::SandboxMissing(_)) => Ok(()),
                    Err(error) => Err(error.into()),
                }
            }
            _ => Err(VmmError::Driver("unexpected hosted lease status".into()).into()),
        }
    }

    fn record_stop_capture(&self, id: Uuid) -> Result<(), RuntimeError> {
        match self.backend.call(NodeRequest::RetirementBackupRequired)? {
            NodeReply::LeaseUpdated(true) => self.store()?.require_hosted_stop_backup(id)?,
            NodeReply::LeaseUpdated(false) => return Ok(()),
            _ => return Err(VmmError::Driver("unexpected backup policy response".into()).into()),
        }
        if self.read_store()?.hosted_stop_capture(id)?.is_none()
            && let Some(capture) = self.capture_on_hosted_stop(id)
        {
            self.store()?.record_hosted_stop_capture(id, capture.id)?;
        }
        Ok(())
    }

    fn capture_on_hosted_stop(&self, id: Uuid) -> Option<pp_api::StateSnapshot> {
        if let Ok(Some((sandbox, false))) =
            self.read_store().and_then(|store| Ok(store.sandbox(id)?))
            && sandbox.state != SandboxState::Dead
        {
            return self.capture_on_hosted_retirement(&sandbox);
        }
        None
    }

    pub(super) fn reconcile_hosted_leases(&self) -> Result<(), RuntimeError> {
        if !self.has_hosted() {
            return Ok(());
        }
        let pending = self.read_store()?.pending_hosted_leases()?;
        for id in pending {
            let lock = self.sandbox_lock(id, "capture_hosted_on_stop")?;
            let Ok(_guard) = lock.try_lock() else {
                continue;
            };
            if let Err(error) = self.resolve_hosted_lease(id) {
                self.handle_reconciliation_error(id, error)?;
            }
        }
        Ok(())
    }

    // The sandbox lock stays held while the durable request crosses to the node.
    // Leaving the intent on ambiguous failure lets the next API process finish it.
    pub(super) fn resolve_hosted_lease(&self, id: Uuid) -> Result<(), RuntimeError> {
        let Some(change) = self.read_store()?.pending_hosted_lease(id)? else {
            return Ok(());
        };
        let Some(mut record) = self.read_store()?.hosted_record(&change.sandbox.target)? else {
            return Ok(());
        };
        let lease = pp_vmm::VmLease {
            revision: change.sandbox.revision,
            expires_at_ms: change.expires_at_ms,
        };
        let applied = if record.sandbox.state == wire::SandboxState::Running
            && record.sandbox.revision.checked_add(1) == Some(lease.revision)
            && parse_ms(&record.sandbox.lease.maximum_expires_at)
                .is_some_and(|maximum| lease.expires_at_ms <= maximum)
        {
            let NodeReply::LeaseUpdated(applied) = self
                .backend
                .call(NodeRequest::SetHostedLease { id, lease })?
            else {
                return Err(
                    VmmError::Driver("unexpected hosted lease update response".into()).into(),
                );
            };
            applied
        } else {
            false
        };
        let resource = id.to_string();
        let receipt = mutation(
            &change.sandbox.target,
            "patch",
            &resource,
            &change.mutation_id,
            &change.fingerprint,
        );
        let outcome = if applied {
            record.sandbox = change.sandbox.clone();
            record.expires_at_ms = change.expires_at_ms;
            if let Some(grant) = &mut record.grant {
                grant.lease_expires_at = record.sandbox.lease.expires_at.clone();
            }
            wire::PatchOutcome::Applied {
                mutation_id: change.mutation_id.clone(),
                sandbox: Box::new(change.sandbox.clone()),
            }
        } else {
            wire::PatchOutcome::Rejected {
                mutation_id: change.mutation_id.clone(),
                reason: "invalid_state".into(),
            }
        };
        self.store()?
            .finish_hosted_lease(id, receipt, &outcome, applied.then_some(&record))?;
        Ok(())
    }

    pub(crate) fn hosted_get(&self, target: &wire::Target) -> Result<wire::Sandbox, RuntimeError> {
        self.expire_hosted_target(target)?;
        let mut record = self
            .read_store()?
            .hosted_record(target)?
            .filter(|record| record.sandbox.state != wire::SandboxState::Deleted)
            .ok_or(RuntimeError::NotFound("sandbox not found"))?;
        record.sandbox.observed_at = from_ms(now_ms()?)?;
        Ok(record.sandbox)
    }

    pub(crate) fn hosted_patch(
        &self,
        mut request: wire::Patch,
    ) -> Result<wire::PatchOutcome, RuntimeError> {
        let id = request.target.sandbox_id;
        let deadline = deadline(&request.budget, now_ms()?);
        request.budget = EMPTY_BUDGET;
        let digest = fingerprint(&request)?;
        let lock = self.sandbox_lock(id, "hosted_patch")?;
        let _guard = lock.lock().map_err(|_| RuntimeError::Poisoned)?;
        self.storage.require_available()?;
        self.resolve_hosted_lease(id)?;
        let mut store = self.store()?;
        let reject = |reason: &str| wire::PatchOutcome::Rejected {
            mutation_id: request.mutation_id.clone(),
            reason: reason.into(),
        };
        let Some(mut record) = store
            .hosted_record(&request.target)?
            .filter(|record| record.sandbox.state != wire::SandboxState::Deleted)
        else {
            return Ok(reject("not_found"));
        };
        let resource = id.to_string();
        let receipt = mutation(
            &request.target,
            "patch",
            &resource,
            &request.mutation_id,
            &digest,
        );
        match store.hosted_receipt(receipt)? {
            HostedReceipt::Complete(outcome) => return Ok(outcome),
            HostedReceipt::Conflict | HostedReceipt::InProgress => {
                return Ok(reject("mutation_conflict"));
            }
            HostedReceipt::Missing => {}
        }
        let now = now_ms()?;
        let expires_at = request.expires_at.as_deref().and_then(parse_ms);
        let reason = if Instant::now() >= deadline {
            Some("deadline_exceeded")
        } else if now >= record.expires_at_ms || record.sandbox.state != wire::SandboxState::Running
        {
            Some("invalid_state")
        } else if request.expected_revision != record.sandbox.revision {
            Some("revision_mismatch")
        } else if request.expires_at.is_some()
            && expires_at.is_none_or(|expires_at| {
                expires_at <= now
                    || parse_ms(&record.sandbox.lease.maximum_expires_at)
                        .is_none_or(|maximum| expires_at > maximum)
            })
        {
            Some("invalid_lease")
        } else if request
            .metadata
            .as_ref()
            .is_some_and(|metadata| !metadata_valid(metadata))
        {
            Some("policy_denied")
        } else {
            None
        };
        if let Some(reason) = reason {
            let outcome = reject(reason);
            store.save_hosted_patch(receipt, &outcome, None)?;
            return Ok(outcome);
        }
        if let Some(metadata) = request.metadata {
            record.sandbox.metadata = metadata;
        }
        if let Some(expires_at) = expires_at {
            record.expires_at_ms = expires_at;
            record.sandbox.lease.expires_at = from_ms(expires_at)?;
            if let Some(grant) = &mut record.grant {
                grant.lease_expires_at = record.sandbox.lease.expires_at.clone();
            }
        }
        record.sandbox.revision += 1;
        record.sandbox.observed_at = from_ms(now)?;
        if let Some(expires_at_ms) = expires_at {
            store.stage_hosted_lease(&HostedLeaseChange {
                sandbox: record.sandbox,
                expires_at_ms,
                mutation_id: request.mutation_id.clone(),
                fingerprint: digest,
            })?;
            drop(store);
            self.resolve_hosted_lease(id)?;
            return match self.read_store()?.hosted_receipt(receipt)? {
                HostedReceipt::Complete(outcome) => Ok(outcome),
                _ => Err(RuntimeError::Conflict(
                    "hosted lease update is still pending",
                )),
            };
        }
        let outcome = wire::PatchOutcome::Applied {
            mutation_id: request.mutation_id.clone(),
            sandbox: Box::new(record.sandbox.clone()),
        };
        store.save_hosted_patch(receipt, &outcome, Some(&record))?;
        Ok(outcome)
    }

    pub(crate) fn hosted_delete(
        &self,
        mut request: wire::Delete,
        reclaim: bool,
    ) -> Result<wire::DeleteOutcome, RuntimeError> {
        let id = request.target.sandbox_id;
        let deadline = deadline(&request.budget, now_ms()?);
        request.budget = EMPTY_BUDGET;
        let digest = fingerprint(&request)?;
        let _admission_guard = self.hosted_capacity_guard(reclaim)?;
        let lock = self.sandbox_lock(id, "hosted_delete")?;
        let _guard = lock.lock().map_err(|_| RuntimeError::Poisoned)?;
        self.storage.require_available()?;
        self.resolve_hosted_lease(id)?;
        let store = self.store()?;
        let reject = |reason: &str| wire::DeleteOutcome::Rejected {
            operation_id: request.operation_id.clone(),
            reason: reason.into(),
        };
        let Some(record) = store.hosted_record(&request.target)? else {
            return Ok(reject("not_found"));
        };
        let receipt = mutation(
            &request.target,
            "delete",
            "",
            &request.operation_id,
            &digest,
        );
        match store.hosted_receipt(receipt)? {
            HostedReceipt::Complete(outcome) => return Ok(outcome),
            HostedReceipt::Conflict => return Ok(reject("operation_conflict")),
            HostedReceipt::Missing => {
                if Instant::now() >= deadline {
                    return Ok(reject("deadline_exceeded"));
                }
                if !store.begin_hosted_delete_for(receipt, Some(id))? {
                    return Ok(reject("operation_conflict"));
                }
            }
            HostedReceipt::InProgress => {
                if Instant::now() >= deadline {
                    return Ok(reject("deadline_exceeded"));
                }
            }
        }
        drop(store);
        if record.sandbox.state != wire::SandboxState::Deleted {
            let _ = self.capture_on_hosted_stop(id);
            self.backend.delete(id)?;
        }
        let outcome = wire::DeleteOutcome::Absent {
            target: request.target.clone(),
            operation_id: request.operation_id.clone(),
            observed_at: from_ms(now_ms()?)?,
        };
        self.store()?.finish_hosted_delete(id, receipt, &outcome)?;
        Ok(outcome)
    }

    pub(crate) fn hosted_drain(
        &self,
        mut request: wire::SetDrain,
    ) -> Result<wire::DrainState, RuntimeError> {
        let deadline = deadline(&request.budget, now_ms()?);
        request.budget = EMPTY_BUDGET;
        let digest = fingerprint(&request)?;
        let mut store = self.store()?;
        self.storage.require_available()?;
        let receipt = HostedMutation {
            account_id: &request.account_id,
            host_id: &request.host_id,
            purpose: "drain",
            resource: "",
            id: &request.mutation_id,
            fingerprint: &digest,
        };
        match store.hosted_receipt(receipt)? {
            HostedReceipt::Complete(outcome) => return Ok(outcome),
            HostedReceipt::Conflict | HostedReceipt::InProgress => {
                return Err(RuntimeError::Conflict("drain mutation ID already used"));
            }
            HostedReceipt::Missing => {}
        }
        if Instant::now() >= deadline {
            return Err(RuntimeError::Conflict("drain deadline exceeded"));
        }
        let outcome = wire::DrainState {
            account_id: request.account_id.clone(),
            host_id: request.host_id.clone(),
            mutation_id: request.mutation_id.clone(),
            draining: request.draining,
        };
        store.save_hosted_drain(receipt, &outcome, request.draining)?;
        Ok(outcome)
    }
}

fn mutation<'a>(
    target: &'a wire::Target,
    purpose: &'a str,
    resource: &'a str,
    id: &'a str,
    fingerprint: &'a [u8],
) -> HostedMutation<'a> {
    HostedMutation {
        account_id: &target.account_id,
        host_id: &target.host_id,
        purpose,
        resource,
        id,
        fingerprint,
    }
}

fn continuation(
    enrollment: &HostedEnrollment,
    id: Uuid,
    binding: wire::BindingRequest,
    lease_expires_at: String,
) -> wire::ContinuationGrant {
    wire::ContinuationGrant {
        target: enrollment.target(id),
        grant_id: binding.grant_id,
        originating_key_id: binding.originating_key_id,
        client_key_thumbprint: binding.client_key_thumbprint,
        operations: binding.operations,
        lease_expires_at,
        tier: wire::BindingTier::Hosted,
        trust_root_id: enrollment.trust_root_id.clone(),
    }
}

fn binding_valid(binding: &wire::BindingRequest) -> bool {
    binding.customer_intent.is_none()
        && identifier(&binding.grant_id)
        && identifier(&binding.originating_key_id)
        && URL_SAFE_NO_PAD
            .decode(&binding.client_key_thumbprint)
            .is_ok_and(|decoded| decoded.len() == 32)
        && (1..=3).contains(&binding.operations.len())
        && binding.operations.iter().enumerate().all(|(i, operation)| {
            matches!(
                operation,
                wire::DataOperation::Exec
                    | wire::DataOperation::FilesRead
                    | wire::DataOperation::FilesWrite
            ) && !binding.operations[..i].contains(operation)
        })
}
