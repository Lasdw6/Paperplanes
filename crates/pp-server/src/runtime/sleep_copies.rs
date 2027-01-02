//! Decides which sleeping sandbox is copied to the backup storage next.

use super::{Runtime, RuntimeError, ensure_unprotected, is_parked, now_ms};
use crate::{
    backup::{CopySleep, Reply, Request, SleepCopied},
    node::{NodeReply, NodeRequest},
};
use pp_api::BackupError;
use pp_vmm::{AwayStage, VmmError};
use std::{
    collections::{HashMap, HashSet},
    sync::atomic::Ordering,
    time::{Duration, Instant},
};
use uuid::Uuid;

/// Short naps are not worth the requests.
const ASLEEP_FIRST: Duration = Duration::from_secs(5 * 60);
const SETTLE_EVERY: Duration = Duration::from_secs(60);
/// A finished copy is checked again, because the sandbox could have woken and fallen
/// asleep again between two looks.
const CHECK_AGAIN: Duration = Duration::from_secs(10 * 60);
const FIRST_RETRY: Duration = Duration::from_secs(30);
const LAST_RETRY: Duration = Duration::from_secs(60 * 60);
/// Most troubles end sooner, for example with the next start of the node.
const WARN_AFTER: Duration = Duration::from_secs(15 * 60);
/// Bounds the work of one tick with thousands of sleepers.
const PER_TICK: usize = 32;

#[derive(Default)]
pub(super) struct SleepCopies {
    sleepers: HashMap<Uuid, Sleeper>,
    settle_at: Option<Instant>,
}

/// The disk of a sandbox that only the storage has is not counted toward the disk limit.
/// Only the node knows where a disk is, and the store repeats what it says. A wake counts
/// the disk again first. This keeps an answer from before that wake from undoing it.
#[derive(Default)]
pub(super) struct StorageRoom {
    /// Wakes that the node has not answered yet.
    waking: HashMap<Uuid, usize>,
    /// Those, and all that began since the node was asked.
    woken: HashSet<Uuid>,
}

struct Sleepers {
    parked: HashSet<Uuid>,
    /// They have begun to leave, and their files are still on the server.
    leaving: HashSet<Uuid>,
}

/// A wake that may bring a sandbox back from the storage.
pub(super) struct Waking<'a> {
    runtime: &'a Runtime,
    id: Uuid,
}

impl Drop for Waking<'_> {
    fn drop(&mut self) {
        let mut room = self.runtime.storage_room();
        if let Some(wakes) = room.waking.get_mut(&self.id) {
            *wakes -= 1;
            if *wakes == 0 {
                room.waking.remove(&self.id);
            }
        }
    }
}

struct Sleeper {
    /// When it fell asleep, once that is known.
    parked_at_ms: Option<u64>,
    /// The sleep that the rest is about.
    sleep: Option<u64>,
    next: Instant,
    tries: u32,
    /// A copy of this sleep was begun before.
    started: bool,
    trouble: Option<Trouble>,
}

/// Why this sleep is still not copied.
struct Trouble {
    since: Instant,
    warned: bool,
}

impl Sleeper {
    fn new(now: Instant) -> Self {
        Self {
            parked_at_ms: None,
            sleep: None,
            next: now,
            tries: 0,
            started: false,
            trouble: None,
        }
    }

    /// It can have woken and fallen asleep again between two looks.
    fn sleeps_since(&mut self, parked_at_ms: u64) {
        if self.sleep.replace(parked_at_ms) != Some(parked_at_ms) {
            self.started = false;
            self.trouble = None;
        }
        self.parked_at_ms = Some(parked_at_ms);
    }

    /// Nothing else tells that this sandbox keeps its room here and would be lost with
    /// this server.
    fn not_copied(&mut self, id: Uuid, reason: &str, now: Instant) {
        let trouble = self.trouble.get_or_insert(Trouble {
            since: now,
            warned: false,
        });
        if trouble.warned || now.duration_since(trouble.since) < WARN_AFTER {
            return;
        }
        trouble.warned = true;
        tracing::warn!(
            sandbox = %id,
            reason,
            "a sleeping sandbox could not be copied to the backup storage for 15 minutes, and the server goes on trying"
        );
    }

    /// Longer after every try that did not show a finished copy.
    fn retry(&mut self, now: Instant) {
        let pause = FIRST_RETRY * (1 << self.tries.min(7));
        self.next = now + pause.min(LAST_RETRY);
        self.tries += 1;
    }

