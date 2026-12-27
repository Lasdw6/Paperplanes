use super::{Backend, Runtime, RuntimeError, ensure_unprotected};
use crate::{
    backup::{CapturePlacement, HostedSource, Policy, Reply, Request},
    node::{NodeReply, NodeRequest},
};
use pp_api::{BackupError, BackupStatus, CreateSandbox, Sandbox, StateSnapshot, StateSnapshots};
use pp_profile::Profile;
use pp_vmm::VmmError;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};
use uuid::Uuid;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SnapshotSource {
    pub sandbox_id: Uuid,
    pub snapshot_id: Uuid,
}

#[derive(Default)]
pub(super) struct Schedule {
    policy: Policy,
    next_due: HashMap<Uuid, Instant>,
    stop_retries: HashMap<Uuid, Instant>,
}

impl Runtime {
    pub(super) fn update_backup_policy(&self, policy: Option<Policy>) {
        self.backup
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .policy = policy.unwrap_or_default();
    }

    pub(crate) fn backup_policy(&self) -> Policy {
        self.backup
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .policy
    }

    pub(crate) fn tick_backup(&self) -> Result<(), RuntimeError> {
        let policy = self.backup_policy();
        let Some(interval) = policy.schedule_seconds else {
            return Ok(());
        };
        self.storage.require_available()?;
        let now = Instant::now();
        let candidates = self.read_store()?.backup_candidates(policy.hosted)?;
        let selected = {
            let mut schedule = self.backup.lock().map_err(|_| RuntimeError::Poisoned)?;
            schedule
                .next_due
                .retain(|id, _| candidates.contains_key(id));
            candidates
                .into_iter()
                .filter(|(id, _)| schedule.next_due.get(id).is_none_or(|due| now >= *due))
                .min_by_key(|(id, _)| schedule.next_due.get(id).copied())
        };
        if let Some((id, candidate)) = selected {
            if let Some(paused_at_ms) = candidate.paused_at_ms
                && matches!(
                    self.backup_call(Request::StandaloneChecked {
                        sandbox_id: id,
                        paused_at_ms
                    }),
                    Ok(Reply::Checked(true))
                )
            {
                self.store()?.finish_paused_backup(id, paused_at_ms)?;
                return Ok(());
            }
            let result = self.capture_with_policy(id, candidate.account, true);
            let delay = if matches!(result, Err(RuntimeError::Backup(BackupError::Busy))) {
                Duration::from_millis(300 + u64::from(Uuid::new_v4().as_bytes()[0]) * 6)
            } else {
                Duration::from_secs(u64::from(interval.get()))
            };
            self.backup
                .lock()
                .map_err(|_| RuntimeError::Poisoned)?
                .next_due
                .insert(id, now + delay);
        }
        Ok(())
    }

    pub(crate) fn hosted_backup_self_test(&self, account: String) -> crate::backup::BackupSelfTest {
        use crate::backup::{BackupSelfTest, BackupSelfTestFailure};
        if matches!(self.backend, Backend::Fake(_)) {
            return BackupSelfTest::Failed {
                reason: BackupSelfTestFailure::NotConfigured,
            };
        }
        match self.backup_call(Request::SelfTest { account }) {
            Ok(Reply::SelfTest(result)) => result,
            _ => BackupSelfTest::Failed {
                reason: BackupSelfTestFailure::StorageUnreachable,
            },
        }
    }

    pub(crate) fn capture_snapshot(&self, id: Uuid) -> Result<StateSnapshot, RuntimeError> {
        self.capture_scoped(id, None)
    }

    pub(crate) fn capture_scoped(
        &self,
        id: Uuid,
        account: Option<String>,
    ) -> Result<StateSnapshot, RuntimeError> {
        self.capture_with_policy(id, account, false)
    }

    fn capture_with_policy(
        &self,
        id: Uuid,
        account: Option<String>,
        reuse_unchanged: bool,
    ) -> Result<StateSnapshot, RuntimeError> {
        self.storage.require_available()?;
        let lock = self.sandbox_lock(id, "capture_backup")?;
        let _guard = lock
            .try_lock()
            .map_err(|_| RuntimeError::Backup(BackupError::Busy))?;
        let sandbox = {
            let store = self.read_store()?;
            let sandbox = match &account {
                Some(account) if store.hosted_backup_account(id)?.as_ref() == Some(account) => {
                    store
                        .sandbox(id)?
                        .filter(|(_, deleted)| !deleted)
                        .map(|(sandbox, _)| sandbox)
                }
                Some(_) => None,
                None => store.standalone_guest_sandbox(id)?,
            };
            sandbox.ok_or(RuntimeError::NotFound("sandbox not found"))?
        };
        ensure_unprotected(&sandbox)?;
        self.ensure_current_node(&sandbox)?;
        if sandbox.state == pp_api::SandboxState::Dead {
            return Err(RuntimeError::SandboxDead);
        }
        self.track_hosted_capture(id, account.is_some(), || {
            self.submit_capture(sandbox, account, false, reuse_unchanged, None)
        })
    }

