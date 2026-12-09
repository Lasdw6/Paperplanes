use super::{Backend, Runtime, RuntimeError, ensure_unprotected};
use crate::{
    backup::{Policy, Reply, Request},
    node::{NodeReply, NodeRequest},
};
use pp_api::{BackupError, BackupStatus, CreateSandbox, Sandbox, StateSnapshot, StateSnapshots};
use pp_profile::Profile;
use pp_vmm::VmmError;
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};
use uuid::Uuid;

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
        let Some(interval) = self.backup_policy().schedule_seconds else {
            return Ok(());
        };
        self.storage.require_available()?;
        let now = Instant::now();
        let candidates = self.read_store()?.backup_candidates()?;
        let selected = {
            let mut schedule = self.backup.lock().map_err(|_| RuntimeError::Poisoned)?;
            schedule.attempts.retain(|id, _| candidates.contains(id));
            candidates
                .into_iter()
                .filter(|id| {
                    schedule.attempts.get(id).is_none_or(|attempt| {
                        now.duration_since(*attempt)
                            >= Duration::from_secs(u64::from(interval.get()))
                    })
                })
                .min_by_key(|id| schedule.attempts.get(id).copied())
        };
        if let Some(id) = selected {
            let result = self.capture_snapshot(id);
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
        self.storage.require_available()?;
        let lock = self.sandbox_lock(id)?;
        let _guard = lock
            .try_lock()
            .map_err(|_| RuntimeError::Backup(BackupError::Busy))?;
        let sandbox = self
            .read_store()?
            .standalone_guest_sandbox(id)?
            .ok_or(RuntimeError::NotFound("sandbox not found"))?;
        ensure_unprotected(&sandbox)?;
        self.ensure_current_node(&sandbox)?;
        if sandbox.state == pp_api::SandboxState::Dead {
            return Err(RuntimeError::SandboxDead);
        }
        self.submit_capture(sandbox, false)
    }

    pub(super) fn capture_on_transition(&self, sandbox: &Sandbox) {
        let result = (|| {
            if self.read_store()?.sandbox_is_hosted(sandbox.id)? {
                return Ok(());
            }
            self.submit_capture(sandbox.clone(), true).map(drop)
        })();
        if let Err(error) = result {
            tracing::warn!(sandbox = %sandbox.id, %error, "lifecycle backup skipped");
        }
    }

    fn submit_capture(
        &self,
        sandbox: Sandbox,
        report_busy: bool,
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
        match self.backup_call(Request::Get { id })? {
            Reply::Snapshot(snapshot) => Ok(snapshot),
            _ => Err(RuntimeError::Backup(BackupError::Unavailable)),
        }
    }

    pub(crate) fn list_snapshots(
        &self,
        cursor: Option<String>,
    ) -> Result<StateSnapshots, RuntimeError> {
        match self.backup_call(Request::List { cursor })? {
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
