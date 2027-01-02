//! Before a sandbox goes to another server, its newest backup must have the last state of
//! its disk. Otherwise it would come back older there, and nobody would know.
use super::*;
use crate::backup::Reply;
use backup::Purpose;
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
/// A storage that needs longer to say if it has a backup does not work.
const STORAGE_ANSWER: Duration = Duration::from_secs(2);

pub(crate) enum Released {
    To(FinalSnapshot),
    /// Nothing was recorded or stopped.
    NotBackedUp(NotBackedUp),
}

pub(crate) struct NotBackedUp {
    pub reason: DiskGap,
    /// The disk state that the newest backup has. None without a backup.
    pub captured_at: Option<String>,
    /// None if the server cannot tell it, so nobody can accept the gap either.
    pub disk_state: Option<Uuid>,
}

struct Found {
    disk: LastDisk,
    /// The sleep that `disk` is about.
    parked_at_ms: Option<u64>,
    /// Or between awake and asleep. Its disk was not checked.
    running: bool,
    /// Something may still be saved here, so a gap is not final.
    here: bool,
    /// Or another backup is, and this one waits for it.
    uploading: bool,
    state: Option<Uuid>,
    /// The owner gave up just this state of the disk.
    accepted: bool,
}

enum LocalState {
    /// Or between awake and asleep.
    Awake,
    /// Since then.
    Asleep(u64),
    Stopped(LeaseStatus),
}

/// Names what is on the disk. It is another one after every time that the sandbox could
/// write: the time of its sleep only goes up, and a stopped one never runs again under its
/// generation.
pub(crate) fn disk_state(target: &wire::Target, parked_at_ms: Option<u64>) -> Uuid {
    match parked_at_ms {
        Some(at) => name_state(target, &format!("asleep/{at}")),
        None => name_state(target, "stopped"),
    }
}

/// Without a record, its start has no answer yet. The same order can still start it, and
/// then it can write.
fn stopped_disk_state(target: &wire::Target, started: bool) -> Uuid {
    if started {
        disk_state(target, None)
    } else {
        name_state(target, "waiting")
    }
}

fn name_state(target: &wire::Target, state: &str) -> Uuid {
    let name = format!("{}/{}/{state}", target.sandbox_id, target.generation);
    let digest = ring::digest::digest(&ring::digest::SHA256, name.as_bytes());
    let bytes = *digest
        .as_ref()
        .first_chunk()
        .expect("a digest has 32 bytes");
    uuid::Builder::from_custom_bytes(bytes).into_uuid()
}

impl Runtime {
    /// What the node needs to give the sandbox up, or why that would lose changes. A
    /// backup that is missing is made first. The caller holds the sandbox lock.
    pub(super) fn prepare_release(
        &self,
        target: &wire::Target,
        successor: &wire::Target,
        local: Option<&wire::Target>,
        accept_disk_gap: Option<Uuid>,
        deadline: Instant,
    ) -> Result<Result<Release, NotBackedUp>, RuntimeError> {
        let release = |disk, parked_at_ms, running| Release {
            host_id: successor.host_id.clone(),
            disk,
            parked_at_ms,
            running,
        };
        // The answer to this release got lost. What the node saved then still counts.
        if let Some(pp_vmm::GivenUp { released: Some(_) }) =
            self.placement_given_up(target, deadline)?
        {
            return Ok(Ok(release(
                LastDisk::Missing(DiskGap::Unknown),
                None,
                false,
            )));
        }
        let found = self.last_disk(target, local, accept_disk_gap, deadline)?;
        if let LastDisk::Missing(reason) = found.disk
            && found.here
            && !found.accepted
        {
            // The newest backup is not known yet while one is being made.
            let newest = (!found.uploading)
                .then(|| self.newest_backup(target, deadline))
                .flatten();
            tracing::info!(sandbox = %target.sandbox_id, reason = reason.as_str(),
                "a release was refused because the last changes are not backed up");
            return Ok(Err(NotBackedUp {
                reason,
                captured_at: newest.and_then(|(_, snapshot)| disk_time(&snapshot)),
                disk_state: found.state,
            }));
        }
        Ok(Ok(release(found.disk, found.parked_at_ms, found.running)))
    }

