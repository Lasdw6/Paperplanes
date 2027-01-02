use super::*;
use pp_api::hosted::{
    Attempt, ContinuationGrant, CreateOutcome, RejectionReason, Sandbox as HostedSandbox, Target,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::collections::HashSet;

pub enum HostedAdmission {
    Launch,
    Outcome(CreateOutcome),
}

pub struct HostedCapacityUsage {
    pub active: u32,
    pub profile_active: u32,
    pub disk_mib: u64,
    pub admitting: bool,
}

pub struct HostedLimits {
    pub max_per_node: u32,
    pub max_sandboxes: u32,
    pub disk_mib: u32,
    pub max_disk_mib: u32,
}

#[derive(Deserialize, Serialize)]
pub struct HostedLeaseChange {
    pub sandbox: HostedSandbox,
    pub expires_at_ms: u64,
    pub mutation_id: String,
    pub fingerprint: [u8; 32],
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
pub enum HostedDisk {
    #[default]
    Retained,
    Capture(Option<Uuid>),
    Released,
    Lost,
}

impl HostedDisk {
    pub fn is_released(self) -> bool {
        matches!(self, Self::Released | Self::Lost)
    }
}

#[derive(Debug)]
pub struct BackupRetirement {
    pub id: i64,
    pub account_id: String,
    pub sandbox_id: Uuid,
    pub generation: u64,
    pub expired_at_ms: Option<u64>,
}

pub struct HostedRecord {
    pub sandbox: HostedSandbox,
    pub grant: Option<ContinuationGrant>,
    pub expires_at_ms: u64,
    pub boot_id: Option<Uuid>,
}

pub enum HostedReceipt<T> {
    Missing,
    InProgress,
    Complete(T),
    Conflict,
}

#[derive(Clone, Copy)]
pub struct HostedMutation<'a> {
    pub account_id: &'a str,
    pub host_id: &'a str,
    pub purpose: &'a str,
    pub resource: &'a str,
    pub id: &'a str,
    pub fingerprint: &'a [u8],
}

impl HostedMutation<'_> {
    fn values(&self) -> [&str; 5] {
        [
            self.account_id,
            self.host_id,
            self.purpose,
            self.resource,
            self.id,
        ]
    }
}

