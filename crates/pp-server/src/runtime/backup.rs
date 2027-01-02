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

const LONGEST_RESTORE_TURN: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 60 });

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SnapshotSource {
    pub sandbox_id: Uuid,
    pub snapshot_id: Uuid,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_revision"
    )]
    pub profile_revision: Option<String>,
}

fn present_revision<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> Result<Option<String>, D::Error> {
    String::deserialize(input).map(Some)
}

#[derive(Clone, Copy, PartialEq)]
enum Trigger {
    Request,
    Schedule,
    // Without a schedule, only sleeping disks are backed up.
    Parked,
}

#[derive(Default)]
pub(super) struct Schedule {
    policy: Option<Policy>,
    next_due: HashMap<Uuid, Instant>,
    stop_retries: HashMap<Uuid, StopRetry>,
    /// A refused restore comes again soon, and so does a release whose backup found no
    /// place. No scheduled backup starts before this.
    restore_first_until: Option<Instant>,
    /// Since when scheduled backups wait for restores, until one had its turn.
    restore_first_since: Option<Instant>,
    /// Sandboxes with a failed backup of the disk state that is to be released.
    failed_releases: HashMap<Uuid, Uuid>,
    /// The account and the name of this server at the control plane.
    enrolled: Option<(String, String)>,
    tell_enrolled_at: Option<Instant>,
}

struct StopRetry {
    next: Instant,
    attempts: u32,
    failed_upload: Option<Uuid>,
}

impl StopRetry {
    fn new(now: Instant) -> Self {
        Self {
            next: now,
            attempts: 0,
            failed_upload: None,
        }
    }
}