    fn last_disk(
        &self,
        target: &wire::Target,
        local: Option<&wire::Target>,
        accept: Option<Uuid>,
        deadline: Instant,
    ) -> Result<Found, RuntimeError> {
        let id = target.sandbox_id;
        // The order can name a generation that never came here. Its disk is the one that is here.
        let copy = local.unwrap_or(target);
        let (never_ready, given_up_before, started) = {
            let store = self.read_store()?;
            (
                store.placement_never_ready(target)?,
                match local {
                    Some(local) => store.placement_superseded(local)?,
                    None => false,
                },
                store.hosted_record(copy)?.is_some(),
            )
        };
        let local_state = match self.power(id) {
            Ok(power) => power
                .parked_at_ms
                .map_or(LocalState::Awake, LocalState::Asleep),
            Err(RuntimeError::SandboxDead) => {
                let request = NodeRequest::HostedLeaseStatus { id };
                match self.hosted_disk_node(request, deadline)? {
                    NodeReply::LeaseStatus(status) => LocalState::Stopped(status),
                    _ => {
                        return Err(
                            VmmError::Driver("unexpected hosted lease status".into()).into()
                        );
                    }
                }
            }
            Err(error) => return Err(error),
        };
        let parked_at_ms = match local_state {
            LocalState::Asleep(at) => Some(at),
            _ => None,
        };
        let state = match local_state {
            LocalState::Asleep(at) => Some(disk_state(copy, Some(at))),
            LocalState::Stopped(LeaseStatus::Retired { .. } | LeaseStatus::Missing) => {
                Some(stopped_disk_state(copy, started))
            }
            // Its VM may still be there.
            LocalState::Stopped(LeaseStatus::Live | LeaseStatus::Quarantined { .. })
            | LocalState::Awake => None,
        };
        let accepted = accept.is_some() && accept == state;
        // The owner does not wait for a backup of what was given up.
        let capture = !accepted;
        let found = |disk, here| Found {
            uploading: false,
            disk,
            parked_at_ms,
            running: matches!(local_state, LocalState::Awake),
            here,
            state,
            accepted,
        };
        let nothing_known = LastDisk::Missing(DiskGap::Unknown);
        // Nobody could use this copy, so the snapshot that it started from has everything.
        if never_ready {
            return Ok(found(LastDisk::Saved(None), false));
        }
        let Some(local) = local.filter(|_| !given_up_before) else {
            let here = !given_up_before
                && !matches!(
                    local_state,
                    LocalState::Awake | LocalState::Stopped(LeaseStatus::Missing)
                );
            return Ok(found(nothing_known, here));
        };
        // Nobody could accept a gap, so the server must not say anything else about it.
        let Some(state) = state.or(match local_state {
            LocalState::Awake => Some(Uuid::nil()),
            _ => None,
        }) else {
            return Ok(found(nothing_known, true));
        };
        let until = deadline
            .checked_sub(RELEASE_TIME)
            .unwrap_or_else(Instant::now)
            .min(Instant::now() + BACKUP_WAIT);
        let result = match local_state {
            // The node refuses that, also if it stops just now.
            LocalState::Awake => return Ok(found(nothing_known, false)),
            LocalState::Asleep(epoch) => {
                self.back_up_sleeper(local, epoch, capture, until, deadline)?
            }
            LocalState::Stopped(lease) => {
                self.back_up_stopped(local, lease, capture, until, deadline)?
            }
        };
        let uploading = result.as_ref().err() == Some(&DiskGap::InProgress);
        let ended = (!uploading).then(|| result.as_ref().err() == Some(&DiskGap::BackupFailed));
        let failed = self.release_backup_failed(id, state, ended);
        let disk = match result {
            Ok(snapshot) => LastDisk::Saved(Some(snapshot.id)),
            // The owner does not wait for it.
            Err(DiskGap::InProgress) if !capture => LastDisk::Missing(DiskGap::NotBackedUp),
            // With a storage that hangs, no backup would ever end in time to say so.
            Err(DiskGap::InProgress) if failed => LastDisk::Missing(DiskGap::BackupFailed),
            Err(reason) => LastDisk::Missing(reason),
        };
        Ok(Found {
            uploading,
            ..found(disk, true)
        })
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
        let earlier = self.read_store()?.parked_backup_snapshot(id, epoch)?;
        let attempt = if capture {
            let sandbox = self.stored_sandbox(id)?;
            let account = Some(target.account_id.clone());
            let attempt = self.capture_in_turn(id, until, || {
                let (sandbox, account) = (sandbox.clone(), account.clone());
                self.capture_parked(sandbox, account, epoch, true, Purpose::Release)
            })?;
            match attempt {
                // Found in the storage just now. With a slow storage there may be no time
                // left to ask it again, and the next order would end the same way.
                Ok(saved) if saved.status == BackupStatus::Complete => return Ok(Ok(saved)),
                Ok(attempt) => attempt.id,
                Err(gap) => return Ok(Err(gap)),
            }
        } else {
            match earlier {
                Some(attempt) => attempt,
                None => return Ok(Err(DiskGap::NotBackedUp)),
            }
        };
        if earlier.is_some_and(|earlier| earlier != attempt) {
            // That one failed, or this one would not have been made.
            self.release_backup_failed(id, disk_state(target, Some(epoch)), Some(true));
        }
        Ok(self.wait_for_backup(target, attempt, until, deadline))
    }