impl Store {
    pub fn has_hosted_enrollment(&self) -> Result<bool, StoreError> {
        Ok(self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM hosted_enrollment)",
            [],
            |row| row.get(0),
        )?)
    }

    pub fn pin_hosted_enrollment(
        &self,
        account: &str,
        host: &str,
        origin: &str,
    ) -> Result<bool, StoreError> {
        self.db.execute(
            "INSERT INTO hosted_enrollment (account_id, host_id, origin)
             VALUES (?1, ?2, ?3) ON CONFLICT DO NOTHING",
            params![account, host, origin],
        )?;
        Ok(self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM hosted_enrollment
             WHERE account_id = ?1 AND host_id = ?2 AND origin = ?3)",
            params![account, host, origin],
            |row| row.get(0),
        )?)
    }

    pub fn hosted_attempt(&self, attempt: &Attempt) -> Result<CreateOutcome, StoreError> {
        let existing = attempt_row(&self.db, attempt)?;
        match existing {
            Some((operation, _, outcome)) if operation == attempt.operation_id => {
                self.replayed_outcome(attempt, serde_json::from_str(&outcome)?)
            }
            _ => Ok(CreateOutcome::Unknown {
                attempt: attempt.clone(),
            }),
        }
    }

    /// A start that was ready stays ready. Once a newer generation took its place,
    /// nothing is known about it any more. A moved sandbox that was deleted since is
    /// shown as deleted, so a caller that missed the answer learns that nothing is left.
    fn replayed_outcome(
        &self,
        attempt: &Attempt,
        mut outcome: CreateOutcome,
    ) -> Result<CreateOutcome, StoreError> {
        if let CreateOutcome::Ready { sandbox, .. } = &mut outcome {
            let Some(record) = self.hosted_record(&sandbox.target)? else {
                return Ok(CreateOutcome::Unknown {
                    attempt: attempt.clone(),
                });
            };
            if sandbox.target.generation > 1
                && record.sandbox.state == pp_api::hosted::SandboxState::Deleted
            {
                **sandbox = record.sandbox;
            }
        }
        Ok(outcome)
    }

    /// Atomically reserve the attempt key against any late admission. An existing
    /// record, including a pending create, retains its original outcome.
    pub fn fence_missing_hosted_attempt(
        &mut self,
        attempt: &Attempt,
        fenced_at: String,
    ) -> Result<CreateOutcome, StoreError> {
        let outcome = CreateOutcome::FencedNoEffect {
            attempt: attempt.clone(),
            fenced_at,
        };
        let inserted = self.db.execute(
            "INSERT INTO hosted_attempts
             (account_id, host_id, attempt_key, operation_id, fingerprint, runtime_account_id, disk_mib, outcome)
             VALUES (?1, ?2, ?3, ?4, X'', ?5, 0, ?6)
             ON CONFLICT (account_id, host_id, attempt_key) DO NOTHING",
            params![
                attempt.account_id, attempt.host_id, attempt.attempt_key, attempt.operation_id,
                self.account_id, serde_json::to_string(&outcome)?,
            ],
        )?;
        if inserted == 1 {
            return Ok(outcome);
        }
        self.hosted_attempt(attempt)
    }

    pub fn admit_hosted(
        &mut self,
        attempt: &Attempt,
        fingerprint: &[u8],
        reservation: &PreparedReservation,
        limits: HostedLimits,
        rejection: impl FnOnce() -> Result<Option<RejectionReason>, StoreError>,
    ) -> Result<HostedAdmission, StoreError> {
        self.admit_hosted_for_type(attempt, fingerprint, reservation, limits, None, rejection)
    }

    pub fn admit_hosted_for_type(
        &mut self,
        attempt: &Attempt,
        fingerprint: &[u8],
        reservation: &PreparedReservation,
        limits: HostedLimits,
        sandbox_type: Option<HostedTypeAdmission<'_>>,
        rejection: impl FnOnce() -> Result<Option<RejectionReason>, StoreError>,
    ) -> Result<HostedAdmission, StoreError> {
        self.admit_hosted_inner(
            attempt,
            fingerprint,
            reservation,
            limits,
            sandbox_type,
            None,
            rejection,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn admit_hosted_placement(
        &mut self,
        attempt: &Attempt,
        fingerprint: &[u8],
        reservation: &PreparedReservation,
        limits: HostedLimits,
        sandbox_type: Option<HostedTypeAdmission<'_>>,
        placement: PlacementAdmission<'_>,
        rejection: impl FnOnce() -> Result<Option<RejectionReason>, StoreError>,
    ) -> Result<HostedAdmission, StoreError> {
        self.admit_hosted_inner(
            attempt,
            fingerprint,
            reservation,
            limits,
            sandbox_type,
            Some(placement),
            rejection,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn admit_hosted_inner(
        &mut self,
        attempt: &Attempt,
        fingerprint: &[u8],
        reservation: &PreparedReservation,
        limits: HostedLimits,
        sandbox_type: Option<HostedTypeAdmission<'_>>,
        placement: Option<PlacementAdmission<'_>>,
        rejection: impl FnOnce() -> Result<Option<RejectionReason>, StoreError>,
    ) -> Result<HostedAdmission, StoreError> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(placement) = &placement {
            hosted_placement::check_order(&tx, &self.account_id, placement, attempt)?;
        }
        if let Some((operation, saved, outcome)) = attempt_row(&tx, attempt)? {
            // A missing-attempt fence has no create payload to fingerprint.
            if operation != attempt.operation_id || (!saved.is_empty() && saved != fingerprint) {
                return Ok(HostedAdmission::Outcome(rejected(
                    attempt,
                    RejectionReason::IdempotencyConflict,
                )));
            }
            let outcome = serde_json::from_str(&outcome)?;
            drop(tx);
            return Ok(HostedAdmission::Outcome(
                self.replayed_outcome(attempt, outcome)?,
            ));
        }
        if let Some(placement) = &placement {
            tx.execute_batch("SAVEPOINT placement_predecessor")?;
            hosted_placement::prepare_order(&tx, &self.account_id, placement)?;
        }
        let now_ms: i64 = tx.query_row(
            "SELECT CAST(unixepoch('subsec') * 1000 AS INTEGER)",
            [],
            |row| row.get(0),
        )?;
        let (draining, fenced) =
            hosted_admission_status(&tx, &attempt.account_id, &attempt.host_id, now_ms)?;
        let now_ms = now_ms as u64;
        let reason = match rejection()? {
            Some(reason) => Some(reason),
            None if fenced => Some(RejectionReason::TeardownDraining),
            None if draining => Some(RejectionReason::Draining),
            None if !hosted_disk_fits(&tx, attempt, &limits)? => Some(RejectionReason::Capacity),
            None if sandbox_type
                .as_ref()
                .is_some_and(|_| limits.max_per_node == 0) =>
            {
                Some(RejectionReason::Capacity)
            }
            None if let Some(sandbox_type) = &sandbox_type
                && hosted_type_count(
                    &tx,
                    &self.account_id,
                    &reservation.sandbox.node_id,
                    sandbox_type,
                )? >= limits.max_per_node =>
            {
                Some(RejectionReason::Capacity)
            }
            None => match reserve(
                &tx,
                &self.account_id,
                &mut AdmissionCounts {
                    leased: true,
                    ..AdmissionCounts::default()
                },
                reservation,
                None,
                if sandbox_type.is_some() {
                    u32::MAX
                } else {
                    limits.max_per_node
                },
                limits.max_sandboxes,
                now_ms,
            ) {
                Ok(Reservation::New) => None,
                Err(StoreError::Capacity(_)) => Some(RejectionReason::Capacity),
                Err(StoreError::TeardownFence(_)) => Some(RejectionReason::TeardownDraining),
                Err(StoreError::HostedDraining) => Some(RejectionReason::Draining),
                Err(error) => return Err(error),
                Ok(Reservation::Existing(_)) => {
                    unreachable!("hosted attempts use a separate key space")
                }
            },
        };
        let launch = reason.is_none();
        if let Some(placement) = &placement {
            if launch {
                hosted_placement::save_order(&tx, &self.account_id, placement, attempt)?;
            } else {
                tx.execute_batch("ROLLBACK TO placement_predecessor")?;
            }
            tx.execute_batch("RELEASE placement_predecessor")?;
        }
        if placement.is_some() && matches!(reason, Some(RejectionReason::Capacity)) {
            return Ok(HostedAdmission::Outcome(rejected(
                attempt,
                RejectionReason::Capacity,
            )));
        }
        let outcome = match reason {
            Some(reason) => rejected(attempt, reason),
            None => CreateOutcome::Pending {
                attempt: attempt.clone(),
            },
        };
        tx.execute(
            "INSERT INTO hosted_attempts
             (account_id, host_id, attempt_key, operation_id, fingerprint, runtime_account_id, sandbox_id, disk_mib, outcome)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![attempt.account_id, attempt.host_id, attempt.attempt_key, attempt.operation_id,
                fingerprint, self.account_id, launch.then_some(reservation.sandbox.id),
                if launch { limits.disk_mib } else { 0 }, serde_json::to_string(&outcome)?],
        )?;
        if launch
            && let Some(sandbox_type) = &sandbox_type
            && let Some((snapshot_id, source_revision)) = sandbox_type.restore_from
        {
            tx.execute(
                "INSERT INTO hosted_type_restores
                    (account_id, sandbox_id, snapshot_id, type_id, source_revision, target_revision)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    self.account_id,
                    reservation.sandbox.id,
                    snapshot_id,
                    sandbox_type.type_id,
                    source_revision,
                    sandbox_type.revision
                ],
            )?;
        }
        if launch
            && let Some(sandbox_type) = sandbox_type.filter(|sandbox_type| sandbox_type.versioned)
        {
            tx.execute(
                "INSERT INTO hosted_sandbox_types (account_id, sandbox_id, type_id, revision)
                 VALUES (?1, ?2, ?3, ?4)",
                params![
                    self.account_id,
                    reservation.sandbox.id,
                    sandbox_type.type_id,
                    sandbox_type.revision
                ],
            )?;
        }
        tx.commit()?;
        Ok(if launch {
            HostedAdmission::Launch
        } else {
            HostedAdmission::Outcome(outcome)
        })
    }

    pub fn publish_hosted(
        &mut self,
        attempt: &Attempt,
        record: &HostedRecord,
    ) -> Result<CreateOutcome, StoreError> {
        self.publish_hosted_result(attempt, record, None)
    }

    pub fn publish_stopped_placement(
        &mut self,
        attempt: &Attempt,
        record: &HostedRecord,
        reason: &str,
    ) -> Result<CreateOutcome, StoreError> {
        self.publish_hosted_result(attempt, record, Some(reason))
    }

    fn publish_hosted_result(
        &mut self,
        attempt: &Attempt,
        record: &HostedRecord,
        stopped: Option<&str>,
    ) -> Result<CreateOutcome, StoreError> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let id = record.sandbox.target.sandbox_id;
        if tx.execute(
            "UPDATE sandboxes SET ready = 1, dead = ?3 WHERE account_id = ?1 AND id = ?2 AND ready = 0",
            params![self.account_id, id, stopped.is_some()],
        )? != 1
        {
            return Err(StoreError::SandboxMissing(id));
        }
        tx.execute(
            "INSERT INTO hosted_sandboxes
             (account_id, host_id, sandbox_id, runtime_account_id, expires_at_ms, summary, grant, boot_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                attempt.account_id,
                attempt.host_id,
                id,
                self.account_id,
                i64::try_from(record.expires_at_ms).map_err(|_| StoreError::Timestamp)?,
                serde_json::to_string(&record.sandbox)?,
                record
                    .grant
                    .as_ref()
                    .map(serde_json::to_string)
                    .transpose()?,
                record.boot_id,
            ],
        )?;
        let outcome = match stopped {
            Some(reason) => CreateOutcome::Failed {
                attempt: attempt.clone(),
                reason: reason.into(),
                message: None,
                released_at: None,
            },
            None => CreateOutcome::Ready {
                attempt: attempt.clone(),
                sandbox: Box::new(record.sandbox.clone()),
            },
        };
        if tx.execute(
            "UPDATE hosted_attempts SET outcome = ?3 WHERE runtime_account_id = ?1 AND sandbox_id = ?2",
            params![self.account_id, id, serde_json::to_string(&outcome)?],
        )? != 1 {
            return Err(StoreError::SandboxMissing(id));
        }
        tx.commit()?;
        Ok(outcome)
    }

    /// Complete a failed create only after the node has fenced and released it.
    pub fn fail_hosted(
        &mut self,
        id: Uuid,
        reason: &str,
        released_at: String,
    ) -> Result<Option<CreateOutcome>, StoreError> {
        self.finish_pending_hosted(id, |attempt| CreateOutcome::Failed {
            attempt,
            reason: reason.into(),
            message: None,
            released_at: Some(released_at),
        })
    }

    pub fn reject_pending_hosted(
        &mut self,
        id: Uuid,
        reason: RejectionReason,
    ) -> Result<Option<CreateOutcome>, StoreError> {
        self.finish_pending_hosted(id, |attempt| rejected(&attempt, reason))
    }

    /// Forgets a create that the node refused before it did anything.
    pub fn withdraw_pending_hosted(&mut self, id: Uuid) -> Result<bool, StoreError> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if tx.execute(
            "DELETE FROM hosted_attempts WHERE runtime_account_id = ?1 AND sandbox_id = ?2
               AND json_extract(outcome, '$.state') = 'pending'",
            params![self.account_id, id],
        )? != 1
        {
            return Ok(false);
        }
        if tx.execute(
            "DELETE FROM sandboxes WHERE account_id = ?1 AND id = ?2 AND ready = 0",
            params![self.account_id, id],
        )? != 1
        {
            return Err(StoreError::SandboxMissing(id));
        }
        tx.commit()?;
        Ok(true)
    }

    fn finish_pending_hosted(
        &mut self,
        id: Uuid,
        outcome: impl FnOnce(Attempt) -> CreateOutcome,
    ) -> Result<Option<CreateOutcome>, StoreError> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let attempt = tx
            .query_row(
                "SELECT account_id, host_id, operation_id, attempt_key FROM hosted_attempts
             WHERE runtime_account_id = ?1 AND sandbox_id = ?2",
                params![self.account_id, id],
                |row| {
                    Ok(Attempt {
                        account_id: row.get(0)?,
                        host_id: row.get(1)?,
                        operation_id: row.get(2)?,
                        attempt_key: row.get(3)?,
                    })
                },
            )
            .optional()?;
        let Some(attempt) = attempt else {
            return Ok(None);
        };
        let outcome = outcome(attempt);
        if tx.execute(
            "UPDATE hosted_attempts SET sandbox_id = NULL, outcome = ?3
             WHERE runtime_account_id = ?1 AND sandbox_id = ?2
               AND json_extract(outcome, '$.state') = 'pending'",
            params![self.account_id, id, serde_json::to_string(&outcome)?],
        )? != 1
        {
            return Ok(None);
        }
        if tx.execute(
            "DELETE FROM sandboxes WHERE account_id = ?1 AND id = ?2 AND ready = 0",
            params![self.account_id, id],
        )? != 1
        {
            return Err(StoreError::SandboxMissing(id));
        }
        // A start from a backup can have protected it from the cleanup of the storage.
        // Nothing of this generation is left, so the mark of its end lifts that.
        let CreateOutcome::Failed { attempt, .. } = &outcome else {
            tx.commit()?;
            return Ok(Some(outcome));
        };
        tx.execute(
            "INSERT OR IGNORE INTO backup_retirements
             (runtime_account_id, account_id, sandbox_id, generation, expiry_ms)
             SELECT runtime_account_id, account_id, sandbox_id, generation,
                    CAST(unixepoch('subsec') * 1000 AS INTEGER)
             FROM hosted_placement_orders
             WHERE runtime_account_id=?1 AND sandbox_id=?2 AND account_id=?3 AND host_id=?4
               AND attempt_key=?5 AND json_extract(started_from, '$.kind')='snapshot'",
            params![
                self.account_id,
                id,
                attempt.account_id,
                attempt.host_id,
                attempt.attempt_key
            ],
        )?;
        tx.commit()?;
        Ok(Some(outcome))
    }

    pub fn hosted_record(&self, target: &Target) -> Result<Option<HostedRecord>, StoreError> {
        self.hosted_record_with_cutoff(target, false)
    }

    /// Read the acknowledged and staged cutoffs in the same SQLite snapshot.
    pub fn hosted_record_for_access(
        &self,
        target: &Target,
    ) -> Result<Option<HostedRecord>, StoreError> {
        self.hosted_record_with_cutoff(target, true)
    }

    fn hosted_record_with_cutoff(
        &self,
        target: &Target,
        fence_pending: bool,
    ) -> Result<Option<HostedRecord>, StoreError> {
        let record = self
            .db
            .query_row(
                "SELECT h.summary, h.grant, COALESCE(
                    MIN(h.expires_at_ms, json_extract(l.change, '$.expires_at_ms')),
                    h.expires_at_ms
                 ), h.boot_id FROM hosted_sandboxes AS h
             JOIN sandboxes AS s ON s.account_id = h.runtime_account_id AND s.id = h.sandbox_id
             LEFT JOIN hosted_lease_changes AS l ON ?5
               AND l.account_id = h.account_id AND l.host_id = h.host_id
               AND l.runtime_account_id = h.runtime_account_id AND l.sandbox_id = h.sandbox_id
             WHERE h.account_id = ?1 AND h.host_id = ?2 AND h.sandbox_id = ?3
               AND h.runtime_account_id = ?4 AND json_type(s.labels, '$.\"ppr.ignore\"') IS NULL",
                params![
                    target.account_id,
                    target.host_id,
                    target.sandbox_id,
                    self.account_id,
                    fence_pending
                ],
                hosted_record_row,
            )
            .optional()?;
        Ok(record.filter(|record| record.sandbox.target == *target))
    }

    pub fn hosted_capacity_usage(
        &self,
        account: &str,
        host: &str,
        node: &str,
        profile: &str,
    ) -> Result<HostedCapacityUsage, StoreError> {
        let tx = self.db.unchecked_transaction()?;
        let active = tx
            .prepare_cached(ACTIVE_COUNT_SQL)?
            .query_row([], |row| row.get(0))?;
        let profile_active = tx
            .prepare_cached(ACTIVE_PROFILE_COUNT_SQL)?
            .query_row(params![self.account_id, node, profile], |row| row.get(0))?;
        let disk = hosted_disk_reserved(&tx, account, host)?;
        let now_ms: i64 = tx.query_row(
            "SELECT CAST(unixepoch('subsec') * 1000 AS INTEGER)",
            [],
            |row| row.get(0),
        )?;
        let (draining, fenced) = hosted_admission_status(&tx, account, host, now_ms)?;
        Ok(HostedCapacityUsage {
            active,
            profile_active,
            disk_mib: disk,
            admitting: !draining && !fenced,
        })
    }

    pub fn hosted_ids(
        &self,
        account: &str,
        host: &str,
        after: Uuid,
        limit: u32,
    ) -> Result<Vec<Uuid>, StoreError> {
        Ok(self.db.prepare_cached(
            "SELECT h.sandbox_id FROM hosted_sandboxes AS h
             JOIN sandboxes AS s ON s.account_id = h.runtime_account_id AND s.id = h.sandbox_id
             WHERE h.account_id = ?1 AND h.host_id = ?2 AND h.sandbox_id > ?3
               AND h.runtime_account_id = ?4 AND s.deleted = 0 AND json_type(s.labels, '$.\"ppr.ignore\"') IS NULL
             ORDER BY h.sandbox_id LIMIT ?5",
        )?.query_map(params![account, host, after, self.account_id, limit], |row| row.get(0))?
            .collect::<Result<_, _>>()?)
    }

    pub fn due_hosted(&self, now: u64) -> Result<Vec<Target>, StoreError> {
        Ok(self.db.prepare_cached(
            r#"SELECT json_extract(h.summary, '$.target')
             FROM hosted_sandboxes AS h
             JOIN sandboxes AS s ON s.account_id = h.runtime_account_id AND s.id = h.sandbox_id
             WHERE h.runtime_account_id = ?1 AND s.deleted = 0 AND json_type(s.labels, '$."ppr.ignore"') IS NULL
               AND (json_extract(h.summary, '$.state') = 'running' OR expiry_pending = 1)
               AND h.expires_at_ms <= ?2"#,
        )?.query_map(params![self.account_id, i64::try_from(now).map_err(|_| StoreError::Timestamp)?], |row| deserialize_column(row, 0))?
            .collect::<Result<_, _>>()?)
    }

    pub fn finish_hosted_expiry(&mut self, id: Uuid) -> Result<(), StoreError> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE hosted_sandboxes SET expiry_pending = 0,
                 summary = CASE WHEN json_extract(summary, '$.state') = 'running' THEN json_set(summary,
                     '$.state', 'expired', '$.revision', json_extract(summary, '$.revision') + 1) ELSE summary END
             WHERE runtime_account_id = ?1 AND sandbox_id = ?2",
            params![self.account_id, id],
        )?;
        tx.execute(
            "UPDATE sandboxes SET dead = 1 WHERE account_id = ?1 AND id = ?2 AND deleted = 0",
            params![self.account_id, id],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn stage_hosted_lease(&self, change: &HostedLeaseChange) -> Result<(), StoreError> {
        let target = &change.sandbox.target;
        self.db.execute(
            "INSERT INTO hosted_lease_changes (account_id, host_id, sandbox_id, runtime_account_id, change)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![target.account_id, target.host_id, target.sandbox_id, self.account_id, serde_json::to_string(change)?],
        )?;
        Ok(())
    }

    pub fn pending_hosted_lease(&self, id: Uuid) -> Result<Option<HostedLeaseChange>, StoreError> {
        Ok(self.db.prepare_cached(
            "SELECT change FROM hosted_lease_changes WHERE runtime_account_id = ?1 AND sandbox_id = ?2",
        )?.query_row(params![self.account_id, id], |row| deserialize_column(row, 0)).optional()?)
    }

    pub fn pending_hosted_leases(&self) -> Result<Vec<Uuid>, StoreError> {
        Ok(self
            .db
            .prepare_cached(
                "SELECT sandbox_id FROM hosted_lease_changes WHERE runtime_account_id = ?1",
            )?
            .query_map(params![self.account_id], |row| row.get(0))?
            .collect::<Result<_, _>>()?)
    }

    pub fn hosted_receipt<T: DeserializeOwned>(
        &self,
        mutation: HostedMutation<'_>,
    ) -> Result<HostedReceipt<T>, StoreError> {
        let row = self.db.query_row(
            "SELECT fingerprint, outcome FROM hosted_mutations
             WHERE account_id = ?1 AND host_id = ?2 AND purpose = ?3 AND resource_id = ?4 AND mutation_id = ?5",
            mutation.values(), |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Option<String>>(1)?)),
        ).optional()?;
        Ok(match row {
            None => HostedReceipt::Missing,
            Some((saved, _)) if saved != mutation.fingerprint => HostedReceipt::Conflict,
            Some((_, None)) => HostedReceipt::InProgress,
            Some((_, Some(outcome))) => HostedReceipt::Complete(serde_json::from_str(&outcome)?),
        })
    }

    pub fn save_hosted_patch(
        &mut self,
        mutation: HostedMutation<'_>,
        outcome: &impl Serialize,
        record: Option<&HostedRecord>,
    ) -> Result<(), StoreError> {
        self.save_hosted_patch_result(mutation, outcome, record, None)
    }

    pub fn finish_hosted_lease(
        &mut self,
        id: Uuid,
        mutation: HostedMutation<'_>,
        outcome: &impl Serialize,
        record: Option<&HostedRecord>,
    ) -> Result<(), StoreError> {
        self.save_hosted_patch_result(mutation, outcome, record, Some(id))
    }

    fn save_hosted_patch_result(
        &mut self,
        mutation: HostedMutation<'_>,
        outcome: &impl Serialize,
        record: Option<&HostedRecord>,
        lease: Option<Uuid>,
    ) -> Result<(), StoreError> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(record) = record {
            let id = record.sandbox.target.sandbox_id;
            tx.execute(
                "UPDATE sandboxes SET labels = ?3 WHERE account_id = ?1 AND id = ?2",
                params![
                    self.account_id,
                    id,
                    serde_json::to_string(&record.sandbox.metadata)?
                ],
            )?;
            tx.execute(
                "UPDATE hosted_sandboxes SET summary = ?4, expires_at_ms = ?5, grant = ?6
                 WHERE account_id = ?1 AND host_id = ?2 AND sandbox_id = ?3",
                params![
                    mutation.account_id,
                    mutation.host_id,
                    id,
                    serde_json::to_string(&record.sandbox)?,
                    i64::try_from(record.expires_at_ms).map_err(|_| StoreError::Timestamp)?,
                    record
                        .grant
                        .as_ref()
                        .map(serde_json::to_string)
                        .transpose()?
                ],
            )?;
        }
        save_receipt(&tx, mutation, Some(serde_json::to_string(outcome)?))?;
        if let Some(id) = lease {
            tx.execute("DELETE FROM hosted_lease_changes WHERE runtime_account_id = ?1 AND sandbox_id = ?2",
                params![self.account_id, id])?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn begin_hosted_delete(&self, mutation: HostedMutation<'_>) -> Result<bool, StoreError> {
        Ok(self.db.execute(
            "INSERT INTO hosted_mutations (account_id, host_id, purpose, resource_id, mutation_id, fingerprint)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT DO NOTHING",
            params![mutation.account_id, mutation.host_id, mutation.purpose, mutation.resource,
                mutation.id, mutation.fingerprint],
        )? == 1)
    }

    pub fn finish_placement_delete(
        &mut self,
        mutation: HostedMutation<'_>,
        outcome: &pp_api::hosted::DeleteOutcome,
    ) -> Result<(), StoreError> {
        let pp_api::hosted::DeleteOutcome::Absent { target, .. } = outcome else {
            return Err(StoreError::PlacementConflict);
        };
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT OR IGNORE INTO backup_retirements
             (runtime_account_id, account_id, sandbox_id, generation, expiry_ms)
             VALUES (?1,?2,?3,?4,0)",
            params![
                self.account_id,
                target.account_id,
                target.sandbox_id,
                target.generation as i64
            ],
        )?;
        save_receipt(&tx, mutation, Some(serde_json::to_string(outcome)?))?;
        tx.commit()?;
        Ok(())
    }

    pub fn finish_hosted_delete(
        &mut self,
        id: Uuid,
        mutation: HostedMutation<'_>,
        outcome: &impl Serialize,
    ) -> Result<(), StoreError> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE sandboxes SET deleted = 1 WHERE account_id = ?1 AND id = ?2 AND ready = 1",
            params![self.account_id, id],
        )?;
        forget_disk_in_storage(&tx, id)?;
        tx.execute(
            "DELETE FROM hosted_mutations WHERE account_id=?1 AND host_id=?2 AND purpose IN ('disk-release','disk-backup-confirmed','disk-backup-final','disk-backup-undecided') AND resource_id=?3",
            params![mutation.account_id, mutation.host_id, id.to_string()],
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO backup_retirements
             (runtime_account_id, account_id, sandbox_id, generation, expiry_ms)
             SELECT runtime_account_id, account_id, sandbox_id,
                    json_extract(summary, '$.target.generation'), 0
             FROM hosted_sandboxes
             WHERE runtime_account_id=?1 AND account_id=?2 AND host_id=?3 AND sandbox_id=?4
               AND json_extract(summary, '$.state')='deleted'",
            params![self.account_id, mutation.account_id, mutation.host_id, id],
        )?;
        save_receipt(&tx, mutation, Some(serde_json::to_string(outcome)?))?;
        tx.commit()?;
        Ok(())
    }

    pub fn due_backup_retirements(&self, now_ms: u64) -> Result<Vec<BackupRetirement>, StoreError> {
        let now_ms = i64::try_from(now_ms).map_err(|_| StoreError::Timestamp)?;
        Ok(self
            .db
            .prepare_cached(
                "SELECT id, account_id, sandbox_id, generation, expiry_ms FROM backup_retirements
             WHERE runtime_account_id=?1 AND next_attempt_ms<=?2
             ORDER BY next_attempt_ms, id LIMIT 8",
            )?
            .query_map(params![self.account_id, now_ms], |row| {
                let expiry = row.get::<_, i64>(4)? as u64;
                Ok(BackupRetirement {
                    id: row.get(0)?,
                    account_id: row.get(1)?,
                    sandbox_id: row.get(2)?,
                    generation: row.get::<_, i64>(3)? as u64,
                    expired_at_ms: (expiry != 0).then_some(expiry),
                })
            })?
            .collect::<Result<_, _>>()?)
    }

    pub fn acknowledge_backup_retirement(&self, id: i64) -> Result<(), StoreError> {
        self.db.execute(
            "DELETE FROM backup_retirements WHERE runtime_account_id=?1 AND id=?2",
            params![self.account_id, id],
        )?;
        Ok(())
    }

    pub fn defer_backup_retirement(&self, id: i64, now_ms: u64) -> Result<(), StoreError> {
        let now_ms = i64::try_from(now_ms).map_err(|_| StoreError::Timestamp)?;
        self.db.execute(
            "UPDATE backup_retirements SET next_attempt_ms=?3 + MIN(300000, 5000 << MIN(attempts, 6)),
                    attempts=MIN(attempts + 1, 6)
             WHERE runtime_account_id=?1 AND id=?2",
            params![self.account_id, id, now_ms],
        )?;
        Ok(())
    }

    pub fn hosted_target(&self, id: Uuid) -> Result<Option<Target>, StoreError> {
        Ok(self
            .db
            .query_row(
                "SELECT json_extract(summary,'$.target') FROM hosted_sandboxes
             WHERE runtime_account_id=?1 AND sandbox_id=?2",
                params![self.account_id, id],
                |row| deserialize_column(row, 0),
            )
            .optional()?)
    }

    // Keep capture state separate from the reservation and strict sandbox summary.
    pub fn hosted_disk(&self, target: &Target) -> Result<HostedDisk, StoreError> {
        let released: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM hosted_attempts a JOIN hosted_sandboxes h
               ON h.account_id=a.account_id AND h.host_id=a.host_id AND h.sandbox_id=a.sandbox_id
               AND h.runtime_account_id=a.runtime_account_id
             WHERE a.runtime_account_id=?1 AND a.account_id=?2 AND a.host_id=?3
               AND a.sandbox_id=?4 AND json_extract(h.summary,'$.target.generation')=?5 AND a.disk_mib=0)",
            params![self.account_id,target.account_id,target.host_id,target.sandbox_id,target.generation as i64],
            |row| row.get(0),
        )?;
        let disk: HostedDisk = self
            .db
            .query_row(
                "SELECT outcome FROM hosted_mutations WHERE account_id=?1 AND host_id=?2
             AND purpose='disk-release' AND resource_id=?3 AND mutation_id=?4",
                params![
                    target.account_id,
                    target.host_id,
                    target.sandbox_id.to_string(),
                    target.generation.to_string()
                ],
                |row| deserialize_column(row, 0),
            )
            .optional()?
            .unwrap_or_default();
        Ok(if released && disk != HostedDisk::Lost {
            HostedDisk::Released
        } else {
            disk
        })
    }

    pub fn set_hosted_disk(&self, target: &Target, disk: HostedDisk) -> Result<(), StoreError> {
        let mutation = HostedMutation {
            account_id: &target.account_id,
            host_id: &target.host_id,
            purpose: "disk-release",
            resource: &target.sandbox_id.to_string(),
            id: &target.generation.to_string(),
            fingerprint: b"",
        };
        if disk.is_released() {
            let tx = self.db.unchecked_transaction()?;
            let released = tx.execute(
                "UPDATE hosted_attempts AS a SET disk_mib=0
                 WHERE a.runtime_account_id=?1 AND a.account_id=?2 AND a.host_id=?3 AND a.sandbox_id=?4
                   AND a.disk_mib>0
                   AND EXISTS (SELECT 1 FROM hosted_sandboxes h WHERE h.runtime_account_id=a.runtime_account_id
                     AND h.account_id=a.account_id AND h.host_id=a.host_id AND h.sandbox_id=a.sandbox_id
                     AND json_extract(h.summary,'$.target.generation')=?5
                     AND json_extract(h.summary,'$.state') IN ('expired','stopped'))",
                params![self.account_id,target.account_id,target.host_id,target.sandbox_id,target.generation as i64],
            )?;
            if released != 0 {
                tx.execute(
                    "INSERT OR IGNORE INTO backup_retirements
                     (runtime_account_id, account_id, sandbox_id, generation, expiry_ms)
                     SELECT runtime_account_id, account_id, sandbox_id, ?5, expires_at_ms
                     FROM hosted_sandboxes
                     WHERE runtime_account_id=?1 AND account_id=?2 AND host_id=?3 AND sandbox_id=?4
                       AND json_extract(summary, '$.state')='expired' AND expires_at_ms>0",
                    params![
                        self.account_id,
                        target.account_id,
                        target.host_id,
                        target.sandbox_id,
                        target.generation as i64
                    ],
                )?;
                if disk == HostedDisk::Lost {
                    save_receipt(&tx, mutation, Some(serde_json::to_string(&disk)?))?;
                } else {
                    tx.execute(
                        "DELETE FROM hosted_mutations WHERE account_id=?1 AND host_id=?2 AND purpose IN ('disk-release','disk-backup-confirmed','disk-backup-final','disk-backup-undecided') AND resource_id=?3 AND mutation_id=?4",
                        params![mutation.account_id, mutation.host_id, mutation.resource, mutation.id],
                    )?;
                }
            }
            tx.commit()?;
            return Ok(());
        }
        save_receipt(&self.db, mutation, Some(serde_json::to_string(&disk)?))?;
        Ok(())
    }

    pub fn defer_hosted_backup_policy(&self, target: &Target) -> Result<(), StoreError> {
        save_receipt(
            &self.db,
            disk_backup_receipt(
                target,
                "disk-backup-undecided",
                &target.sandbox_id.to_string(),
                &target.generation.to_string(),
            ),
            Some("true".into()),
        )
    }

    pub fn hosted_backup_undecided(&self, target: &Target) -> Result<bool, StoreError> {
        Ok(matches!(
            self.hosted_receipt::<bool>(disk_backup_receipt(
                target,
                "disk-backup-undecided",
                &target.sandbox_id.to_string(),
                &target.generation.to_string(),
            ))?,
            HostedReceipt::Complete(true)
        ))
    }

    pub fn settle_hosted_backup_policy(
        &self,
        target: &Target,
        owed: bool,
    ) -> Result<(), StoreError> {
        if owed && !self.has_hosted_final_capture(target)? {
            self.set_hosted_final_capture(target, None)?;
        }
        // Keep the undecided marker until the owed receipt is durable.
        self.db.execute(
            "DELETE FROM hosted_mutations WHERE account_id=?1 AND host_id=?2
             AND purpose='disk-backup-undecided' AND resource_id=?3 AND mutation_id=?4",
            params![
                target.account_id,
                target.host_id,
                target.sandbox_id.to_string(),
                target.generation.to_string()
            ],
        )?;
        Ok(())
    }

    pub fn has_hosted_final_capture(&self, target: &Target) -> Result<bool, StoreError> {
        Ok(matches!(
            self.hosted_receipt::<bool>(disk_backup_receipt(
                target,
                "disk-backup-final",
                &target.sandbox_id.to_string(),
                &target.generation.to_string()
            ))?,
            HostedReceipt::Complete(true)
        ))
    }

    pub fn set_hosted_final_capture(
        &self,
        target: &Target,
        attempt: Option<Uuid>,
    ) -> Result<(), StoreError> {
        let tx = self.db.unchecked_transaction()?;
        self.set_hosted_disk(target, HostedDisk::Capture(attempt))?;
        save_receipt(
            &tx,
            disk_backup_receipt(
                target,
                "disk-backup-final",
                &target.sandbox_id.to_string(),
                &target.generation.to_string(),
            ),
            Some("true".into()),
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn confirm_hosted_disk_backup(&self, target: &Target, id: Uuid) -> Result<(), StoreError> {
        save_receipt(
            &self.db,
            disk_backup_receipt(
                target,
                "disk-backup-confirmed",
                &target.sandbox_id.to_string(),
                &target.generation.to_string(),
            ),
            Some(serde_json::to_string(&HostedDisk::Capture(Some(id)))?),
        )
    }

    pub fn hosted_disk_backup_confirmed(
        &self,
        target: &Target,
        disk: HostedDisk,
    ) -> Result<bool, StoreError> {
        Ok(matches!(
            self.hosted_receipt::<HostedDisk>(disk_backup_receipt(
                target, "disk-backup-confirmed", &target.sandbox_id.to_string(), &target.generation.to_string(),
            ))?,
            HostedReceipt::Complete(capture) if capture == disk
        ))
    }

    pub fn hosted_disks_to_release(
        &self,
        node: &str,
        after: Uuid,
        limit: u32,
        pending_capture_only: bool,
        include_legacy_captures: bool,
    ) -> Result<Vec<Target>, StoreError> {
        Ok(self.db.prepare_cached(
            r#"SELECT json_extract(h.summary, '$.target')
               FROM hosted_sandboxes h JOIN sandboxes s ON s.account_id=h.runtime_account_id AND s.id=h.sandbox_id
               JOIN hosted_attempts a ON a.runtime_account_id=s.account_id AND a.account_id=h.account_id
                 AND a.host_id=h.host_id AND a.sandbox_id=s.id
               WHERE h.runtime_account_id=?1 AND s.node_id=?2 AND s.ready=1 AND s.deleted=0
                 AND json_type(s.labels,'$."ppr.ignore"') IS NULL AND a.disk_mib>0
                 AND json_extract(h.summary,'$.state') IN ('running','stopped','expired') AND h.sandbox_id>?3
                 AND (NOT ?5 OR (json_extract(h.summary,'$.state') IN ('stopped','expired')
                   AND (EXISTS (SELECT 1 FROM hosted_mutations u
                     WHERE u.account_id=h.account_id AND u.host_id=h.host_id AND u.purpose='disk-backup-undecided'
                       AND u.resource_id=json_extract(h.summary,'$.target.sandbox_id')
                       AND u.mutation_id=CAST(json_extract(h.summary,'$.target.generation') AS TEXT))
                   OR EXISTS (SELECT 1 FROM hosted_mutations m
                     WHERE m.account_id=h.account_id AND m.host_id=h.host_id AND m.purpose='disk-release'
                       AND m.resource_id=json_extract(h.summary,'$.target.sandbox_id')
                       AND m.mutation_id=CAST(json_extract(h.summary,'$.target.generation') AS TEXT)
                       AND json_type(m.outcome,'$.Capture') IS NOT NULL
                       AND (?6 OR EXISTS (SELECT 1 FROM hosted_mutations f WHERE f.account_id=m.account_id
                         AND f.host_id=m.host_id AND f.purpose='disk-backup-final'
                         AND f.resource_id=m.resource_id AND f.mutation_id=m.mutation_id
                         AND f.outcome='true'))
                       AND NOT EXISTS (SELECT 1 FROM hosted_mutations c WHERE c.account_id=m.account_id
                         AND c.host_id=m.host_id AND c.purpose='disk-backup-confirmed'
                         AND c.resource_id=m.resource_id AND c.mutation_id=m.mutation_id
                         AND c.outcome=m.outcome)))))
               ORDER BY h.sandbox_id LIMIT ?4"#,
        )?.query_map(params![self.account_id,node,after,limit,pending_capture_only,include_legacy_captures], |row| deserialize_column(row, 0))?
            .collect::<Result<_,_>>()?)
    }

    pub fn save_hosted_drain(
        &mut self,
        mutation: HostedMutation<'_>,
        outcome: &impl Serialize,
        draining: bool,
    ) -> Result<(), StoreError> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE hosted_enrollment SET draining = ?3 WHERE account_id = ?1 AND host_id = ?2",
            params![mutation.account_id, mutation.host_id, draining],
        )?;
        save_receipt(&tx, mutation, Some(serde_json::to_string(outcome)?))?;
        tx.commit()?;
        Ok(())
    }
}