    fn answered(&mut self, id: Uuid, copied: SleepCopied, now: Instant) {
        match copied {
            SleepCopied::Done => {
                self.trouble = None;
                self.tries = 0;
                self.next = now + CHECK_AGAIN;
            }
            SleepCopied::Started => {
                if std::mem::replace(&mut self.started, true) {
                    self.not_copied(id, "its copies were begun but never finished", now);
                } else {
                    self.trouble = None;
                }
                self.retry(now);
            }
            // The copy is finished. Only its disk stays here for longer.
            SleepCopied::Leaving => {
                self.trouble = None;
                self.retry(now);
            }
            SleepCopied::NotNow(reason) => {
                self.not_copied(id, &reason, now);
                self.parked_at_ms = None;
                self.retry(now);
            }
        }
    }
}

/// The sleepers to ask for now, longest asleep first.
fn due(sleepers: &HashMap<Uuid, Sleeper>, now: Instant) -> Vec<(Uuid, u64)> {
    let mut due: Vec<_> = sleepers
        .iter()
        .filter(|(_, sleeper)| now >= sleeper.next)
        .filter_map(|(id, sleeper)| Some((*id, sleeper.parked_at_ms?)))
        .collect();
    due.sort_unstable_by_key(|(id, parked_at_ms)| (*parked_at_ms, *id));
    due.truncate(PER_TICK);
    due
}

impl Runtime {
    fn sleep_copies(&self) -> std::sync::MutexGuard<'_, SleepCopies> {
        self.sleep_copies
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// Those that the log has a warning about.
    pub(super) fn sleepers_not_copied(&self) -> u32 {
        let copies = self.sleep_copies();
        let warned = |sleeper: &&Sleeper| {
            let trouble = sleeper.trouble.as_ref();
            trouble.is_some_and(|trouble| trouble.warned)
        };
        copies.sleepers.values().filter(warned).count() as u32
    }