impl StopRetry {
    fn delay(&self, id: Uuid) -> Duration {
        let seconds = (30_u64 << self.attempts.min(4)).min(290) + u64::from(id.as_bytes()[15] % 11);
        Duration::from_secs(if self.attempts == 0 { 30 } else { seconds })
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Purpose {
    Regular,
    /// The last one before a delete.
    Final,
    /// The last one before the sandbox goes to another server.
    Release,
}

impl Runtime {
    pub(super) fn set_enrolled(&self, account: &str, host: &str) {
        self.backup
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .enrolled = Some((account.to_owned(), host.to_owned()));
    }

    /// The node needs it to know its own transfers after a reboot, and forgets it when it
    /// restarts.
    pub(crate) fn tell_enrolled_host(&self) {
        let (account, host_id) = {
            let mut schedule = self
                .backup
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let now = Instant::now();
            if schedule.tell_enrolled_at.is_some_and(|at| now < at) {
                return;
            }
            let Some(enrolled) = schedule.enrolled.clone() else {
                return;
            };
            schedule.tell_enrolled_at = Some(now + Duration::from_secs(60));
            enrolled
        };
        if let Err(error) = self.backup_call(Request::Enrolled { account, host_id }) {
            tracing::debug!(%error, "the node does not know its server yet");
        }
    }

    pub(super) fn update_backup_policy(&self, policy: Option<Policy>) {
        let mut schedule = self
            .backup
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let policy = Some(policy.unwrap_or_default());
        if schedule.policy != policy {
            schedule.policy = policy;
            schedule.stop_retries.clear();
        }
    }

    pub(crate) fn backup_policy(&self) -> Policy {
        self.loaded_backup_policy().unwrap_or_default()
    }

    pub(super) fn loaded_backup_policy(&self) -> Option<Policy> {
        self.backup
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .policy
    }

    /// Backups that follow each other closely could take the slot every time.
    pub(crate) fn let_restore_go_first(&self, wait: Duration) -> Result<(), RuntimeError> {
        let mut schedule = self.backup.lock().map_err(|_| RuntimeError::Poisoned)?;
        let now = Instant::now();
        let since = *schedule.restore_first_since.get_or_insert(now);
        // Many restores must not hold the backups back forever.
        let latest = since + LONGEST_RESTORE_TURN;
        schedule.restore_first_until = Some((now + wait).min(latest));
        Ok(())
    }

    /// Keeps or forgets that a backup of this disk state failed. Returns whether one did.
    pub(super) fn release_backup_failed(&self, id: Uuid, state: Uuid, ended: Option<bool>) -> bool {
        let mut schedule = self
            .backup
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        match ended {
            Some(true) => {
                schedule.failed_releases.insert(id, state);
            }
            Some(false) => {
                schedule.failed_releases.remove(&id);
            }
            None => {}
        }
        schedule.failed_releases.get(&id) == Some(&state)
    }

    pub(crate) fn restores_go_first(&self) -> bool {
        self.backup
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .restore_first_until
            .is_some_and(|until| Instant::now() < until)
    }

    pub(crate) fn tick_backup(&self) -> Result<(), RuntimeError> {
        let policy = self.backup_policy();
        let interval = match policy.schedule_seconds {
            Some(interval) => interval.get(),
            // Without a schedule, a sleeping sandbox is still backed up once.
            None if policy.backs_up_sleepers() && self.sleep_enabled() => 30,
            None => return Ok(()),
        };
        let scheduled = policy.schedule_seconds.is_some();
        self.storage.require_available()?;
        let now = Instant::now();
        let trigger = if scheduled {
            Trigger::Schedule
        } else {
            Trigger::Parked
        };
        let mut candidates = self.read_store()?.backup_candidates(policy.hosted)?;
        if !scheduled {
            let parked = self.parked_ids()?;
            candidates.retain(|id, _| parked.contains(id));
        }
        let selected = {
            let mut schedule = self.backup.lock().map_err(|_| RuntimeError::Poisoned)?;
            if schedule
                .restore_first_until
                .is_some_and(|until| now < until)
            {
                return Ok(());
            }
            schedule
                .next_due
                .retain(|id, _| candidates.contains_key(id));
            candidates
                .into_iter()
                .filter(|(id, _)| schedule.next_due.get(id).is_none_or(|due| now >= *due))
                .min_by_key(|(id, _)| schedule.next_due.get(id).copied())
        };
        let mut had_its_turn = selected.is_none();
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
            let result = self.capture_with_policy(id, candidate.account, trigger);
            had_its_turn = !matches!(result, Err(RuntimeError::Backup(BackupError::Busy)));
            if let Err(error) = &result
                && !matches!(error, RuntimeError::Backup(BackupError::Busy))
            {
                tracing::warn!(sandbox = %id, %error, "scheduled backup deferred");
            }
            let delay = if had_its_turn {
                Duration::from_secs(u64::from(interval))
            } else {
                Duration::from_millis(300 + u64::from(Uuid::new_v4().as_bytes()[0]) * 6)
            };
            self.backup
                .lock()
                .map_err(|_| RuntimeError::Poisoned)?
                .next_due
                .insert(id, now + delay);
        }
        if had_its_turn {
            self.backup
                .lock()
                .map_err(|_| RuntimeError::Poisoned)?
                .restore_first_since = None;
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

    pub(crate) fn final_backups(
        &self,
        account: String,
        host: String,
    ) -> Result<pp_api::FinalBackups, RuntimeError> {
        let request = Request::FinalBackups {
            owner: Some(crate::backup::Owner {
                account: Some(account),
                host: Some(host),
            }),
            give_up: None,
        };
        match self.backup_call(request)? {
            Reply::FinalBackups(finals) => Ok(finals),
            _ => Err(RuntimeError::Backup(BackupError::Unavailable)),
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
        self.capture_with_policy(id, account, Trigger::Request)
    }

    fn capture_with_policy(
        &self,
        id: Uuid,
        account: Option<String>,
        trigger: Trigger,
    ) -> Result<StateSnapshot, RuntimeError> {
        self.storage.require_available()?;
        let lock = self.sandbox_lock(id, "capture_backup")?;
        let deadline = Instant::now() + super::idle_sleep::WAIT_FOR_IDLE_SLEEP;
        let _guard = if trigger == Trigger::Request && self.idle_sleep.enabled() {
            super::idle_sleep::lock_sleep_operation(&lock, deadline).map_err(
                |error| match error {
                    RuntimeError::Driver(VmmError::SleepBusy) => {
                        RuntimeError::Backup(BackupError::Busy)
                    }
                    error => error,
                },
            )?
        } else {
            lock.try_lock()
                .map_err(|_| RuntimeError::Backup(BackupError::Busy))?
        };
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
        if trigger == Trigger::Request {
            self.wait_for_idle_sleep(id, deadline)?;
        } else if self.idle_capture_pending(id) {
            return Err(RuntimeError::Backup(BackupError::Busy));
        }
        let reuse_unchanged = trigger != Trigger::Request;
        if let Some(epoch) = self.parked_backup_epoch(id)? {
            return self.capture_parked(sandbox, account, epoch, reuse_unchanged, Purpose::Regular);
        }
        if trigger == Trigger::Parked {
            // It woke since it was selected, so nothing is due.
            return Err(RuntimeError::Backup(BackupError::Busy));
        }
        self.track_hosted_capture(id, account.is_some(), || {
            self.submit_capture(sandbox, account, false, reuse_unchanged, None)
        })
    }

    // A capture of a live sandbox makes its final backup owed, because the
    // sandbox can write again after it. A failed capture leaves it owed too.
    pub(super) fn track_hosted_capture(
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

    fn parked_backup_epoch(&self, id: Uuid) -> Result<Option<u64>, RuntimeError> {
        if !self.sleep_enabled() {
            return Ok(None);
        }
        let power = self.power(id)?;
        if matches!(
            power.power,
            pp_api::power::SleepState::Sleeping | pp_api::power::SleepState::Waking
        ) {
            return Err(RuntimeError::Backup(BackupError::Busy));
        }
        Ok(power.parked_at_ms)
    }

    // The sleep call runs without the sandbox lock. Take it again so a wake,
    // a scheduled capture or the final release cannot interleave.
    pub(super) fn capture_newly_parked(
        &self,
        sandbox: Sandbox,
        hosted: bool,
    ) -> Result<(), RuntimeError> {
        let id = sandbox.id;
        let lock = self.sandbox_lock(id, "capture_parked")?;
        let _guard = lock
            .try_lock()
            .map_err(|_| RuntimeError::Backup(BackupError::Busy))?;
        let account = self.read_store()?.hosted_backup_account(id)?;
        if account.is_some() == hosted
            && let Some(epoch) = self.parked_backup_epoch(id)?
        {
            self.capture_parked(sandbox, account, epoch, true, Purpose::Regular)?;
        }
        Ok(())
    }

    pub(super) fn capture_parked(
        &self,
        sandbox: Sandbox,
        account: Option<String>,
        epoch: u64,
        reuse_unchanged: bool,
        purpose: Purpose,
    ) -> Result<StateSnapshot, RuntimeError> {
        let id = sandbox.id;
        self.track_hosted_capture(id, account.is_some(), || {
            self.capture_parked_once(sandbox, account, epoch, reuse_unchanged, purpose)
        })
    }

    fn capture_parked_once(
        &self,
        sandbox: Sandbox,
        account: Option<String>,
        epoch: u64,
        reuse_unchanged: bool,
        purpose: Purpose,
    ) -> Result<StateSnapshot, RuntimeError> {
        let id = sandbox.id;
        // An explicit request always gets a new backup. Otherwise one backup
        // recorded for this sleep is enough, because the disk cannot change.
        let recorded = if reuse_unchanged {
            self.read_store()?.parked_backup_snapshot(id, epoch)?
        } else {
            None
        };
        if let Some(snapshot) = recorded {
            let hosted = if account.is_some() {
                let target = self
                    .read_store()?
                    .hosted_target(id)?
                    .ok_or(RuntimeError::NotFound("sandbox not found"))?;
                Some(HostedSource {
                    account_id: target.account_id,
                    sandbox_id: id,
                    revision_switch: None,
                    sandbox_type: None,
                    host_id: Some(target.host_id),
                })
            } else {
                None
            };
            match self.backup_call(Request::Get {
                id: snapshot,
                hosted,
            }) {
                Ok(Reply::Snapshot(snapshot)) if snapshot.status != BackupStatus::Failed => {
                    return Ok(snapshot);
                }
                Ok(_) | Err(RuntimeError::Backup(BackupError::Missing)) => {}
                Err(error) => return Err(error),
            }
        }
        // Only hosted lookups follow a finished check to the backup it confirmed.
        let reuse_unchanged = reuse_unchanged && account.is_some();
        let snapshot =
            self.submit_capture_request(sandbox, account, true, reuse_unchanged, None, purpose)?;
        self.store()?.record_parked_backup(id, epoch, snapshot.id)?;
        Ok(snapshot)
    }

    pub(super) fn capture_on_transition(&self, sandbox: &Sandbox) {
        let _ = self.capture_lifecycle_disk(sandbox, None, false);
    }

    pub(super) fn capture_before_stop(
        &self,
        sandbox: &Sandbox,
        deadline: Instant,
        owed: bool,
    ) -> Result<(), RuntimeError> {
        self.capture_lifecycle_disk(sandbox, Some(deadline), owed)
    }

    fn capture_lifecycle_disk(
        &self,
        sandbox: &Sandbox,
        deadline: Option<Instant>,
        owed: bool,
    ) -> Result<(), RuntimeError> {
        let result = (|| {
            let account = self.read_store()?.hosted_backup_account(sandbox.id)?;
            if !owed && account.is_some() != self.backup_policy().hosted {
                return Ok(());
            }
            if ensure_unprotected(sandbox).is_err() {
                return Ok(());
            }
            if let Some(deadline) = deadline {
                self.submit_final_capture(sandbox.clone(), account, deadline)
                    .map(drop)
            } else {
                self.submit_capture(sandbox.clone(), account, true, true, None)
                    .map(drop)
            }
        })();
        match result {
            Err(RuntimeError::Driver(VmmError::SleepBusy)) if deadline.is_some() => {
                Err(RuntimeError::Backup(BackupError::Busy))
            }
            Err(error @ RuntimeError::Driver(VmmError::CaptureUnconfirmed))
                if deadline.is_some() =>
            {
                Err(error)
            }
            Err(error) => {
                tracing::warn!(sandbox = %sandbox.id, %error, "lifecycle backup skipped");
                Ok(())
            }
            Ok(()) => Ok(()),
        }
    }

    fn submit_final_capture(
        &self,
        sandbox: Sandbox,
        account: Option<String>,
        deadline: Instant,
    ) -> Result<StateSnapshot, RuntimeError> {
        let mut backoff = Duration::from_millis(50);
        loop {
            match self.submit_capture_request(
                sandbox.clone(),
                account.clone(),
                true,
                true,
                None,
                Purpose::Final,
            ) {
                Err(RuntimeError::Driver(VmmError::SleepBusy)) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(VmmError::SleepBusy.into());
                    }
                    std::thread::sleep(backoff.min(remaining));
                    if Instant::now() >= deadline {
                        return Err(VmmError::SleepBusy.into());
                    }
                    backoff = (backoff * 2).min(Duration::from_secs(1));
                }
                result => return result,
            }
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
        self.submit_capture_request(
            sandbox,
            account,
            report_busy,
            reuse_unchanged,
            deadline,
            Purpose::Regular,
        )
    }

    pub(super) fn submit_capture_request(
        &self,
        sandbox: Sandbox,
        account: Option<String>,
        report_busy: bool,
        reuse_unchanged: bool,
        deadline: Option<Instant>,
        purpose: Purpose,
    ) -> Result<StateSnapshot, RuntimeError> {
        // Only a delete asks for this distinction.
        let distinguish_capture_busy = purpose == Purpose::Final;
        let guest = self.backup_guest(&sandbox)?;
        let (placement, sandbox_type) = match &account {
            Some(account) => {
                let (placement, sandbox_type) =
                    self.capture_placement(sandbox.id, account, purpose)?;
                (Some(placement), sandbox_type)
            }
            None => (None, None),
        };
        // Read before the call: the store must stay free during the backup.
        let remember = self.read_store()?.elastic_state()?.is_some();
        match self.backup_call_until(
            Request::Capture {
                sandbox,
                sandbox_type,
                guest,
                report_busy,
                distinguish_capture_busy,
                account,
                placement,
                reuse_unchanged,
                remember,
                last: distinguish_capture_busy,
            },
            deadline,
        )? {
            Reply::Snapshot(snapshot) => Ok(snapshot),
            Reply::CaptureBusy => Err(VmmError::SleepBusy.into()),
            _ => Err(RuntimeError::Backup(BackupError::Unavailable)),
        }
    }

    pub(super) fn backup_guest(
        &self,
        sandbox: &Sandbox,
    ) -> Result<pp_profile::Guest, RuntimeError> {
        let profile = self
            .profile(&sandbox.profile_id)?
            .ok_or(RuntimeError::NotFound("profile not found"))?;
        Ok(profile.guest.clone())
    }

    /// Where a hosted sandbox runs, if this server may still export it.
    pub(super) fn capture_placement(
        &self,
        id: Uuid,
        account: &str,
        purpose: Purpose,
    ) -> Result<(CapturePlacement, Option<crate::backup::SnapshotType>), RuntimeError> {
        let store = self.read_store()?;
        // A release is signed for this boot, and only the disk is read for it.
        let release = purpose == Purpose::Release;
        let mut target = store.hosted_target(id)?;
        if release && target.is_none() {
            // Its start from the kept disk is not finished.
            target = store.pending_placement(id)?;
        }
        let target = target
            .filter(|target| target.account_id == account)
            .ok_or(RuntimeError::NotFound("sandbox not found"))?;
        // A customer delete can retry its final backup after the node
        // refuses deletion. Superseded placements must never export.
        if store.placement_superseded(&target)? {
            return Err(RuntimeError::Conflict("placement is superseded"));
        }
        if !release {
            let record = store
                .hosted_record(&target)?
                .ok_or(RuntimeError::NotFound("sandbox not found"))?;
            if !super::placement::placement_confirmed(&store, &record)? {
                return Err(VmmError::BootConfirmationRequired.into());
            }
        }
        let sandbox_type = store
            .hosted_sandbox_type(id)?
            .map(|(id, revision)| crate::backup::SnapshotType { id, revision });
        let placement = CapturePlacement {
            generation: target
                .generation
                .try_into()
                .map_err(|_| RuntimeError::Backup(BackupError::Corrupt))?,
            host_id: target.host_id,
        };
        Ok((placement, sandbox_type))
    }

    pub(super) fn backup_call(&self, request: Request) -> Result<Reply, RuntimeError> {
        self.backup_call_until(request, None)
    }

    pub(super) fn backup_call_until(
        &self,
        request: Request,
        deadline: Option<Instant>,
    ) -> Result<Reply, RuntimeError> {
        let limit = deadline.map(|deadline| {
            let left = deadline.saturating_duration_since(Instant::now());
            left.min(super::hosted::DISK_NODE_TIMEOUT)
        });
        self.backup_call_within(request, limit)
    }

    pub(super) fn backup_call_within(
        &self,
        request: Request,
        limit: Option<Duration>,
    ) -> Result<Reply, RuntimeError> {
        let request = NodeRequest::Backup { request };
        let reply = match limit {
            Some(limit) => self.hosted_disk_node_within(request, limit)?,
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

    pub(super) fn retry_stop_next_sweep(&self, id: Uuid) {
        if let Some(retry) = self
            .backup
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .stop_retries
            .get_mut(&id)
        {
            retry.next = Instant::now();
        }
    }

    pub(super) fn record_stop_attempt(&self, id: Uuid, failed_or_unconfirmed: bool) {
        if let Some(retry) = self
            .backup
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .stop_retries
            .get_mut(&id)
        {
            if failed_or_unconfirmed {
                retry.next = Instant::now() + retry.delay(id);
            }
            retry.attempts = retry.attempts.saturating_add(1);
        }
    }

    pub(super) fn record_stop_upload_failure(&self, id: Uuid, snapshot: Uuid) {
        let now = Instant::now();
        let mut backup = self
            .backup
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let retry = backup
            .stop_retries
            .entry(id)
            .or_insert_with(|| StopRetry::new(now));
        if retry.failed_upload != Some(snapshot) {
            // Submission (including an unconfirmed reply) counted this attempt already.
            // A receipt recovered after a restart supplies the first observation instead.
            retry.attempts = retry.attempts.max(1) - 1;
            retry.next = now + retry.delay(id);
            retry.attempts += 1;
            retry.failed_upload = Some(snapshot);
        }
    }

    pub(super) fn reset_stop_retry(&self, id: Uuid) {
        self.backup
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .stop_retries
            .remove(&id);
    }

    pub(super) fn take_stop_retry(&self, id: Uuid) -> bool {
        let now = Instant::now();
        let mut backup = self
            .backup
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let retry = backup
            .stop_retries
            .entry(id)
            .or_insert_with(|| StopRetry::new(now));
        if now < retry.next {
            return false;
        }
        retry.next = now + retry.delay(id);
        true
    }

    #[cfg(test)]
    pub(crate) fn stop_retry_for_test(&self, id: Uuid) -> Option<(u32, Duration)> {
        self.backup
            .lock()
            .unwrap()
            .stop_retries
            .get(&id)
            .map(|retry| {
                (
                    retry.attempts,
                    retry.next.saturating_duration_since(Instant::now()),
                )
            })
    }

    #[cfg(test)]
    pub(crate) fn advance_stop_retry_for_test(&self, id: Uuid, elapsed: Duration) {
        self.backup
            .lock()
            .unwrap()
            .stop_retries
            .get_mut(&id)
            .unwrap()
            .next -= elapsed;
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
            on_wake: None,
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
            NodeReply::ImageUnchecked => Err(RuntimeError::ImageUnchecked),
            NodeReply::ImageUnusable => Err(RuntimeError::ImageUnusable),
            NodeReply::RegistrationExpired => Err(RuntimeError::Conflict(
                "The restore request ran out of time before it could start.",
            )),
            _ => Err(VmmError::Driver("unexpected node restore response".into()).into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_retry_grows_with_jitter_and_resets_after_policy_changes() {
        let mut retry = StopRetry::new(Instant::now());
        let first = Uuid::nil();
        let second = Uuid::from_u128(5);
        assert_eq!(retry.delay(first), Duration::from_secs(30));
        retry.attempts = 1;
        assert_eq!(retry.delay(first), Duration::from_secs(60));
        assert_eq!(retry.delay(second), Duration::from_secs(65));
        retry.attempts = u32::MAX;
        assert_eq!(retry.delay(second), Duration::from_secs(295));

        let store = pp_store::Store::in_memory("backup").unwrap();
        let runtime = Runtime::new(
            store,
            &pp_profile::built_in_profiles().unwrap(),
            None,
            2.try_into().unwrap(),
        )
        .unwrap();
        runtime.update_backup_policy(None);
        assert!(runtime.take_stop_retry(first));
        runtime.record_stop_attempt(first, false);
        assert!(!runtime.take_stop_retry(first));
        runtime.update_backup_policy(Some(Policy::default()));
        assert!(!runtime.take_stop_retry(first));
        runtime.update_backup_policy(Some(Policy {
            hosted: true,
            ..Policy::default()
        }));
        assert!(runtime.take_stop_retry(first));
        assert_eq!(
            runtime.backup.lock().unwrap().stop_retries[&first].attempts,
            0
        );
        let policy = Policy {
            hosted: true,
            destination_revision: Some(1),
            ..Policy::default()
        };
        runtime.update_backup_policy(Some(policy));
        assert!(runtime.take_stop_retry(first));
        runtime.update_backup_policy(Some(policy));
        assert!(!runtime.take_stop_retry(first));
        runtime.update_backup_policy(Some(Policy {
            destination_revision: Some(2),
            ..policy
        }));
        assert!(runtime.take_stop_retry(first));
    }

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
            .get_mut(&first)
            .unwrap()
            .next = Instant::now();
        assert!(runtime.take_stop_retry(first));
        assert!(!runtime.take_stop_retry(second));
    }
}