fn hosted_admission_status(
    db: &Connection,
    account: &str,
    host: &str,
    now_ms: i64,
) -> Result<(bool, bool), StoreError> {
    let draining: bool = db.query_row(
        "SELECT draining FROM hosted_enrollment WHERE account_id = ?1 AND host_id = ?2",
        params![account, host],
        |row| row.get(0),
    )?;
    let fenced: bool = db.query_row(
        "SELECT EXISTS(
                SELECT 1 FROM admission_control
                WHERE teardown_fence_token IS NOT NULL
                  AND (teardown_destroy_started = 1 OR teardown_fence_expires_at_ms > ?1)
             )",
        [now_ms],
        |row| row.get(0),
    )?;
    Ok((draining, fenced))
}

/// A row with this purpose says that only the backup storage has the disk of a sandbox.
/// An older version does not know it and counts the whole disk, which is always safe.
const IN_STORAGE: &str = "disk-in-storage";

impl Store {
    /// Without stopped sandboxes. Those never get their disk back.
    pub fn disks_in_storage(&self) -> Result<HashSet<Uuid>, StoreError> {
        Ok(self
            .db
            .prepare_cached(
                "SELECT a.sandbox_id FROM hosted_enrollment e
                 JOIN hosted_mutations m
                     ON m.account_id=e.account_id AND m.host_id=e.host_id AND m.purpose=?2
                 JOIN hosted_attempts a
                     ON a.runtime_account_id=?1 AND lower(hex(a.sandbox_id))=m.resource_id
                 JOIN sandboxes s ON s.account_id=a.runtime_account_id AND s.id=a.sandbox_id
                 WHERE s.deleted=0 AND s.dead=0",
            )?
            .query_map(params![self.account_id, IN_STORAGE], |row| row.get(0))?
            .collect::<Result<_, _>>()?)
    }

