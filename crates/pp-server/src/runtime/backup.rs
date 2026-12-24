use super::{Backend, Runtime, RuntimeError, ensure_unprotected};
use crate::{
    backup::{HostedSource, Policy, Reply, Request},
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
    attempts: HashMap<Uuid, Instant>,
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
                .attempts
                .retain(|id, _| candidates.contains_key(id));
            candidates
                .into_iter()
                .filter(|(id, _)| {
                    schedule.attempts.get(id).is_none_or(|attempt| {
                        now.duration_since(*attempt)
                            >= Duration::from_secs(u64::from(interval.get()))
                    })
                })
                .min_by_key(|(id, _)| schedule.attempts.get(id).copied())
        };
        if let Some((id, account)) = selected {
            let result = self.capture_scoped(id, account);
            if !matches!(result, Err(RuntimeError::Backup(BackupError::Busy))) {
                self.backup
                    .lock()
                    .map_err(|_| RuntimeError::Poisoned)?
                    .attempts
                    .insert(id, now);
            }
        }
        Ok(())
    }

    pub(crate) fn capture_snapshot(&self, id: Uuid) -> Result<StateSnapshot, RuntimeError> {
        self.capture_scoped(id, None)
    }

    pub(crate) fn capture_scoped(
        &self,
        id: Uuid,
        account: Option<String>,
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
        self.submit_capture(sandbox, account, false, false)
    }

    pub(super) fn capture_on_transition(&self, sandbox: &Sandbox) -> Option<StateSnapshot> {
        self.capture_on_transition_with_policy(sandbox, false)
    }

    pub(super) fn capture_on_hosted_retirement(&self, sandbox: &Sandbox) -> Option<StateSnapshot> {
        self.capture_on_transition_with_policy(sandbox, true)
    }

    fn capture_on_transition_with_policy(
        &self,
        sandbox: &Sandbox,
        on_stop: bool,
    ) -> Option<StateSnapshot> {
        let result = (|| {
            let account = self.read_store()?.hosted_backup_account(sandbox.id)?;
            if (on_stop && account.is_none())
                || (!on_stop && account.is_some() != self.backup_policy().hosted)
            {
                return Ok(None);
            }
            if ensure_unprotected(sandbox).is_err() {
                return Ok(None);
            }
            self.submit_capture(sandbox.clone(), account, true, on_stop)
                .map(Some)
        })();
        match result {
            Ok(capture) => capture,
            Err(RuntimeError::Backup(BackupError::Disabled)) => None,
            Err(error) => {
                tracing::warn!(sandbox = %sandbox.id, %error, "lifecycle backup skipped");
                None
            }
        }
    }

    fn submit_capture(
        &self,
        sandbox: Sandbox,
        account: Option<String>,
        report_busy: bool,
        on_stop: bool,
    ) -> Result<StateSnapshot, RuntimeError> {
        let guest = self
            .profiles
            .get(&sandbox.profile_id)
            .ok_or(RuntimeError::NotFound("profile not found"))?
            .guest
            .clone();
        match self.backup_call(Request::Capture {
            sandbox,
            guest,
            report_busy,
            on_stop,
            account,
        })? {
            Reply::Snapshot(snapshot) => Ok(snapshot),
            _ => Err(RuntimeError::Backup(BackupError::Unavailable)),
        }
    }

    fn backup_call(&self, request: Request) -> Result<Reply, RuntimeError> {
        match self.backend.call(NodeRequest::Backup { request })? {
            NodeReply::Backup(Reply::Error(error)) => Err(RuntimeError::Backup(error)),
            NodeReply::Backup(reply) => Ok(reply),
            _ => Err(RuntimeError::Backup(BackupError::Unavailable)),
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
            reclaim: None,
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