    fn storage_room(&self) -> std::sync::MutexGuard<'_, StorageRoom> {
        self.storage_room
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// Before every wake of a hosted sandbox. Keep the result until the node has answered.
    pub(super) fn take_storage_room(&self, id: Uuid) -> Result<Waking<'_>, RuntimeError> {
        {
            let mut room = self.storage_room();
            room.woken.insert(id);
            *room.waking.entry(id).or_default() += 1;
        }
        let waking = Waking { runtime: self, id };
        if self.read_store()?.disk_in_storage(id)? {
            let limit = self.hosted_disk_limit_mib.load(Ordering::Acquire);
            if !self.store()?.take_disk_from_storage(id, limit)? {
                tracing::info!(sandbox = %id, "no room under the disk limit to wake from the storage");
                return Err(RuntimeError::WakeCapacity);
            }
        }
        Ok(waking)
    }

    /// Asks the node for the sandboxes that are asleep, and counts exactly the disks that
    /// it has. This needs no switch and no earlier answer, so a wake that failed, a
    /// restart or a switch that was turned off cannot leave a wrong count behind.
    fn sleepers(&self) -> Result<Sleepers, RuntimeError> {
        {
            let mut room = self.storage_room();
            room.woken = room.waking.keys().copied().collect();
        }
        let NodeReply::Inventory { sleeping, away, .. } =
            self.backend.call(NodeRequest::Inventory)?
        else {
            return Err(VmmError::Driver("unexpected power inventory response".into()).into());
        };
        let (in_storage, leaving): (HashSet<_>, HashSet<_>) =
            away.keys().partition(|id| away[*id] == AwayStage::Removed);
        // No wake begins until this is written down.
        let room = self.storage_room();
        let noted = self.read_store()?.disks_in_storage()?;
        for id in noted.symmetric_difference(&in_storage) {
            if room.woken.contains(id) {
                continue;
            }
            if in_storage.contains(id) {
                self.store()?.set_disk_in_storage(*id)?;
            } else {
                self.store()?.count_disk_here(*id)?;
            }
        }
        let parked = sleeping
            .into_iter()
            .filter(|(_, state)| is_parked(*state))
            .map(|(id, _)| id)
            .collect();
        Ok(Sleepers { parked, leaving })
    }

    pub(crate) fn tick_sleep_copies(&self) -> Result<(), RuntimeError> {
        if !self.has_hosted() || !self.understands_sleep() {
            return Ok(());
        }
        self.storage.require_available()?;
        let Sleepers { parked, leaving } = self.sleepers()?;
        let policy = self.backup_policy();
        if !policy.hosted {
            self.sleep_copies().sleepers.clear();
            return Ok(());
        }
        if self.restores_go_first() {
            return Ok(());
        }
        let now = Instant::now();
        // Also with the switch off: old copies go once their sandbox ran, and a sandbox
        // that has begun to leave is not left halfway.
        self.settle_sleep_copies(now)?;
        let mut candidates = self.read_store()?.backup_candidates(true)?;
        candidates
            .retain(|id, _| parked.contains(id) && (policy.sleep_copies || leaving.contains(id)));
        let unknown: Vec<_> = {
            let mut copies = self.sleep_copies();
            copies.sleepers.retain(|id, _| candidates.contains_key(id));
            for id in candidates.keys() {
                let sleepers = &mut copies.sleepers;
                sleepers.entry(*id).or_insert_with(|| Sleeper::new(now));
            }
            copies
                .sleepers
                .iter()
                .filter(|(_, sleeper)| sleeper.parked_at_ms.is_none() && now >= sleeper.next)
                .map(|(id, _)| *id)
                .take(PER_TICK)
                .collect()
        };
        for id in unknown {
            // It can have woken or gone since the list was made.
            let power = self.power(id);
            let parked_at_ms = power.as_ref().ok().and_then(|power| power.parked_at_ms);
            let asleep_ms = now_ms()?.saturating_sub(parked_at_ms.unwrap_or(u64::MAX));
            if let Some(sleeper) = self.sleep_copies().sleepers.get_mut(&id) {
                match parked_at_ms {
                    Some(parked_at_ms) => {
                        sleeper.sleeps_since(parked_at_ms);
                        sleeper.next =
                            now + ASLEEP_FIRST.saturating_sub(Duration::from_millis(asleep_ms));
                    }
                    None => {
                        let reason = match power {
                            Err(error) => error.to_string(),
                            Ok(_) => "the server does not know when it fell asleep".into(),
                        };
                        sleeper.not_copied(id, &reason, now);
                        sleeper.retry(now);
                    }
                }
            }
        }
        let due = due(&self.sleep_copies().sleepers, now);
        for (id, parked_at_ms) in due {
            let Some(account) = candidates
                .get(&id)
                .and_then(|candidate| candidate.account.clone())
            else {
                continue;
            };
            let copied = match self.copy_sleep(id, account, parked_at_ms) {
                // Another copy is being made.
                Err(RuntimeError::Backup(BackupError::Busy)) => break,
                Err(error) => {
                    tracing::debug!(sandbox = %id, %error, "sleeping sandbox not copied");
                    SleepCopied::NotNow(error.to_string())
                }
                Ok(copied) => copied,
            };
            let started = copied == SleepCopied::Started;
            if let Some(sleeper) = self.sleep_copies().sleepers.get_mut(&id) {
                sleeper.answered(id, copied, now);
            }
            if started {
                break;
            }
        }
        Ok(())
    }

    fn settle_sleep_copies(&self, now: Instant) -> Result<(), RuntimeError> {
        if self.sleep_copies().settle_at.is_some_and(|at| now < at) {
            return Ok(());
        }
        match self.backup_call(Request::SettleSleepCopies) {
            // The next tick tries again.
            Err(RuntimeError::Backup(BackupError::Busy)) => return Ok(()),
            Err(error) => tracing::warn!(%error, "copies of woken sandboxes not marked as used"),
            Ok(_) => {}
        }
        self.sleep_copies().settle_at = Some(now + SETTLE_EVERY);
        Ok(())
    }

    fn copy_sleep(
        &self,
        id: Uuid,
        account: String,
        parked_at_ms: u64,
    ) -> Result<SleepCopied, RuntimeError> {
        let lock = self.sandbox_lock(id, "copy_sleep")?;
        let Ok(_guard) = lock.try_lock() else {
            return Ok(SleepCopied::not_now(&VmmError::SleepBusy));
        };
        let sandbox = self
            .read_store()?
            .sandbox(id)?
            .filter(|(_, deleted)| !deleted)
            .map(|(sandbox, _)| sandbox)
            .ok_or(RuntimeError::NotFound("sandbox not found"))?;
        ensure_unprotected(&sandbox)?;
        self.ensure_current_node(&sandbox)?;
        let guest = self.backup_guest(&sandbox)?;
        let (placement, sandbox_type) =
            self.capture_placement(id, &account, super::backup::Purpose::Regular)?;
        match self.backup_call(Request::CopySleep(Box::new(CopySleep {
            sandbox,
            sandbox_type,
            guest,
            account,
            placement,
            parked_at_ms,
        })))? {
            Reply::SleepCopy(copied) => Ok(copied),
            _ => Err(RuntimeError::Backup(BackupError::Unavailable)),
        }
    }
}

#[cfg(test)]
mod tests;