    pub fn disk_in_storage(&self, id: Uuid) -> Result<bool, StoreError> {
        Ok(disk_in_storage(&self.db, &self.account_id, id)?.is_some())
    }

    /// From now on the disk takes no room here.
    pub fn set_disk_in_storage(&self, id: Uuid) -> Result<(), StoreError> {
        self.db.execute(
            "INSERT OR IGNORE INTO hosted_mutations
                 (account_id, host_id, purpose, resource_id, mutation_id, fingerprint)
             SELECT a.account_id, a.host_id, ?3, lower(hex(a.sandbox_id)), '', x''
             FROM hosted_attempts a JOIN sandboxes s
                 ON s.account_id=a.runtime_account_id AND s.id=a.sandbox_id
             WHERE a.runtime_account_id=?1 AND a.sandbox_id=?2 AND s.deleted=0 AND s.dead=0",
            params![self.account_id, id, IN_STORAGE],
        )?;
        Ok(())
    }

    /// Counts the disk again before it comes back. Says `false` and changes nothing if
    /// that is more than `max_disk_mib`.
    pub fn take_disk_from_storage(
        &mut self,
        id: Uuid,
        max_disk_mib: u32,
    ) -> Result<bool, StoreError> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some((account, host, disk_mib)) = disk_in_storage(&tx, &self.account_id, id)? else {
            return Ok(true);
        };
        let reserved = hosted_disk_reserved(&tx, &account, &host)?;
        if reserved.saturating_add(u64::from(disk_mib)) > u64::from(max_disk_mib) {
            return Ok(false);
        }
        forget_disk_in_storage(&tx, id)?;
        tx.commit()?;
        Ok(true)
    }

    /// The disk is here, so it counts, whatever the limit says.
    pub fn count_disk_here(&self, id: Uuid) -> Result<(), StoreError> {
        forget_disk_in_storage(&self.db, id)
    }
}

