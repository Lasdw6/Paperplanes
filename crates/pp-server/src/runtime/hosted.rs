use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use pp_api::hosted as wire;
use pp_store::{
    HostedAdmission, HostedDisk, HostedLeaseChange, HostedLimits, HostedMutation, HostedReceipt,
    HostedRecord, HostedTypeAdmission,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

pub(crate) const INITIAL_GENERATION: u64 = 1;
// Longer than the Retry-After of a refused restore.
pub(super) const RESTORE_TURN: Duration = Duration::from_secs(5);
const DISK_SWEEP_BUDGET: Duration = Duration::from_secs(5);
#[cfg(not(test))]
pub(super) const DISK_NODE_TIMEOUT: Duration = Duration::from_millis(400);
// The local fake node still crosses the scheduler and socket under parallel test load.
#[cfg(test)]
pub(super) const DISK_NODE_TIMEOUT: Duration = Duration::from_secs(3);
const DISK_SWEEP_BATCH: u32 = 32;
const DISK_SWEEP_WORKERS: usize = 4;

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
    pub release_finished_disks: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostedProfile {
    pub revision: String,
    pub lease: wire::LeasePolicy,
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

    // Missing records keep the same target for authentication and not-found handling.
    pub(crate) fn stored_target(
        &self,
        store: &Store,
        id: Uuid,
    ) -> Result<wire::Target, StoreError> {
        Ok(store
            .hosted_target(id)?
            .filter(|target| self.owns(&target.account_id, &target.host_id))
            .unwrap_or_else(|| self.initial_target(id)))
    }

    pub(crate) fn initial_target(&self, id: Uuid) -> wire::Target {
        wire::Target {
            account_id: self.account_id.clone(),
            host_id: self.host_id.clone(),
            sandbox_id: id,
            generation: INITIAL_GENERATION,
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

/// The caller stops listening at its own deadline. Leave it time to hear that
/// the sandbox is busy, or it cannot know whether the order was carried out.
fn answer_before(deadline: Instant) -> Instant {
    let now = Instant::now();
    let remaining = deadline.saturating_duration_since(now);
    now + (remaining - (remaining / 4).min(Duration::from_secs(1)))
}

/// Only for a delete that left no receipt. The sandbox still exists, and the
/// caller can send the delete again.
fn hosted_delete_busy(id: Uuid) -> RuntimeError {
    tracing::info!(
        sandbox = %id,
        reason = "sandbox_busy",
        "delete order refused; the caller can try again"
    );
    RuntimeError::HostedBusy
}

pub(crate) fn fingerprint(value: &impl Serialize) -> Result<[u8; 32], RuntimeError> {
    Ok(Sha256::digest(serde_json::to_vec(value).map_err(StoreError::from)?).into())
}

const EMPTY_BUDGET: wire::Budget = wire::Budget {
    remaining_ms: 0,
    deadline_ms: 0,
};

impl Runtime {
    #[cfg(test)]
    pub(crate) fn limit_hosted_disk(&self, mib: u32) {
        self.hosted_disk_limit_mib.store(mib, Ordering::Release);
    }

    pub(crate) fn hosted_capacity(
        &self,
        enrollment: &HostedEnrollment,
        profile_id: &str,
        include_image: bool,
    ) -> Result<Option<pp_api::power::HostedCapacity>, RuntimeError> {
        let Some(profile) = self.profile(profile_id)? else {
            return Ok(None);
        };
        let (mut report, image) = match self.backend.call(NodeRequest::AdmissionCapacity {
            profile: Box::new((*profile).clone()),
            include_image,
        })? {
            NodeReply::AdmissionCapacityWithImage { report, image } => (report, Some(image)),
            NodeReply::AdmissionCapacity(Some(report)) => {
                // A node from before the combined reply still answers the separate check.
                let image = if include_image {
                    self.hosted_image_check(profile_id)?
                } else {
                    None
                };
                (report, image)
            }
            _ => return Ok(None),
        };
        let mut usage = self.read_store()?.hosted_capacity_usage(
            &enrollment.account_id,
            &enrollment.host_id,
            self.backend.id(),
            &profile.id,
        )?;
        let (parked, parked_profile, reserve) = self.sleeping_slot_credit(&profile.id)?;
        usage.active = usage.active.saturating_sub(parked);
        usage.profile_active = usage.profile_active.saturating_sub(parked_profile);
        let server_limit = u64::from(self.max_sandboxes.get());
        let profile_limit = u64::from(profile.admission.max_per_node.get());
        let disk_limit = u64::from(enrollment.retained_disk_limit_mib.get());
        let disk_remaining = disk_limit.saturating_sub(usage.disk_mib);
        let disk_per_vm = u64::from(profile.resources.disk_mb.get());
        let bytes_with_overhead = |logical_mib: u64| {
            (logical_mib + logical_mib / disk_per_vm * pp_profile::HOSTED_DISK_OVERHEAD_MIB)
                * 1024
                * 1024
        };
        report.capacity.slots = report
            .capacity
            .slots
            .min(server_limit)
            .min(profile_limit)
            .min(disk_limit / disk_per_vm);
        report.capacity.disk_bytes = report
            .capacity
            .disk_bytes
            .min(bytes_with_overhead(disk_limit));
        report.headroom.slots = report
            .headroom
            .slots
            .min(report.capacity.slots)
            .min(server_limit.saturating_sub(u64::from(usage.active) + u64::from(reserve)))
            .min(profile_limit.saturating_sub(u64::from(usage.profile_active)))
            .min(disk_remaining / disk_per_vm);
        if !usage.admitting || image.is_some_and(|image| image != wire::ImageCheck::Ready) {
            report.headroom.slots = 0;
        }
        report.headroom.disk_bytes = report
            .headroom
            .disk_bytes
            .min(bytes_with_overhead(disk_remaining));
        Ok(Some(pp_api::power::HostedCapacity {
            capacity: report,
            power: None,
            image,
        }))
    }

    /// `None` when the node does not say.
    pub(crate) fn hosted_image_check(
        &self,
        profile_id: &str,
    ) -> Result<Option<pp_api::hosted::ImageCheck>, RuntimeError> {
        let Some(profile) = self.profile(profile_id)? else {
            return Ok(None);
        };
        let request = NodeRequest::ImageCheck {
            profile: Box::new((*profile).clone()),
        };
        Ok(match self.backend.call(request) {
            Ok(NodeReply::ImageCheck(state)) => Some(state),
            _ => None,
        })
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
        self.hosted_disk_limit_mib
            .store(enrollment.retained_disk_limit_mib.get(), Ordering::Release);
        self.hosted_enabled.store(true, Ordering::Release);
        self.set_enrolled(&enrollment.account_id, &enrollment.host_id);
        Ok(())
    }

    pub(crate) fn enable_hosted_disk_release(self: &Arc<Self>) -> Result<(), RuntimeError> {
        self.release_hosted_disks.store(true, Ordering::Release);
        if pp_vmm::retained_cutover_held() {
            tracing::warn!("retained disk cutover hold is active; deferring hosted disk release");
            return Ok(());
        }
        let runtime = Arc::clone(self);
        let (send, receive) = std::sync::mpsc::sync_channel(1);
        let started = Instant::now();
        thread::Builder::new()
            .name("hosted-disk-startup".into())
            .spawn(move || {
                let _ = send.send(runtime.release_finished_hosted_disks());
            })
            .map_err(|error| VmmError::Driver(error.to_string()))?;
        match receive.recv_timeout(DISK_SWEEP_BUDGET) {
            Ok(result) => {
                result?;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                tracing::info!("remaining hosted disks will reconcile during maintenance");
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return Err(VmmError::Driver("startup disk sweep stopped".into()).into());
            }
        }
        tracing::info!(
            elapsed_ms = started.elapsed().as_millis(),
            "startup hosted disk sweep finished waiting"
        );
        Ok(())
    }

    pub(crate) fn hosted_create(
        &self,
        enrollment: &HostedEnrollment,
        request: wire::Create,
        snapshot: Option<super::backup::SnapshotSource>,
        deadline: Instant,
    ) -> Result<wire::CreateOutcome, RuntimeError> {
        self.hosted_create_inner(enrollment, request, snapshot, deadline, None)
    }

    pub(super) fn hosted_create_inner(
        &self,
        enrollment: &HostedEnrollment,
        mut request: wire::Create,
        snapshot: Option<super::backup::SnapshotSource>,
        deadline: Instant,
        placement: Option<&super::placement::PlacementStart>,
    ) -> Result<wire::CreateOutcome, RuntimeError> {
        self.storage.require_available()?;
        // Sample before starting the VM. A failed read cannot leave an untracked VM.
        let boot_id = if cfg!(target_os = "linux") && matches!(&self.backend, Backend::Node(_)) {
            Some(
                crate::machine_boot_id()
                    .ok_or(RuntimeError::Conflict("machine boot ID unavailable"))?,
            )
        } else {
            crate::machine_boot_id()
        };
        let attempt = &request.attempt;
        let now = now_ms()?;
        request.budget = EMPTY_BUDGET;
        if let Some(binding) = &mut request.binding {
            binding.operations.sort();
        }
        let digest = match (&snapshot, placement) {
            (_, Some(placement)) => fingerprint(&(&request, placement))?,
            (Some(snapshot), None) => fingerprint(&(&request, snapshot))?,
            (None, None) => fingerprint(&request)?,
        };
        let id = placement.map_or_else(Uuid::new_v4, |placement| placement.target.sandbox_id);
        let target = placement.map_or_else(
            || enrollment.initial_target(id),
            |placement| placement.target.clone(),
        );
        let lock = self.sandbox_lock(id, "hosted_create")?;
        let _guard = lock.lock().map_err(|_| RuntimeError::Poisoned)?;
        let (parked, _) = self.sleeping_slots()?;
        let parked_profile = parked
            .iter()
            .filter(|sandbox| sandbox.profile_id == request.profile_id)
            .count() as u32;
        let parked_ids: Vec<_> = parked.iter().map(|sandbox| sandbox.id).collect();
        let mut store = self.store()?;
        self.storage.require_available()?;
        if let Some(placement) = placement {
            placement.check_placement_source(&store)?;
        }
        let restoring = snapshot.is_some() || placement.is_some();
        let restore_from = snapshot.as_ref().and_then(|snapshot| {
            snapshot
                .profile_revision
                .as_deref()
                .map(|revision| (snapshot.snapshot_id, revision))
        });
        let switches_revision = restore_from.is_some();
        let restore_revision_allowed = match restore_from {
            None => true,
            Some((_, saved)) => {
                saved != request.profile_revision
                    && identifier(saved)
                    && self.is_current_restore_revision(
                        &store,
                        enrollment,
                        &request.profile_id,
                        &request.profile_revision,
                    )?
            }
        };
        let selection = if restore_revision_allowed {
            self.select_hosted_type(
                &store,
                enrollment,
                &request.profile_id,
                &request.profile_revision,
                restoring,
            )?
        } else {
            None
        };
        let mut type_sleep = None;
        let (policy, profile, max_per_node, versioned) = if let Some(selection) = selection {
            type_sleep = Some(selection.sleep);
            (
                Some(selection.lease),
                Some(selection.profile),
                selection.limit,
                true,
            )
        } else {
            let policy = if restore_revision_allowed {
                self.hosted_baseline(
                    &store,
                    enrollment,
                    &request.profile_id,
                    &request.profile_revision,
                    restoring,
                )?
            } else {
                None
            };
            let profile = self
                .profile(&request.profile_id)?
                .filter(|_| self.installed_profiles.contains(&request.profile_id));
            let mut max_per_node = profile
                .as_ref()
                .map_or(0, |profile| profile.admission.max_per_node.get());
            if request.profile_id != "agent" {
                // Legacy enrolled profiles still use the catalog profile count.
                max_per_node = max_per_node.saturating_add(parked_profile);
            }
            if restoring
                && request.profile_id == "agent"
                && let Some(limit) =
                    self.hosted_type_restore_limit(&store, enrollment, &request.profile_id)?
            {
                max_per_node = limit;
            }
            (policy, profile, max_per_node, false)
        };
        let catalog_id = profile
            .as_ref()
            .map_or(request.profile_id.as_str(), |profile| profile.id.as_str());
        let local = PreparedReservation::new(&Sandbox {
            id,
            template_id: catalog_id.into(),
            profile_id: catalog_id.into(),
            node_id: self.backend.id().into(),
            state: SandboxState::Running,
            labels: request.metadata.clone(),
            created_at_ms: now,
        })?
        .with_type_sleep(type_sleep);
        let lease_seconds = policy.as_ref().map_or(0, |policy| {
            request.timeout_seconds.unwrap_or(policy.default_seconds)
        });
        let limits = HostedLimits {
            max_per_node,
            max_sandboxes: self.max_sandboxes.get().saturating_add(parked.len() as u32),
            disk_mib: profile
                .as_ref()
                .map_or(0, |profile| profile.resources.disk_mb.get()),
            max_disk_mib: enrollment.retained_disk_limit_mib.get(),
        };
        let sandbox_type =
            (versioned || request.profile_id == "agent").then_some(HostedTypeAdmission {
                type_id: &request.profile_id,
                revision: &request.profile_revision,
                versioned,
                parked: &parked_ids,
                restore_from,
            });
        let binding_revoked = match &request.binding {
            Some(binding) => store.hosted_grant_revoked(
                &continuation(enrollment, target.clone(), binding.clone(), String::new()),
                None,
            )?,
            None => false,
        };
        let lease_deadline = store.elastic_lease_deadline()?;
        // The lease starts when the sandbox is ready, by the create deadline at the latest.
        let latest_expiry = placement.map_or_else(
            || {
                let creating = deadline.saturating_duration_since(Instant::now());
                now.saturating_add(creating.as_millis() as u64)
                    .saturating_add(u64::from(lease_seconds) * 1000)
            },
            |placement| placement.expires_at_ms(),
        );
        let reject = || {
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
                let (Some(policy), Some(profile)) = (policy.as_ref(), profile.as_ref()) else {
                    return Ok(Some(ProfileUnavailable));
                };
                profile.resources.validate_vcpu()?;
                let valid_lease = placement.map_or(
                    lease_seconds > 0 && lease_seconds <= policy.maximum_seconds,
                    |placement| placement.valid_lease(now, policy.maximum_seconds),
                );
                let funded = lease_deadline.is_none_or(|deadline| latest_expiry <= deadline);
                (!(valid_lease && funded)).then_some(InvalidLease)
            };
            Ok(reason)
        };
        let order_ends_at_ms = now.saturating_add(
            deadline
                .saturating_duration_since(Instant::now())
                .as_millis() as u64,
        );
        let if_stopped = placement
            .map(|placement| placement.stopped(enrollment, &request))
            .transpose()?;
        let admission = match placement {
            Some(placement) => store
                .admit_hosted_placement(
                    attempt,
                    &digest,
                    &local,
                    limits,
                    sandbox_type,
                    placement.admission(if_stopped.as_ref(), order_ends_at_ms),
                    reject,
                )
                .map_err(super::placement::placement_conflict)?,
            None => store.admit_hosted_for_type(
                attempt,
                &digest,
                &local,
                limits,
                sandbox_type,
                reject,
            )?,
        };
        drop(store);
        if let HostedAdmission::Outcome(outcome) = admission
            && !(placement.is_some() && matches!(outcome, wire::CreateOutcome::Pending { .. }))
        {
            return Ok(outcome);
        }
        if let Some(placement) = placement {
            let profile =
                profile.ok_or(RuntimeError::Conflict("placement profile is unavailable"))?;
            return self.launch_placement(
                enrollment, request, placement, &profile, versioned, deadline,
            );
        }
        let profile = profile.expect("admitted profile");
        let max = policy.expect("admitted lease policy").maximum_seconds;
        let started = match (snapshot, &self.backend) {
            (Some(snapshot), Backend::Node(node)) => node
                .call(NodeRequest::RestoreDisk {
                    id,
                    snapshot: snapshot.snapshot_id,
                    hosted: Some(crate::backup::HostedSource {
                        account_id: enrollment.account_id.clone(),
                        sandbox_id: snapshot.sandbox_id,
                        sandbox_type: versioned.then(|| crate::backup::SnapshotType {
                            id: request.profile_id.clone(),
                            revision: request.profile_revision.clone(),
                        }),
                        revision_switch: snapshot.profile_revision.map(|saved_revision| {
                            crate::backup::RestoreRevision {
                                saved_revision,
                                current: crate::backup::SnapshotType {
                                    id: request.profile_id.clone(),
                                    revision: request.profile_revision.clone(),
                                },
                                enrolled_revision: enrollment
                                    .profiles
                                    .get(&request.profile_id)
                                    .map(|profile| profile.revision.clone()),
                            }
                        }),
                        host_id: Some(enrollment.host_id.clone()),
                    }),
                    lease: Some((lease_seconds, max)),
                    profile: Box::new((*profile).clone()),
                    register_by_us: node.create_deadline_us(),
                    expires_at_us: node.bounded_restore_deadline_us(
                        deadline.saturating_duration_since(Instant::now()),
                    ),
                })
                .map_err(RuntimeError::from)
                .and_then(Self::check_host_capacity),
            (Some(_), Backend::Fake(_)) => Err(RuntimeError::Backup(pp_api::BackupError::Disabled)),
            (None, backend) => {
                let expires_at_us = match backend {
                    Backend::Node(node) => node.bounded_create_deadline_us(
                        deadline.saturating_duration_since(Instant::now()),
                    ),
                    Backend::Fake(_) => 0,
                };
                self.start_vm_with_deadline(id, &profile, expires_at_us, Some((lease_seconds, max)))
            }
        };
        let ready_ms = match started {
            Ok(NodeReply::HostedReady { ready_at_ms }) if Instant::now() < deadline => ready_at_ms,
            Ok(NodeReply::ImageNotInstalled) => {
                self.store()?
                    .reject_pending_hosted(id, wire::RejectionReason::ProfileUnavailable)?
                    .ok_or(RuntimeError::Conflict(
                        "hosted attempt is no longer pending",
                    ))?;
                tracing::warn!(
                    sandbox = %id,
                    profile = %request.profile_id,
                    image = %profile.guest.image_ref,
                    "hosted sandbox image is not installed",
                );
                return Err(RuntimeError::ImageNotInstalled {
                    profile: request.profile_id,
                    image: profile.guest.image_ref.clone(),
                });
            }
            Ok(reply @ (NodeReply::ImageUnchecked | NodeReply::RestoreNotStarted)) => {
                // The node did nothing yet, so the same attempt may come again.
                if !self.store()?.withdraw_pending_hosted(id)? {
                    return Err(RuntimeError::Conflict(
                        "hosted attempt is no longer pending",
                    ));
                }
                return Err(match reply {
                    NodeReply::ImageUnchecked => RuntimeError::ImageUnchecked,
                    _ => {
                        self.let_restore_go_first(RESTORE_TURN)?;
                        RuntimeError::RestoreNotStarted
                    }
                });
            }
            Err(error @ RuntimeError::Driver(VmmError::RoomBusy)) => {
                // Nothing was created, so the same attempt may come again.
                self.backend.delete(id)?;
                if !self.store()?.withdraw_pending_hosted(id)? {
                    return Err(RuntimeError::Conflict(
                        "hosted attempt is no longer pending",
                    ));
                }
                return Err(error);
            }
            Err(RuntimeError::Capacity(_)) => {
                self.backend.delete(id)?;
                return self
                    .store()?
                    .reject_pending_hosted(id, wire::RejectionReason::Capacity)?
                    .ok_or(RuntimeError::Conflict(
                        "hosted attempt is no longer pending",
                    ));
            }
            started => {
                let disk_size_mismatch =
                    switches_revision && matches!(&started, Ok(NodeReply::RestoreDiskSizeMismatch));
                let image_unusable = matches!(
                    &started,
                    Ok(NodeReply::ImageUnusable) | Err(RuntimeError::ImageUnusable)
                );
                let reason = if image_unusable {
                    "image_unusable"
                } else if matches!(&started, Ok(NodeReply::RegistrationExpired))
                    || Instant::now() >= deadline
                {
                    "deadline_exceeded"
                } else {
                    match &started {
                        Ok(NodeReply::RestoreDiskSizeMismatch) => "restore_disk_size_mismatch",
                        Ok(NodeReply::Backup(crate::backup::Reply::Error(error)))
                        | Err(RuntimeError::Backup(error)) => error.restore_reason(),
                        _ => "readiness_failed",
                    }
                };
                let error = started.err().map(|error| error.to_string());
                tracing::warn!(sandbox = %id, reason, error, "hosted sandbox did not become ready");
                if !disk_size_mismatch && !image_unusable {
                    self.backend.delete(id)?;
                }
                return self
                    .store()?
                    .fail_hosted(id, reason, from_ms(now_ms()?)?)?
                    .ok_or(RuntimeError::Conflict(
                        "hosted attempt is no longer pending",
                    ));
            }
        };
        let expires_at_ms = ready_ms + u64::from(lease_seconds) * 1000;
        let sandbox = wire::Sandbox {
            target: enrollment.initial_target(id),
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
        let grant = request.binding.map(|binding| {
            continuation(
                enrollment,
                sandbox.target.clone(),
                binding,
                sandbox.lease.expires_at.clone(),
            )
        });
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
        self.idle_sleep.track(&store, id, true);
        Ok(store.publish_hosted(
            attempt,
            &HostedRecord {
                sandbox,
                grant,
                expires_at_ms,
                boot_id,
            },
        )?)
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
        let held = pp_vmm::retained_cutover_held();
        if held && matches!(self.backend, Backend::Fake(_)) {
            return Ok(());
        }
        let id = target.sandbox_id;
        let lock = self.sandbox_lock(id, "expire_hosted")?;
        let Ok(_guard) = lock.try_lock() else {
            return Ok(());
        };
        if !held {
            self.resolve_hosted_lease(id)?;
        }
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
        if held {
            let store = self.store()?;
            if store.pending_hosted_lease(id)?.is_none()
                && !store.hosted_backup_undecided(target)?
            {
                store.defer_hosted_backup_policy(target)?;
            }
        }
        if matches!(self.backend, Backend::Fake(_)) {
            self.retire_hosted(id)?;
            self.store()?.finish_hosted_expiry(id)?;
            if self.release_hosted_disks.load(Ordering::Acquire) {
                self.release_hosted_disk(target, Instant::now() + DISK_NODE_TIMEOUT, true)?;
            }
            return Ok(());
        }
        self.observe_hosted_stop(id)
    }

    pub(super) fn observe_hosted_stop(&self, id: Uuid) -> Result<(), RuntimeError> {
        use pp_vmm::LeaseStatus;
        match self.backend.call(NodeRequest::HostedLeaseStatus { id })? {
            NodeReply::LeaseStatus(LeaseStatus::Live) => Ok(()),
            NodeReply::LeaseStatus(LeaseStatus::Retired { expired, .. }) => {
                let capture =
                    if self.loaded_backup_policy().is_none() || pp_vmm::retained_cutover_held() {
                        let store = self.store()?;
                        if let Some((sandbox, false)) = store.sandbox(id)?
                            && sandbox.state != SandboxState::Dead
                            && ensure_unprotected(&sandbox).is_ok()
                            && let Some(target) = store.hosted_target(id)?
                        {
                            store.defer_hosted_backup_policy(&target)?;
                        }
                        Ok(())
                    } else if !self.release_hosted_disks.load(Ordering::Acquire) {
                        self.capture_on_hosted_stop(id)
                    } else {
                        Ok(())
                    };
                if expired {
                    self.store()?.finish_hosted_expiry(id)?;
                } else {
                    self.store()?.mark_sandbox_dead(id)?;
                }
                capture
            }
            NodeReply::LeaseStatus(LeaseStatus::Quarantined { expired }) => {
                if expired {
                    self.store()?.finish_hosted_expiry(id)?;
                } else {
                    self.mark_sandbox_dead(id)?;
                }
                Ok(())
            }
            NodeReply::LeaseStatus(LeaseStatus::Missing) => {
                match self.store()?.mark_sandbox_dead(id) {
                    Ok(()) | Err(StoreError::SandboxMissing(_)) => Ok(()),
                    Err(error) => Err(error.into()),
                }
            }
            _ => Err(VmmError::Driver("unexpected hosted lease status".into()).into()),
        }
    }

    pub(crate) fn release_finished_hosted_disks(&self) -> Result<usize, RuntimeError> {
        let release = self.release_hosted_disks.load(Ordering::Acquire);
        if pp_vmm::retained_cutover_held() || (!release && !self.has_hosted()) {
            return Ok(0);
        }
        let Ok(mut cursor) = self.release_cursor.try_lock() else {
            return Ok(0);
        };
        let deadline = Instant::now() + DISK_SWEEP_BUDGET;
        let policy = self.backup_policy();
        let include_legacy_captures = policy.hosted && policy.on_stop;
        let mut targets = self.read_store()?.hosted_disks_to_release(
            self.backend.id(),
            *cursor,
            DISK_SWEEP_BATCH,
            !release,
            include_legacy_captures,
        )?;
        if targets.is_empty() && *cursor != Uuid::nil() {
            *cursor = Uuid::nil();
            targets = self.read_store()?.hosted_disks_to_release(
                self.backend.id(),
                *cursor,
                DISK_SWEEP_BATCH,
                !release,
                include_legacy_captures,
            )?;
        }
        if targets.is_empty() {
            return Ok(0);
        }
        if matches!(&self.backend, Backend::Node(_))
            && let Ok(NodeReply::Inventory { backup, .. }) =
                self.hosted_disk_node(NodeRequest::Inventory, deadline)
        {
            self.update_backup_policy(backup.map(|(policy, _)| policy));
        }
        let next = std::sync::atomic::AtomicUsize::new(0);
        let released = std::sync::atomic::AtomicUsize::new(0);
        thread::scope(|scope| {
            let scan = || -> Result<(), RuntimeError> {
                while Instant::now() < deadline {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(target) = targets.get(index) else {
                        break;
                    };
                    let lock = self.sandbox_lock(target.sandbox_id, "release_hosted_disk")?;
                    let Ok(_guard) = lock.try_lock() else {
                        continue;
                    };
                    match self.release_hosted_disk(target, deadline, release) {
                        Ok(done) => {
                            released.fetch_add(usize::from(done), Ordering::Relaxed);
                        }
                        Err(error) => self.handle_reconciliation_error(target.sandbox_id, error)?,
                    }
                }
                Ok(())
            };
            let workers: Vec<_> = (0..DISK_SWEEP_WORKERS.min(targets.len()))
                .map(|_| scope.spawn(scan))
                .collect();
            for worker in workers {
                worker.join().map_err(|_| RuntimeError::Poisoned)??;
            }
            Ok::<_, RuntimeError>(())
        })?;
        if let Some(last) = targets.get(
            next.load(Ordering::Relaxed)
                .min(targets.len())
                .saturating_sub(1),
        ) {
            *cursor = last.sandbox_id;
        }
        Ok(released.load(Ordering::Relaxed))
    }

    pub(super) fn hosted_disk_node(
        &self,
        request: NodeRequest,
        deadline: Instant,
    ) -> Result<NodeReply, RuntimeError> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        self.hosted_disk_node_within(request, remaining.min(DISK_NODE_TIMEOUT))
    }

    pub(super) fn hosted_disk_node_within(
        &self,
        request: NodeRequest,
        remaining: Duration,
    ) -> Result<NodeReply, RuntimeError> {
        if remaining.is_zero() {
            return Err(VmmError::Driver("hosted disk sweep budget exceeded".into()).into());
        }
        match &self.backend {
            Backend::Node(node) => Ok(node.call_with_timeout(request, Some(remaining))?),
            Backend::Fake(_) => self.backend.call(request),
        }
    }

    fn release_hosted_disk(
        &self,
        target: &wire::Target,
        deadline: Instant,
        release: bool,
    ) -> Result<bool, RuntimeError> {
        use crate::backup::Reply;
        use pp_api::{BackupError, BackupStatus};
        use pp_vmm::LeaseStatus;
        {
            let store = self.read_store()?;
            if store.placement_fenced(target)?
                || store
                    .hosted_record(target)?
                    .is_some_and(|record| !super::placement::placement_boot_current(&record))
            {
                return Ok(false);
            }
        }
        let id = target.sandbox_id;
        let Some(policy) = self
            .loaded_backup_policy()
            .or_else(|| matches!(self.backend, Backend::Fake(_)).then(Default::default))
        else {
            return Ok(false);
        };
        let on_stop = policy.hosted && policy.on_stop;
        let record = {
            let store = self.read_store()?;
            if store.pending_hosted_lease(id)?.is_some() {
                return Ok(false);
            }
            store.hosted_record(target)?
        };
        let Some(record) = record else {
            return Ok(false);
        };
        if record.sandbox.state == wire::SandboxState::Running {
            match self.hosted_disk_node(NodeRequest::HostedLeaseStatus { id }, deadline)? {
                NodeReply::LeaseStatus(LeaseStatus::Live | LeaseStatus::Quarantined { .. }) => {
                    return Ok(false);
                }
                NodeReply::LeaseStatus(LeaseStatus::Retired { expired: true, .. }) => {
                    self.store()?.finish_hosted_expiry(id)?
                }
                NodeReply::LeaseStatus(LeaseStatus::Retired { .. } | LeaseStatus::Missing) => {
                    self.store()?.mark_sandbox_dead(id)?
                }
                _ => return Err(VmmError::Driver("unexpected hosted lease status".into()).into()),
            }
        } else if !matches!(
            record.sandbox.state,
            wire::SandboxState::Expired | wire::SandboxState::Stopped
        ) {
            return Ok(false);
        }
        let (sandbox, disk, final_capture) = {
            let store = self.store()?;
            let Some((sandbox, false)) = store.sandbox(id)? else {
                return Ok(false);
            };
            if sandbox.node_id != self.backend.id()
                || sandbox.state != SandboxState::Dead
                || ensure_unprotected(&sandbox).is_err()
            {
                return Ok(false);
            }
            if store.hosted_backup_undecided(target)? {
                // The policy at the first decision governs an undecided disk.
                // Existing owed receipts survive later policy changes.
                store.settle_hosted_backup_policy(target, on_stop)?;
            }
            (
                sandbox,
                store.hosted_disk(target)?,
                store.has_hosted_final_capture(target)?,
            )
        };
        if disk.is_released()
            || (!release
                && (!matches!(disk, HostedDisk::Capture(_)) || (!final_capture && !on_stop)))
        {
            return Ok(false);
        }
        let final_backup_deadline =
            deadline.min(Instant::now() + super::idle_sleep::WAIT_FOR_IDLE_SLEEP);
        self.wait_for_idle_sleep(id, final_backup_deadline)?;
        // The runtime only supplies Dead to a capture request after the
        // node confirmed the sandbox stopped. A scheduled export can still
        // be pending when that happens, then complete with a Running source.
        let stopped_capture = |snapshot: &pp_api::StateSnapshot| {
            snapshot.source.id == id && snapshot.source.state == SandboxState::Dead
        };
        // The backup of an earlier copy, or one from before this copy ran, says that too.
        let of_this_run = |snapshot: &pp_api::StateSnapshot| {
            stopped_capture(snapshot)
                && release::made_since(snapshot, &record.sandbox.lease.ready_at)
        };
        // With backups off, a backup that someone asked for does not lead to another one.
        let owed = on_stop
            || final_capture
            || (release && policy.captures_enabled() && disk != HostedDisk::Retained);
        let captured = if let HostedDisk::Capture(Some(capture)) = disk {
            match self.get_hosted_capture(target, capture, deadline) {
                Ok(Reply::Snapshot(snapshot))
                    if snapshot.status == BackupStatus::Complete
                        && stopped_capture(&snapshot)
                        // Without backups nothing newer would ever come.
                        && (!owed || of_this_run(&snapshot)) =>
                {
                    self.reset_stop_retry(id);
                    if !release {
                        self.store()?.confirm_hosted_disk_backup(target, capture)?;
                        return Ok(false);
                    }
                    true
                }
                Ok(Reply::Snapshot(snapshot)) if snapshot.status == BackupStatus::Pending => {
                    return Ok(false);
                }
                Ok(Reply::Snapshot(snapshot))
                    if snapshot.status == BackupStatus::Failed && stopped_capture(&snapshot) =>
                {
                    self.record_stop_upload_failure(id, capture);
                    false
                }
                Ok(_) | Err(RuntimeError::Backup(BackupError::Missing)) => false,
                Err(error) => return Err(error),
            }
        } else {
            false
        };
        if !captured && owed {
            match self.hosted_disk_node(NodeRequest::HostedLeaseStatus { id }, deadline)? {
                NodeReply::LeaseStatus(LeaseStatus::Missing) => {
                    if !release {
                        return Ok(false);
                    }
                    // Older nodes can report ordinary Missing. Only the distinct
                    // confirmation response establishes that storage is absent.
                    if !matches!(
                        self.hosted_disk_node(
                            NodeRequest::ConfirmHostedDiskMissing { id },
                            deadline
                        )?,
                        NodeReply::HostedDiskMissing(true)
                    ) {
                        return Ok(false);
                    }
                    self.store()?.set_hosted_disk(target, HostedDisk::Lost)?;
                    self.reset_stop_retry(id);
                    tracing::warn!(sandbox = %id, host = %target.host_id, "final hosted sandbox state lost");
                    return Ok(true);
                }
                NodeReply::LeaseStatus(LeaseStatus::Live | LeaseStatus::Quarantined { .. }) => {
                    return Ok(false);
                }
                NodeReply::LeaseStatus(LeaseStatus::Retired { .. }) => {}
                _ => return Err(VmmError::Driver("unexpected hosted lease status".into()).into()),
            }
            if disk == HostedDisk::Capture(None)
                && let NodeReply::Backup(Reply::Snapshot(snapshot)) = self.hosted_disk_node(
                    NodeRequest::ReleaseHostedDisk {
                        id,
                        captured: false,
                        probe_only: true,
                    },
                    deadline,
                )?
            {
                let stopped = of_this_run(&snapshot);
                if stopped {
                    self.store()?
                        .set_hosted_final_capture(target, Some(snapshot.id))?;
                    if snapshot.status == BackupStatus::Failed {
                        self.record_stop_upload_failure(id, snapshot.id);
                    }
                }
                if snapshot.status == BackupStatus::Pending
                    || (stopped && snapshot.status == BackupStatus::Complete)
                {
                    return Ok(false);
                }
            }
            self.submit_stopped_capture(target, sandbox, final_backup_deadline)?;
            return Ok(false);
        }
        if !release {
            return Ok(false);
        }
        match self.hosted_disk_node(
            NodeRequest::ReleaseHostedDisk {
                id,
                captured,
                probe_only: false,
            },
            deadline,
        )? {
            NodeReply::LeaseUpdated(true) => {
                self.store()?
                    .set_hosted_disk(target, HostedDisk::Released)?;
                self.reset_stop_retry(id);
                Ok(true)
            }
            NodeReply::LeaseUpdated(false) => Ok(false),
            NodeReply::Backup(Reply::Snapshot(snapshot)) => {
                if stopped_capture(&snapshot) {
                    self.store()?
                        .set_hosted_final_capture(target, Some(snapshot.id))?;
                } else if !captured {
                    self.store()?
                        .set_hosted_disk(target, HostedDisk::Capture(None))?;
                }
                Ok(false)
            }
            _ => Err(VmmError::Driver("unexpected hosted disk release response".into()).into()),
        }
    }

    fn capture_on_hosted_stop(&self, id: Uuid) -> Result<(), RuntimeError> {
        let policy = self.backup_policy();
        if !policy.hosted || !policy.on_stop {
            return Ok(());
        }
        let store = self.read_store()?;
        let Some((mut sandbox, false)) = store.sandbox(id)? else {
            return Ok(());
        };
        if sandbox.state == SandboxState::Dead || ensure_unprotected(&sandbox).is_err() {
            return Ok(());
        }
        let target = store
            .hosted_target(id)?
            .ok_or(RuntimeError::NotFound("sandbox not found"))?;
        // An expiry recorded during a policy gap or cutover waits for the
        // sweep's policy, even if policy has loaded by the time the VM retires.
        if store.hosted_backup_undecided(&target)? || store.has_hosted_final_capture(&target)? {
            return Ok(());
        }
        drop(store);
        self.store()?.set_hosted_final_capture(&target, None)?;
        if pp_vmm::retained_cutover_held() {
            return Ok(());
        }
        self.wait_for_idle_sleep(id, Instant::now() + super::idle_sleep::WAIT_FOR_IDLE_SLEEP)?;
        // The node has already retired the sandbox. The receipt remains owed until upload succeeds.
        sandbox.state = SandboxState::Dead;
        self.submit_stopped_capture(&target, sandbox, Instant::now() + DISK_NODE_TIMEOUT)
    }

    fn submit_stopped_capture(
        &self,
        target: &wire::Target,
        sandbox: pp_api::Sandbox,
        deadline: Instant,
    ) -> Result<(), RuntimeError> {
        use pp_api::BackupError;
        let id = sandbox.id;
        if !self.take_stop_retry(id) {
            return Ok(());
        }
        self.store()?.set_hosted_final_capture(target, None)?;
        match self.submit_capture(
            sandbox,
            Some(target.account_id.clone()),
            true,
            true,
            Some(deadline),
        ) {
            Ok(snapshot) => {
                self.record_stop_attempt(id, false);
                self.store()?
                    .set_hosted_final_capture(target, Some(snapshot.id))?;
            }
            Err(RuntimeError::Backup(BackupError::Busy)) => self.retry_stop_next_sweep(id),
            Err(RuntimeError::Driver(VmmError::CaptureUnconfirmed)) => {
                self.record_stop_attempt(id, true);
                tracing::warn!(sandbox = %id, "final hosted backup capture is unconfirmed; will retry");
            }
            Err(error) => {
                self.record_stop_attempt(id, true);
                return Err(error);
            }
        }
        Ok(())
    }

    pub(super) fn reconcile_hosted_leases(&self) -> Result<(), RuntimeError> {
        if !self.has_hosted() || pp_vmm::retained_cutover_held() {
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
        if pp_vmm::retained_cutover_held() {
            return Err(VmmError::SleepBusy.into());
        }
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
        let lease_deadline = store.elastic_lease_deadline()?;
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
                    || lease_deadline.is_some_and(|deadline| expires_at > deadline)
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

    pub(super) fn get_hosted_capture(
        &self,
        target: &wire::Target,
        capture: Uuid,
        deadline: Instant,
    ) -> Result<crate::backup::Reply, RuntimeError> {
        let left = deadline.saturating_duration_since(Instant::now());
        self.get_hosted_capture_within(target, capture, left.min(DISK_NODE_TIMEOUT))
    }

    /// Reads from the storage if the backup has ended.
    pub(super) fn get_hosted_capture_within(
        &self,
        target: &wire::Target,
        capture: Uuid,
        limit: Duration,
    ) -> Result<crate::backup::Reply, RuntimeError> {
        use crate::backup::{HostedSource, Request};
        self.backup_call_within(
            Request::Get {
                id: capture,
                hosted: Some(HostedSource {
                    account_id: target.account_id.clone(),
                    sandbox_id: target.sandbox_id,
                    sandbox_type: None,
                    revision_switch: None,
                    host_id: None,
                }),
            },
            Some(limit),
        )
    }

    fn lookup_delete_capture(
        &self,
        target: &wire::Target,
        capture: Uuid,
        ready_at: &str,
        deadline: Instant,
    ) -> DeleteCapture {
        use crate::backup::Reply;
        use pp_api::{BackupError, BackupStatus};
        match self.get_hosted_capture(target, capture, deadline) {
            Ok(Reply::Snapshot(snapshot)) if snapshot.source.id == target.sandbox_id => {
                match snapshot.status {
                    // One from before this copy ran can say that the sandbox was stopped, too.
                    BackupStatus::Complete
                        if snapshot.source.state == SandboxState::Dead
                            && release::made_since(&snapshot, ready_at) =>
                    {
                        DeleteCapture::Complete
                    }
                    BackupStatus::Complete => DeleteCapture::NonFinal,
                    BackupStatus::Pending => DeleteCapture::Pending(capture),
                    _ => DeleteCapture::Missing,
                }
            }
            Err(RuntimeError::Backup(BackupError::Missing)) => DeleteCapture::Missing,
            _ => DeleteCapture::Unknown,
        }
    }

    fn probe_delete_capture(
        &self,
        target: &wire::Target,
        ready_at: &str,
        deadline: Instant,
    ) -> DeleteCapture {
        use crate::backup::Reply;
        use pp_api::BackupStatus;
        let id = target.sandbox_id;
        match self.hosted_disk_node(
            NodeRequest::ReleaseHostedDisk {
                id,
                captured: false,
                probe_only: true,
            },
            deadline,
        ) {
            Ok(NodeReply::Backup(Reply::Snapshot(snapshot))) if snapshot.source.id == id => {
                match snapshot.status {
                    BackupStatus::Pending => DeleteCapture::Pending(snapshot.id),
                    BackupStatus::Complete => {
                        // The probe can return a local index entry. Read the manifest
                        // separately before trusting that the backup still exists.
                        match self.lookup_delete_capture(target, snapshot.id, ready_at, deadline) {
                            DeleteCapture::Missing => DeleteCapture::MissingManifest,
                            status => status,
                        }
                    }
                    _ => DeleteCapture::Missing,
                }
            }
            Ok(NodeReply::LeaseUpdated(false)) => DeleteCapture::Missing,
            Err(RuntimeError::Driver(VmmError::SleepBusy)) => DeleteCapture::Reading,
            _ => DeleteCapture::Unknown,
        }
    }

    fn capture_before_hosted_delete(
        &self,
        target: &wire::Target,
        sandbox: &pp_api::Sandbox,
        ready_at: &str,
        disk: HostedDisk,
        deadline: Instant,
        owed: bool,
    ) {
        let id = sandbox.id;
        if sandbox.state == SandboxState::Dead {
            let mut status = match disk {
                HostedDisk::Capture(Some(capture)) => {
                    self.lookup_delete_capture(target, capture, ready_at, deadline)
                }
                _ => self.probe_delete_capture(target, ready_at, deadline),
            };
            while let DeleteCapture::Pending(capture) = status {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    // That upload has one try, and the disk goes now. Copy it once more.
                    break;
                }
                thread::sleep(remaining.min(Duration::from_millis(200)));
                if Instant::now() >= deadline {
                    break;
                }
                status = self.lookup_delete_capture(target, capture, ready_at, deadline);
                if status == DeleteCapture::Missing {
                    status = DeleteCapture::Unknown;
                }
            }
            match status {
                DeleteCapture::Complete | DeleteCapture::Reading => return,
                DeleteCapture::MissingManifest | DeleteCapture::Unknown => {
                    status.warn_unverified(id);
                }
                DeleteCapture::Missing | DeleteCapture::NonFinal | DeleteCapture::Pending(_) => {}
            }
        }
        match self.capture_before_stop(sandbox, deadline, owed) {
            Err(RuntimeError::Driver(VmmError::CaptureUnconfirmed)) => {
                // Get one answer even when the capture used the request budget.
                // Delete itself decides whether a reader still holds this disk.
                self.probe_delete_capture(target, ready_at, Instant::now() + DISK_NODE_TIMEOUT)
                    .warn_unverified(id);
            }
            Err(RuntimeError::Backup(pp_api::BackupError::Busy)) | Ok(()) => {}
            Err(error) => {
                tracing::warn!(sandbox = %id, %error, "could not verify final backup before delete");
            }
        }
    }

    pub(crate) fn hosted_delete(
        &self,
        mut request: wire::Delete,
    ) -> Result<wire::DeleteOutcome, RuntimeError> {
        ensure_hosted_delete_unheld()?;
        let id = request.target.sandbox_id;
        let deadline = deadline(&request.budget, now_ms()?);
        request.budget = EMPTY_BUDGET;
        let digest = fingerprint(&request)?;
        let target = &request.target;
        let receipt = mutation(target, "delete", "", &request.operation_id, &digest);
        // Fence the exact pending generation before joining its worker.
        // Bind the operation ID first so a conflicting retry cannot fence a
        // different target as a side effect.
        let cancel_pending = if target.generation > 1 && Instant::now() < deadline {
            let pending = self.store()?.pending_placement(id)?.as_ref() == Some(target);
            if pending {
                self.settle_release(target)?;
                let store = self.store()?;
                let admitted = match store.hosted_receipt::<wire::DeleteOutcome>(receipt)? {
                    HostedReceipt::Complete(outcome) => return Ok(outcome),
                    HostedReceipt::Conflict => false,
                    HostedReceipt::Missing => store.begin_hosted_delete(receipt)?,
                    HostedReceipt::InProgress => true,
                };
                if admitted {
                    store.delete_placement(target)?;
                }
                admitted
            } else {
                false
            }
        } else {
            false
        };
        if cancel_pending {
            self.delete_placement_node(target)?;
        }
        let lock = self.sandbox_lock(id, "hosted_delete")?;
        let wait_deadline = deadline.min(Instant::now() + super::idle_sleep::WAIT_FOR_IDLE_SLEEP);
        let busy_deadline = answer_before(wait_deadline);
        let _guard = if self.idle_sleep.enabled() {
            match super::idle_sleep::lock_sleep_operation(&lock, busy_deadline) {
                Err(error @ RuntimeError::Driver(VmmError::SleepBusy)) => {
                    return match self.store()?.hosted_receipt(receipt)? {
                        HostedReceipt::Complete(outcome) => Ok(outcome),
                        HostedReceipt::Missing => Err(hosted_delete_busy(id)),
                        // An earlier try of this delete was accepted, so it stays final.
                        HostedReceipt::InProgress | HostedReceipt::Conflict => Err(error),
                    };
                }
                guard => guard?,
            }
        } else {
            lock.lock().map_err(|_| RuntimeError::Poisoned)?
        };
        ensure_hosted_delete_unheld()?;
        self.storage.require_available()?;
        let mut store = self.store()?;
        let reject = |reason: &str| wire::DeleteOutcome::Rejected {
            operation_id: request.operation_id.clone(),
            reason: reason.into(),
        };
        let needs_receipt = match store.hosted_receipt(receipt)? {
            HostedReceipt::Complete(outcome) => return Ok(outcome),
            HostedReceipt::Conflict => return Ok(reject("operation_conflict")),
            HostedReceipt::Missing => true,
            HostedReceipt::InProgress => false,
        };
        if !cancel_pending && Instant::now() >= deadline {
            return Ok(reject("deadline_exceeded"));
        }
        if store.hosted_record(target)?.is_none() {
            if target.generation <= 1
                || target.generation > 9_007_199_254_740_991
                || store
                    .hosted_target(id)?
                    .is_some_and(|current| current.generation >= target.generation)
            {
                return Ok(reject("not_found"));
            }
            drop(store);
            self.settle_release(target)?;
            store = self.store()?;
            if needs_receipt && !store.begin_hosted_delete(receipt)? {
                return Ok(reject("operation_conflict"));
            }
            store.delete_placement(target)?;
            let pending = store.pending_placement(id)?.as_ref() == Some(target);
            drop(store);
            if pending && !cancel_pending {
                self.delete_placement_node(target)?;
            }
            let outcome = wire::DeleteOutcome::Absent {
                target: target.clone(),
                operation_id: request.operation_id.clone(),
                observed_at: from_ms(now_ms()?)?,
            };
            store = self.store()?;
            if pending {
                store.fail_hosted(id, "deleted_during_placement", from_ms(now_ms()?)?)?;
            }
            store.finish_placement_delete(receipt, &outcome)?;
            return Ok(outcome);
        }
        drop(store);
        self.resolve_hosted_lease(id)?;
        self.settle_release(target)?;
        let store = self.store()?;
        let record = store
            .hosted_record(target)?
            .ok_or(RuntimeError::NotFound("sandbox not found"))?;
        let policy = self.loaded_backup_policy();
        let disk = store.hosted_disk(&request.target)?;
        let owed = matches!(
            record.sandbox.state,
            wire::SandboxState::Expired | wire::SandboxState::Stopped
        ) && matches!(disk, HostedDisk::Capture(_))
            && store.has_hosted_final_capture(&request.target)?;
        if policy.is_none() && !disk.is_released() {
            tracing::warn!(sandbox = %id, "backup policy unavailable before delete; final backup skipped");
        }
        let backup_due = !disk.is_released()
            && policy.is_some_and(|policy| owed || (policy.hosted && policy.on_stop))
            && !store.hosted_disk_backup_confirmed(&request.target, disk)?;
        let superseded = store.placement_superseded(target)?;
        if (backup_due || owed)
            && !superseded
            && !super::placement::placement_confirmed(&store, &record)?
        {
            return Err(VmmError::BootConfirmationRequired.into());
        }
        let sandbox = if backup_due {
            store.sandbox(id)?.map(|(sandbox, _)| sandbox)
        } else {
            None
        };
        drop(store);
        let deleting = record.sandbox.state != wire::SandboxState::Deleted;
        if deleting {
            self.quiesce_for_delete(id, busy_deadline)
                .map_err(|error| match error {
                    RuntimeError::Driver(VmmError::SleepBusy) if needs_receipt => {
                        hosted_delete_busy(id)
                    }
                    error => error,
                })?;
        }
        // The hold can become active while we wait for the node. A refused
        // delete must leave the receipt, catalog and disk available for retry.
        ensure_hosted_delete_unheld()?;
        if Instant::now() >= deadline {
            return Ok(reject("deadline_exceeded"));
        }
        if needs_receipt && !self.store()?.begin_hosted_delete(receipt)? {
            return Ok(reject("operation_conflict"));
        }
        if deleting {
            if let Some(sandbox) = sandbox {
                self.capture_before_hosted_delete(
                    &request.target,
                    &sandbox,
                    &record.sandbox.lease.ready_at,
                    disk,
                    wait_deadline,
                    owed,
                );
            }
            ensure_hosted_delete_unheld()?;
            // Fence the predecessor before dispatching even the legacy delete.
            // A lost reply must not allow a retained-disk placement to race it.
            self.store()?.delete_placement(target)?;
            let deleted = if target.generation > 1 && !superseded {
                self.delete_placement_node(target)
            } else {
                self.backend.delete(id)
            };
            deleted.map_err(|error| {
                if matches!(error, RuntimeError::Driver(VmmError::SleepBusy)) {
                    RuntimeError::Backup(pp_api::BackupError::Busy)
                } else {
                    error
                }
            })?;
            self.reset_stop_retry(id);
        }
        let outcome = wire::DeleteOutcome::Absent {
            target: request.target.clone(),
            operation_id: request.operation_id.clone(),
            observed_at: from_ms(now_ms()?)?,
        };
        self.store()?.finish_hosted_delete(id, receipt, &outcome)?;
        Ok(outcome)
    }

    fn delete_placement_node(&self, target: &wire::Target) -> Result<(), RuntimeError> {
        match self.backend.call(NodeRequest::DeletePlacement {
            id: target.sandbox_id,
            generation: target.generation,
        })? {
            NodeReply::Ok => Ok(()),
            _ => Err(RuntimeError::Conflict(
                "node did not confirm placement deletion",
            )),
        }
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
        drop(store);
        if request.draining {
            self.cancel_idle_sleeps();
        }
        Ok(outcome)
    }
}

#[derive(PartialEq)]
enum DeleteCapture {
    Complete,
    NonFinal,
    Reading,
    Pending(Uuid),
    Missing,
    MissingManifest,
    Unknown,
}

impl DeleteCapture {
    fn warn_unverified(self, id: Uuid) {
        match self {
            Self::Missing | Self::MissingManifest | Self::NonFinal => {
                tracing::warn!(sandbox = %id, "final backup missing before delete");
            }
            Self::Unknown => {
                tracing::warn!(sandbox = %id, "could not verify final backup before delete");
            }
            Self::Complete | Self::Reading | Self::Pending(_) => {}
        }
    }
}

fn ensure_hosted_delete_unheld() -> Result<(), RuntimeError> {
    if pp_vmm::retained_cutover_held() {
        return Err(RuntimeError::Conflict(
            "retained disk cutover hold is active",
        ));
    }
    Ok(())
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

pub(super) fn continuation(
    enrollment: &HostedEnrollment,
    target: wire::Target,
    binding: wire::BindingRequest,
    lease_expires_at: String,
) -> wire::ContinuationGrant {
    wire::ContinuationGrant {
        target,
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