    /// A stopped sandbox never runs again under this generation. Only a backup that was
    /// made after the stop has its last state.
    fn back_up_stopped(
        &self,
        target: &wire::Target,
        status: LeaseStatus,
        capture: bool,
        until: Instant,
        deadline: Instant,
    ) -> Result<Result<StateSnapshot, DiskGap>, RuntimeError> {
        let id = target.sandbox_id;
        let pending = self.read_store()?.pending_sandboxes()?;
        let sandbox = match pending.into_iter().find(|sandbox| sandbox.id == id) {
            // Its start from the kept disk has no answer, and may have written. So the
            // backup of the copy before it does not count, but the disk can be saved.
            Some(sandbox) => Sandbox {
                state: SandboxState::Dead,
                ..sandbox
            },
            None => {
                if self.stored_sandbox(id)?.state != SandboxState::Dead {
                    if matches!(status, LeaseStatus::Retired { expired: true, .. }) {
                        self.store()?.finish_hosted_expiry(id)?;
                    } else {
                        self.mark_sandbox_dead(id)?;
                    }
                }
                self.stored_sandbox(id)?
            }
        };
        let (disk, record) = {
            let store = self.read_store()?;
            (store.hosted_disk(target)?, store.hosted_record(target)?)
        };
        let after_stop = |snapshot: &StateSnapshot| snapshot.source.state == SandboxState::Dead;
        // One from before this copy ran can say that the sandbox was stopped, too. Without a
        // record nobody knows if it ran.
        let after_run = |snapshot: &StateSnapshot| {
            after_stop(snapshot)
                && record
                    .as_ref()
                    .is_some_and(|record| made_since(snapshot, &record.sandbox.lease.ready_at))
        };
        let mut gap = match disk {
            HostedDisk::Lost => DiskGap::Crashed,
            HostedDisk::Released | HostedDisk::Retained | HostedDisk::Capture(None) => {
                DiskGap::NotBackedUp
            }
            HostedDisk::Capture(Some(attempt)) => {
                match self.wait_for_backup(target, attempt, until, deadline) {
                    Ok(snapshot) if after_run(&snapshot) => return Ok(Ok(snapshot)),
                    Ok(_) => DiskGap::NotBackedUp,
                    Err(DiskGap::InProgress) => return Ok(Err(DiskGap::InProgress)),
                    Err(gap) => {
                        let failed = gap == DiskGap::BackupFailed;
                        let state = stopped_disk_state(target, record.is_some());
                        self.release_backup_failed(id, state, Some(failed));
                        gap
                    }
                }
            }
        };
        if disk.is_released() || status == LeaseStatus::Missing {
            // The disk is gone. Its last backup may be there without a note about it. One
            // of an earlier copy is only what this copy started from.
            if let Some((generation, snapshot)) = self.newest_backup(target, deadline)
                && generation == target.generation
                && after_run(&snapshot)
            {
                return Ok(Ok(snapshot));
            }
            if disk != HostedDisk::Released {
                gap = DiskGap::Crashed;
            }
        } else if capture {
            let attempt = self.capture_in_turn(id, until, || {
                let (sandbox, account) = (sandbox.clone(), target.account_id.clone());
                self.track_hosted_capture(id, true, || {
                    self.submit_capture_request(
                        sandbox,
                        Some(account),
                        true,
                        true,
                        Some(deadline),
                        Purpose::Release,
                    )
                })
            })?;
            // Just made, so its time does not matter. The clock may have been set back.
            return Ok(attempt
                .and_then(|attempt| self.wait_for_backup(target, attempt.id, until, deadline))
                .and_then(|snapshot| {
                    after_stop(&snapshot)
                        .then_some(snapshot)
                        .ok_or(DiskGap::Unknown)
                }));
        }
        Ok(Err(gap))
    }

