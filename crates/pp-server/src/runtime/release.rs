//! Before a sandbox goes to another server, its newest backup must have the last state of
//! its disk. Otherwise it would come back older there, and nobody would know.
use super::*;
use crate::backup::Reply;
use hosted::from_ms;
use pp_api::{
    BackupError, BackupStatus, StateSnapshot, hosted as wire,
    placement::{DiskGap, FinalDisk, FinalSnapshot, LastDisk},
};
use pp_store::HostedDisk;
use pp_vmm::{LeaseStatus, Release};

/// Kept back for the release itself.
const RELEASE_TIME: Duration = Duration::from_secs(4);
/// A backup that takes longer goes on by itself, and the order comes again.
const BACKUP_WAIT: Duration = Duration::from_secs(5);

pub(crate) enum Released {
    To(FinalSnapshot),
    /// Nothing was recorded or stopped.
    NotBackedUp(NotBackedUp),
}

pub(crate) struct NotBackedUp {
    pub reason: DiskGap,
    /// The disk state that the newest backup has. None without a backup.
    pub captured_at: Option<String>,
}

struct Found {
    disk: LastDisk,
    /// The sleep that `disk` is about.
    parked_at_ms: Option<u64>,
    /// Something may still be saved here, so a gap is not final.
    here: bool,
}

impl Runtime {
    /// What the node needs to give the sandbox up, or why that would lose changes. A
    /// backup that is missing is made first. The caller holds the sandbox lock.
    pub(super) fn prepare_release(
        &self,
        target: &wire::Target,
        successor: &wire::Target,
        local: Option<&wire::Target>,
        accept_disk_gap: bool,
        deadline: Instant,
    ) -> Result<Result<Release, NotBackedUp>, RuntimeError> {
        let release = |disk, parked_at_ms| Release {
            host_id: successor.host_id.clone(),
            disk,
            parked_at_ms,
        };
        // The answer to this release got lost. What the node saved then still counts.
        if let Some(pp_vmm::GivenUp { released: Some(_) }) =
            self.placement_given_up(target, deadline)?
        {
            return Ok(Ok(release(LastDisk::Missing(DiskGap::Unknown), None)));
        }
        let found = self.last_disk(target, local, !accept_disk_gap, deadline)?;
        if let LastDisk::Missing(reason) = found.disk
            && found.here
            && !accept_disk_gap
        {
            // The newest backup is not known yet while one is being made.
            let newest = (reason != DiskGap::InProgress)
                .then(|| self.newest_backup(target, deadline))
                .flatten();
            tracing::info!(sandbox = %target.sandbox_id, reason = reason.as_str(),
                "a release was refused because the last changes are not backed up");
            return Ok(Err(NotBackedUp {
                reason,
                captured_at: newest.as_ref().and_then(disk_time),
            }));
        }
        Ok(Ok(release(found.disk, found.parked_at_ms)))
    }

    fn last_disk(
        &self,
        target: &wire::Target,
        local: Option<&wire::Target>,
        capture: bool,
        deadline: Instant,
    ) -> Result<Found, RuntimeError> {
        let id = target.sandbox_id;
        let (never_ready, given_up_before) = {
            let store = self.read_store()?;
            (
                store.placement_never_ready(target)?,
                match local {
                    Some(local) => store.placement_superseded(local)?,
                    None => false,
                },
            )
        };
        let power = match self.power(id) {
            Ok(power) => Some(power),
            Err(RuntimeError::SandboxDead) => None,
            Err(error) => return Err(error),
        };
        let parked_at_ms = power.as_ref().and_then(|power| power.parked_at_ms);
        let found = |disk, here| Found {
            disk,
            parked_at_ms,
            here,
        };
        let nothing_known = LastDisk::Missing(DiskGap::Unknown);
        // Nobody could use this copy, so the snapshot that it started from has everything.
        if never_ready {
            return Ok(found(LastDisk::Saved(None), false));
        }
        // It is awake, or changes between both. The node refuses that.
        if power.is_some() && parked_at_ms.is_none() {
            return Ok(found(nothing_known, false));
        }
        let Some(local) = local.filter(|_| !given_up_before) else {
            let here = !given_up_before
                && !matches!(
                    self.hosted_disk_node(NodeRequest::HostedLeaseStatus { id }, deadline)?,
                    NodeReply::LeaseStatus(LeaseStatus::Missing)
                );
            return Ok(found(nothing_known, here));
        };
        let until = deadline
            .checked_sub(RELEASE_TIME)
            .unwrap_or_else(Instant::now)
            .min(Instant::now() + BACKUP_WAIT);
        let result = match parked_at_ms {
            Some(epoch) => self.back_up_sleeper(local, epoch, capture, until, deadline)?,
            None => self.back_up_stopped(local, capture, until, deadline)?,
        };
        Ok(found(
            match result {
                Ok(snapshot) => LastDisk::Saved(Some(snapshot.id)),
                // The owner does not wait for it.
                Err(DiskGap::InProgress) if !capture => LastDisk::Missing(DiskGap::NotBackedUp),
                Err(reason) => LastDisk::Missing(reason),
            },
            true,
        ))
    }