    // A capture of a live sandbox makes its final backup owed, because the
    // sandbox can write again after it. A failed capture leaves it owed too.
    fn track_hosted_capture(
        &self,
        id: Uuid,
        hosted: bool,
        capture: impl FnOnce() -> Result<StateSnapshot, RuntimeError>,
    ) -> Result<StateSnapshot, RuntimeError> {
        let target = if hosted {
            self.read_store()?.hosted_target(id)?
        } else {
            None
        };
        let Some(target) = target else {
            return capture();
        };
        let previous = {
            let store = self.store()?;
            let previous = store.hosted_disk(&target)?;
            store.set_hosted_disk(&target, pp_store::HostedDisk::Capture(None))?;
            previous
        };
        let result = capture();
        let state = match &result {
            Ok(snapshot) => Some(pp_store::HostedDisk::Capture(Some(snapshot.id))),
            Err(RuntimeError::Backup(BackupError::Busy | BackupError::Disabled)) => Some(previous),
            _ => None,
        };
        if let Some(state) = state {
            self.store()?.set_hosted_disk(&target, state)?;
        }
        result
    }

    pub(super) fn capture_on_transition(&self, sandbox: &Sandbox) {
        let result = (|| {
            let account = self.read_store()?.hosted_backup_account(sandbox.id)?;
            if account.is_some() != self.backup_policy().hosted {
                return Ok(());
            }
            if ensure_unprotected(sandbox).is_err() {
                return Ok(());
            }
            self.submit_capture(sandbox.clone(), account, true, true, None)
                .map(drop)
        })();
        if let Err(error) = result {
            tracing::warn!(sandbox = %sandbox.id, %error, "lifecycle backup skipped");
        }
    }

    pub(super) fn submit_capture(
        &self,
        sandbox: Sandbox,
        account: Option<String>,
        report_busy: bool,
        reuse_unchanged: bool,
        deadline: Option<Instant>,
    ) -> Result<StateSnapshot, RuntimeError> {
        let guest = self
            .profiles
            .get(&sandbox.profile_id)
            .ok_or(RuntimeError::NotFound("profile not found"))?
            .guest
            .clone();
        let placement = if let Some(account) = &account {
            let target = self
                .read_store()?
                .hosted_target(sandbox.id)?
                .filter(|target| &target.account_id == account)
                .ok_or(RuntimeError::NotFound("sandbox not found"))?;
            Some(CapturePlacement {
                generation: target
                    .generation
                    .try_into()
                    .map_err(|_| RuntimeError::Backup(BackupError::Corrupt))?,
                host_id: target.host_id,
            })
        } else {
            None
        };
        match self.backup_call_until(
            Request::Capture {
                sandbox,
                guest,
                report_busy,
                account,
                placement,
                reuse_unchanged,
            },
            deadline,
        )? {
            Reply::Snapshot(snapshot) => Ok(snapshot),
            _ => Err(RuntimeError::Backup(BackupError::Unavailable)),
        }
    }

    fn backup_call(&self, request: Request) -> Result<Reply, RuntimeError> {
        self.backup_call_until(request, None)
    }

    pub(super) fn backup_call_until(
        &self,
        request: Request,
        deadline: Option<Instant>,
    ) -> Result<Reply, RuntimeError> {
        let request = NodeRequest::Backup { request };
        let reply = match deadline {
            Some(deadline) => self.hosted_disk_node(request, deadline)?,
            None => self.backend.call(request)?,
        };
        match reply {
            NodeReply::Backup(Reply::Error(error)) => Err(RuntimeError::Backup(error)),
            NodeReply::Backup(reply) => Ok(reply),
            _ => Err(RuntimeError::Backup(BackupError::Unavailable)),
        }
    }