    /// Only one backup can be uploaded at a time. Scheduled ones wait meanwhile, and a
    /// little longer, so that the next try of this order comes first.
    fn capture_in_turn(
        &self,
        id: Uuid,
        until: Instant,
        capture: impl Fn() -> Result<StateSnapshot, RuntimeError>,
    ) -> Result<Result<StateSnapshot, DiskGap>, RuntimeError> {
        loop {
            let gap = match capture() {
                Ok(snapshot) => return Ok(Ok(snapshot)),
                Err(error) => capture_gap(id, error)?,
            };
            if gap != DiskGap::InProgress {
                return Ok(Err(gap));
            }
            self.let_restore_go_first(hosted::RESTORE_TURN)?;
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(Err(gap));
            }
            std::thread::sleep(left.min(Duration::from_millis(200)));
        }
    }

    fn wait_for_backup(
        &self,
        target: &wire::Target,
        attempt: Uuid,
        until: Instant,
        deadline: Instant,
    ) -> Result<StateSnapshot, DiskGap> {
        loop {
            let asked = Instant::now();
            let limit = until
                .saturating_duration_since(asked)
                .max(hosted::DISK_NODE_TIMEOUT)
                .min(deadline.saturating_duration_since(asked));
            match self.get_hosted_capture_within(target, attempt, limit) {
                Ok(Reply::Snapshot(snapshot)) if snapshot.status == BackupStatus::Complete => {
                    return Ok(snapshot);
                }
                Ok(Reply::Snapshot(snapshot)) if snapshot.status == BackupStatus::Pending => {}
                Err(RuntimeError::Backup(BackupError::Busy)) => {}
                // There was little time left to ask. The next order has more.
                Err(RuntimeError::Driver(_))
                    if limit < STORAGE_ANSWER
                        && asked.elapsed() + Duration::from_millis(20) >= limit =>
                {
                    return Err(DiskGap::InProgress);
                }
                _ => return Err(DiskGap::BackupFailed),
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(DiskGap::InProgress);
            }
            std::thread::sleep(left.min(Duration::from_millis(200)));
        }
    }

    /// With its generation, because it may be from an earlier copy. Nothing writes backups
    /// of this sandbox meanwhile, because of its lock.
    fn newest_backup(
        &self,
        target: &wire::Target,
        deadline: Instant,
    ) -> Option<(u64, StateSnapshot)> {
        let FinalSnapshot::Known {
            snapshot_id,
            generation,
            ..
        } = self.placement_final_snapshot(target, deadline)
        else {
            return None;
        };
        match self.get_hosted_capture(target, snapshot_id, deadline) {
            Ok(Reply::Snapshot(snapshot)) => Some((generation, snapshot)),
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

/// Whether the disk was read, or checked against this backup, at that time or later.
pub(super) fn made_since(snapshot: &StateSnapshot, ready_at: &str) -> bool {
    let at = snapshot.checked_at_ms.unwrap_or(snapshot.captured_at_ms);
    hosted::parse_ms(ready_at).is_some_and(|ready| at >= ready)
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
        // A server without a storage.
        RuntimeError::Backup(BackupError::Disabled) => DiskGap::NotBackedUp,
        RuntimeError::Backup(_) | RuntimeError::Driver(_) => {
            tracing::warn!(sandbox = %id, %error, "could not back up a sandbox before its release");
            DiskGap::BackupFailed
        }
        error => return Err(error),
    })
}

#[cfg(test)]
#[test]
fn every_sleep_and_the_stop_have_another_disk_state() {
    let target = |id, generation| wire::Target {
        account_id: "account".into(),
        host_id: "host".into(),
        sandbox_id: Uuid::from_u128(id),
        generation,
    };
    let states = [
        disk_state(&target(1, 2), Some(1_000)),
        disk_state(&target(1, 2), Some(1_001)),
        disk_state(&target(1, 2), None),
        disk_state(&target(1, 3), Some(1_000)),
        disk_state(&target(1, 3), None),
        stopped_disk_state(&target(1, 3), false),
        disk_state(&target(2, 2), Some(1_000)),
    ];
    let different: std::collections::BTreeSet<_> = states.iter().collect();
    assert_eq!(different.len(), states.len());
    // The server may restart between the question and the answer.
    assert_eq!(states[0], disk_state(&target(1, 2), Some(1_000)));
}