    /// The disk of a sleeping sandbox cannot change, so one backup since it fell asleep
    /// is enough. It may be on this server or only in the storage.
    fn back_up_sleeper(
        &self,
        target: &wire::Target,
        epoch: u64,
        capture: bool,
        until: Instant,
        deadline: Instant,
    ) -> Result<Result<StateSnapshot, DiskGap>, RuntimeError> {
        let id = target.sandbox_id;
        let attempt = if capture {
            let sandbox = self.stored_sandbox(id)?;
            match self.capture_parked(sandbox, Some(target.account_id.clone()), epoch, true) {
                Ok(snapshot) => snapshot.id,
                Err(error) => return capture_gap(id, error).map(Err),
            }
        } else {
            match self.read_store()?.parked_backup_snapshot(id, epoch)? {
                Some(attempt) => attempt,
                None => return Ok(Err(DiskGap::NotBackedUp)),
            }
        };
        Ok(self.wait_for_backup(target, attempt, until, deadline))
    }

    /// A stopped sandbox never runs again under this generation. Only a backup that was
    /// made after the stop has its last state.
    fn back_up_stopped(
        &self,
        target: &wire::Target,
        capture: bool,
        until: Instant,
        deadline: Instant,
    ) -> Result<Result<StateSnapshot, DiskGap>, RuntimeError> {
        let id = target.sandbox_id;
        let status = match self.hosted_disk_node(NodeRequest::HostedLeaseStatus { id }, deadline)? {
            NodeReply::LeaseStatus(status) => status,
            _ => return Err(VmmError::Driver("unexpected hosted lease status".into()).into()),
        };
        if self.stored_sandbox(id)?.state != SandboxState::Dead {
            match status {
                LeaseStatus::Live | LeaseStatus::Quarantined { .. } => {
                    return Ok(Err(DiskGap::Unknown));
                }
                LeaseStatus::Retired { expired: true, .. } => {
                    self.store()?.finish_hosted_expiry(id)?;
                }
                LeaseStatus::Retired { .. } | LeaseStatus::Missing => self.mark_sandbox_dead(id)?,
            }
        }
        let sandbox = self.stored_sandbox(id)?;
        let disk = self.read_store()?.hosted_disk(target)?;
        let after_stop = |snapshot: &StateSnapshot| snapshot.source.state == SandboxState::Dead;
        let mut gap = match disk {
            HostedDisk::Lost => DiskGap::Crashed,
            HostedDisk::Released | HostedDisk::Retained | HostedDisk::Capture(None) => {
                DiskGap::NotBackedUp
            }
            HostedDisk::Capture(Some(attempt)) => {
                match self.wait_for_backup(target, attempt, until, deadline) {
                    Ok(snapshot) if after_stop(&snapshot) => return Ok(Ok(snapshot)),
                    Ok(_) => DiskGap::NotBackedUp,
                    Err(DiskGap::InProgress) => return Ok(Err(DiskGap::InProgress)),
                    Err(gap) => gap,
                }
            }
        };
        if disk.is_released() || status == LeaseStatus::Missing {
            // The disk is gone. Its last backup may be there without a note about it.
            if let Some(snapshot) = self.newest_backup(target, deadline).filter(after_stop) {
                return Ok(Ok(snapshot));
            }
            if disk != HostedDisk::Released {
                gap = DiskGap::Crashed;
            }
        } else if capture {
            let account = target.account_id.clone();
            return match self.track_hosted_capture(id, true, || {
                self.submit_capture(sandbox, Some(account), true, true, Some(deadline))
            }) {
                Ok(snapshot) => Ok(self
                    .wait_for_backup(target, snapshot.id, until, deadline)
                    .and_then(|snapshot| {
                        after_stop(&snapshot)
                            .then_some(snapshot)
                            .ok_or(DiskGap::Unknown)
                    })),
                Err(error) => capture_gap(id, error).map(Err),
            };
        }
        Ok(Err(gap))
    }