fn disk_in_storage(
    db: &Connection,
    runtime_account: &str,
    id: Uuid,
) -> Result<Option<(String, String, u32)>, StoreError> {
    Ok(db
        .prepare_cached(
            "SELECT a.account_id, a.host_id, a.disk_mib
             FROM hosted_attempts a JOIN hosted_mutations m
                 ON m.account_id=a.account_id AND m.host_id=a.host_id AND m.purpose=?3
                     AND m.resource_id=lower(hex(a.sandbox_id))
             WHERE a.runtime_account_id=?1 AND a.sandbox_id=?2",
        )?
        .query_row(params![runtime_account, id, IN_STORAGE], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .optional()?)
}

pub(super) fn forget_disk_in_storage(db: &Connection, id: Uuid) -> Result<(), StoreError> {
    db.execute(
        "DELETE FROM hosted_mutations WHERE purpose=?1 AND resource_id=?2",
        params![IN_STORAGE, id.simple().to_string()],
    )?;
    Ok(())
}

// Each admitted disk can become retained. Reserve its full profile size through
// retirement and release it only once cleanup has been committed. While only the
// backup storage has it, it takes no room here.
fn hosted_disk_fits(
    db: &Connection,
    attempt: &Attempt,
    limits: &HostedLimits,
) -> Result<bool, StoreError> {
    let reserved = hosted_disk_reserved(db, &attempt.account_id, &attempt.host_id)?;
    Ok(reserved.saturating_add(u64::from(limits.disk_mib)) <= u64::from(limits.max_disk_mib))
}

fn hosted_disk_reserved(db: &Connection, account: &str, host: &str) -> Result<u64, StoreError> {
    Ok(db
        .prepare_cached(
            "SELECT coalesce(sum(a.disk_mib),0) FROM hosted_attempts a
         JOIN sandboxes s ON s.account_id=a.runtime_account_id AND s.id=a.sandbox_id
         WHERE a.account_id=?1 AND a.host_id=?2 AND s.deleted=0
           AND NOT EXISTS (SELECT 1 FROM hosted_mutations m
               WHERE m.account_id=a.account_id AND m.host_id=a.host_id AND m.purpose=?3
                 AND m.resource_id=lower(hex(a.sandbox_id)))",
        )?
        .query_row(params![account, host, IN_STORAGE], |row| {
            let value: i64 = row.get(0)?;
            u64::try_from(value).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(0, value))
        })?)
}