    pub(crate) fn flush_backup_retirements(&self) -> Result<(), RuntimeError> {
        self.storage.require_available()?;
        let due = self
            .read_store()?
            .due_backup_retirements(super::now_ms()?)?;
        for event in due {
            let generation = event
                .generation
                .try_into()
                .map_err(|_| RuntimeError::Backup(BackupError::Corrupt))?;
            let placement = crate::backup::Placement {
                sandbox_id: event.sandbox_id,
                generation,
            };
            let account = event.account_id;
            let request = match event.expired_at_ms {
                Some(expired_at_ms) => Request::MarkExpired {
                    account,
                    placement,
                    expired_at_ms,
                },
                None => Request::MarkDeleted { account, placement },
            };
            let result = self.backup_call(request);
            if matches!(result, Ok(Reply::Deleted)) {
                self.store()?.acknowledge_backup_retirement(event.id)?;
            } else {
                self.store()?
                    .defer_backup_retirement(event.id, super::now_ms()?)?;
                tracing::warn!(sandbox = %event.sandbox_id, ?result, "backup retention marker will be retried");
            }
        }
        Ok(())
    }

    pub(super) fn take_stop_retry(&self, id: Uuid) -> bool {
        const RETRY_DELAY: Duration = Duration::from_secs(30);
        let now = Instant::now();
        let mut backup = self
            .backup
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        backup.stop_retries.retain(|_, retry| *retry > now);
        match backup.stop_retries.entry(id) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(now + RETRY_DELAY);
                true
            }
            std::collections::hash_map::Entry::Occupied(_) => false,
        }
    }

    pub(crate) fn get_snapshot(&self, id: Uuid) -> Result<StateSnapshot, RuntimeError> {
        self.get_scoped_snapshot(id, None)
    }

    pub(crate) fn get_scoped_snapshot(
        &self,
        id: Uuid,
        hosted: Option<HostedSource>,
    ) -> Result<StateSnapshot, RuntimeError> {
        match self.backup_call(Request::Get { id, hosted })? {
            Reply::Snapshot(snapshot) => Ok(snapshot),
            _ => Err(RuntimeError::Backup(BackupError::Unavailable)),
        }
    }

    pub(crate) fn list_snapshots(
        &self,
        cursor: Option<String>,
    ) -> Result<StateSnapshots, RuntimeError> {
        self.list_scoped_snapshots(cursor, None)
    }

    pub(crate) fn list_scoped_snapshots(
        &self,
        cursor: Option<String>,
        hosted: Option<HostedSource>,
    ) -> Result<StateSnapshots, RuntimeError> {
        match self.backup_call(Request::List { cursor, hosted })? {
            Reply::List(snapshots) => Ok(snapshots),
            _ => Err(RuntimeError::Backup(BackupError::Unavailable)),
        }
    }

    pub(crate) fn restore_source(&self, id: Uuid) -> Result<CreateSandbox, RuntimeError> {
        let snapshot = self.get_snapshot(id)?;
        if snapshot.status != BackupStatus::Complete {
            return Err(RuntimeError::Conflict("snapshot is not complete"));
        }
        Ok(CreateSandbox {
            profile_id: snapshot.source.profile_id,
            labels: snapshot.source.labels,
        })
    }

    pub(super) fn start_restored_disk(
        &self,
        id: Uuid,
        snapshot: Uuid,
        profile: Profile,
    ) -> Result<(), RuntimeError> {
        let Backend::Node(node) = &self.backend else {
            return Err(RuntimeError::Backup(BackupError::Disabled));
        };
        let reply = node.call(NodeRequest::RestoreDisk {
            id,
            snapshot,
            hosted: None,
            lease: None,
            profile: Box::new(profile),
            register_by_us: node.create_deadline_us(),
            expires_at_us: node.restore_deadline_us(),
        })?;
        match Self::check_host_capacity(reply)? {
            NodeReply::Ok => Ok(()),
            NodeReply::Backup(Reply::Error(error)) => Err(RuntimeError::Backup(error)),
            _ => Err(VmmError::Driver("unexpected node restore response".into()).into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_capture_retry_has_an_independent_backoff_per_sandbox() {
        let store = pp_store::Store::in_memory("backup").unwrap();
        let runtime = Runtime::new(
            store,
            &pp_profile::built_in_profiles().unwrap(),
            None,
            2.try_into().unwrap(),
        )
        .unwrap();
        let first = Uuid::new_v4();
        let second = Uuid::new_v4();
        assert!(runtime.take_stop_retry(first));
        assert!(!runtime.take_stop_retry(first));
        assert!(runtime.take_stop_retry(second));
        runtime
            .backup
            .lock()
            .unwrap()
            .stop_retries
            .insert(first, Instant::now());
        assert!(runtime.take_stop_retry(first));
        assert!(!runtime.take_stop_retry(second));
    }
}