    fn wait_for_backup(
        &self,
        target: &wire::Target,
        attempt: Uuid,
        until: Instant,
        deadline: Instant,
    ) -> Result<StateSnapshot, DiskGap> {
        loop {
            match self.get_hosted_capture(target, attempt, deadline) {
                Ok(Reply::Snapshot(snapshot)) if snapshot.status == BackupStatus::Complete => {
                    return Ok(snapshot);
                }
                Ok(Reply::Snapshot(snapshot)) if snapshot.status == BackupStatus::Pending => {}
                Err(RuntimeError::Backup(BackupError::Busy)) => {}
                _ => return Err(DiskGap::BackupFailed),
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(DiskGap::InProgress);
            }
            std::thread::sleep(left.min(Duration::from_millis(200)));
        }
    }

    /// Nothing writes backups of this sandbox meanwhile, because of its lock.
    fn newest_backup(&self, target: &wire::Target, deadline: Instant) -> Option<StateSnapshot> {
        let FinalSnapshot::Known { snapshot_id, .. } =
            self.placement_final_snapshot(target, deadline)
        else {
            return None;
        };
        match self.get_hosted_capture(target, snapshot_id, deadline) {
            Ok(Reply::Snapshot(snapshot)) => Some(snapshot),
            _ => None,
        }
    }

    /// Adds to the receipt whether the snapshot has the last state of the disk.
    pub(super) fn with_last_disk(
        &self,
        target: &wire::Target,
        found: FinalSnapshot,
        deadline: Instant,
    ) -> Result<FinalSnapshot, RuntimeError> {
        let FinalSnapshot::Known {
            snapshot_id,
            generation,
            ..
        } = found
        else {
            return Ok(found);
        };
        let reason = match self.read_store()?.released_disk(target)? {
            Some(LastDisk::Saved(None)) => None,
            Some(LastDisk::Saved(Some(saved))) if saved == snapshot_id => None,
            Some(LastDisk::Missing(reason)) => Some(reason),
            // That backup is gone, or nobody checked.
            Some(LastDisk::Saved(Some(_))) | None => Some(DiskGap::Unknown),
        };
        let captured_at =
            reason.and_then(
                |_| match self.get_hosted_capture(target, snapshot_id, deadline) {
                    Ok(Reply::Snapshot(snapshot)) => disk_time(&snapshot),
                    _ => None,
                },
            );
        Ok(FinalSnapshot::Known {
            snapshot_id,
            generation,
            disk: Some(FinalDisk {
                covered: reason.is_none(),
                captured_at,
                reason,
            }),
        })
    }
}

fn disk_time(snapshot: &StateSnapshot) -> Option<String> {
    from_ms(snapshot.checked_at_ms.unwrap_or(snapshot.captured_at_ms)).ok()
}

/// Why no backup could be started.
fn capture_gap(id: Uuid, error: RuntimeError) -> Result<DiskGap, RuntimeError> {
    Ok(match error {
        // Another backup runs, or the disk is being read. It is the turn of this one soon.
        RuntimeError::Backup(BackupError::Busy)
        | RuntimeError::Driver(VmmError::SleepBusy | VmmError::CaptureUnconfirmed) => {
            DiskGap::InProgress
        }
        // A server without a storage, or one that restarted and may not write backups of
        // this sandbox before it is confirmed.
        RuntimeError::Backup(BackupError::Disabled)
        | RuntimeError::Driver(VmmError::BootConfirmationRequired) => DiskGap::NotBackedUp,
        RuntimeError::Backup(_) | RuntimeError::Driver(_) => {
            tracing::warn!(sandbox = %id, %error, "could not back up a sandbox before its release");
            DiskGap::BackupFailed
        }
        error => return Err(error),
    })
}