fn attempt_row(
    db: &Connection,
    attempt: &Attempt,
) -> Result<Option<(String, Vec<u8>, String)>, StoreError> {
    Ok(db
        .prepare_cached(
            "SELECT operation_id, fingerprint, outcome FROM hosted_attempts
         WHERE account_id = ?1 AND host_id = ?2 AND attempt_key = ?3",
        )?
        .query_row(
            params![attempt.account_id, attempt.host_id, attempt.attempt_key],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?)
}

fn rejected(attempt: &Attempt, reason: RejectionReason) -> CreateOutcome {
    CreateOutcome::Rejected {
        attempt: attempt.clone(),
        reason,
    }
}

fn hosted_record_row(row: &Row<'_>) -> rusqlite::Result<HostedRecord> {
    Ok(HostedRecord {
        sandbox: deserialize_column(row, 0)?,
        grant: row
            .get::<_, Option<String>>(1)?
            .map(|json| {
                serde_json::from_str(&json).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(1, Type::Text, Box::new(error))
                })
            })
            .transpose()?,
        expires_at_ms: row.get::<_, i64>(2)? as u64,
        boot_id: row.get(3)?,
    })
}

pub(super) fn deserialize_column<T: DeserializeOwned>(
    row: &Row<'_>,
    index: usize,
) -> rusqlite::Result<T> {
    serde_json::from_str(row.get_ref(index)?.as_str()?).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(index, Type::Text, Box::new(error))
    })
}

pub(super) fn disk_backup_receipt<'a>(
    target: &'a Target,
    purpose: &'static str,
    resource: &'a str,
    generation: &'a str,
) -> HostedMutation<'a> {
    // Store this separately from the capture receipt so older APIs can still read it.
    HostedMutation {
        account_id: &target.account_id,
        host_id: &target.host_id,
        purpose,
        resource,
        id: generation,
        fingerprint: b"",
    }
}

pub(super) fn save_receipt(
    db: &Connection,
    mutation: HostedMutation<'_>,
    outcome: Option<String>,
) -> Result<(), StoreError> {
    db.execute(
        "INSERT INTO hosted_mutations (account_id, host_id, purpose, resource_id, mutation_id, fingerprint, outcome)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT DO UPDATE SET outcome = excluded.outcome",
        params![mutation.account_id, mutation.host_id, mutation.purpose, mutation.resource, mutation.id,
            mutation.fingerprint, outcome],
    )?;
    Ok(())
}

fn hosted_type_count(
    db: &Connection,
    account: &str,
    node: &str,
    sandbox_type: &HostedTypeAdmission<'_>,
) -> Result<u32, StoreError> {
    let parked = if sandbox_type.parked.is_empty() {
        None
    } else {
        let ids: Vec<_> = sandbox_type
            .parked
            .iter()
            .map(|id| id.simple().to_string())
            .collect();
        Some(serde_json::to_string(&ids)?)
    };
    Ok(db
        .prepare_cached(
            "SELECT count(*) FROM sandboxes s
         LEFT JOIN hosted_sandbox_types t ON t.account_id = s.account_id AND t.sandbox_id = s.id
         WHERE s.account_id = ?1 AND s.node_id = ?2 AND s.deleted = 0 AND s.dead = 0
           AND (?5 IS NULL OR lower(hex(s.id)) NOT IN (SELECT value FROM json_each(?5)))
           AND (t.type_id = ?3 OR (?3 = 'agent' AND t.type_id IS NULL AND s.profile_id = 'agent'
               AND (?4 = 0 OR EXISTS (SELECT 1 FROM hosted_attempts a
                   WHERE a.runtime_account_id = s.account_id AND a.sandbox_id = s.id))))",
        )?
        .query_row(
            params![
                account,
                node,
                sandbox_type.type_id,
                sandbox_type.versioned,
                parked
            ],
            |row| row.get(0),
        )?)
}

#[cfg(test)]
mod generation_tests {
    use super::*;

    #[test]
    fn migrates_v9_hosted_records_with_their_generation_and_an_unknown_boot() {
        let db = Connection::open_in_memory().unwrap();
        for migration in [
            include_str!("../migrations/0001_initial.sql"),
            include_str!("../migrations/0002_admission.sql"),
            include_str!("../migrations/0003_sandbox_death.sql"),
            include_str!("../migrations/0004_create_publication.sql"),
            include_str!("../migrations/0005_create_reclaim.sql"),
            include_str!("../migrations/0006_hosted.sql"),
            include_str!("../migrations/0007_hosted_leases.sql"),
            include_str!("../migrations/0008_hosted_data.sql"),
            include_str!("../migrations/0009_teardown_fence.sql"),
        ] {
            db.execute_batch(migration).unwrap();
        }
        let id = Uuid::new_v4();
        let summary = serde_json::json!({
            "target": {"account_id": "account", "host_id": "host", "sandbox_id": id, "generation": 1},
            "profile_id": "agent", "profile_revision": "rev-1", "revision": 1,
            "state": "running", "metadata": {}, "data_origin": "https://host.example",
            "observed_at": "2026-12-27T00:00:00Z",
            "lease": {"ready_at": "2026-12-27T00:00:00Z", "expires_at": "2026-12-27T00:05:00Z",
                      "maximum_expires_at": "2026-12-27T00:10:00Z"},
        });
        db.execute_batch(
            "INSERT INTO hosted_enrollment (account_id, host_id, origin)
             VALUES ('account', 'host', 'https://host.example');
             INSERT INTO nodes VALUES ('local', 'node', '1');
             INSERT INTO templates VALUES ('local', 'agent', 'image', 'kernel');
             INSERT INTO profiles VALUES ('local', 'agent', 'agent', '{}');",
        )
        .unwrap();
        db.execute(
            "INSERT INTO sandboxes (account_id, id, profile_id, template_id, node_id, state, labels,
                                   created_at_ms, ready)
             VALUES ('local', ?1, 'agent', 'agent', 'node', 'running', '{}', 1, 1)",
            [id],
        ).unwrap();
        db.execute(
            "INSERT INTO hosted_sandboxes (account_id, host_id, sandbox_id, runtime_account_id,
                                          expires_at_ms, summary)
             VALUES ('account', 'host', ?1, 'local', 1, ?2)",
            params![id, summary.to_string()],
        )
        .unwrap();
        db.pragma_update(None, "user_version", 9).unwrap();
        let store = Store::initialize(db, "local", None).unwrap();
        let version: u32 = store
            .db
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        let target = store.hosted_target(id).unwrap().unwrap();
        assert_eq!(target.generation, 1);
        let record = store.hosted_record(&target).unwrap().unwrap();
        assert_eq!(record.sandbox.target, target);
        assert_eq!(record.boot_id, None);
    }
}
