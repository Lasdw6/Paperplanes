use super::*;
use pp_api::hosted::{
    Attempt, ContinuationGrant, CreateOutcome, RejectionReason, Sandbox as HostedSandbox, Target,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

pub enum HostedAdmission {
    Launch,
    DiskPressure(u64),
    Outcome(CreateOutcome),
}

pub struct HostedCapacityUsage {
    pub active: u32,
    pub profile_active: u32,
    pub disk_mib: u64,
    pub admitting: bool,
}

#[derive(Clone, Copy)]
pub struct HostedLimits {
    pub max_per_node: u32,
    pub max_sandboxes: u32,
    pub disk_mib: u32,
    pub max_disk_mib: u32,
    pub reclaim_finished: bool,
}
#[derive(Debug)]
pub struct HostedReclaimCandidate {
    pub id: Uuid,
    pub disk_mib: u64,
    pub backup_owed: bool,
}

#[derive(Debug)]
pub struct HostedTerminal {
    pub finished_state: String,
    pub finished_at_ms: Option<u64>,
    pub reclaimed_at_ms: Option<u64>,
    pub disk_mib: u64,
}

#[derive(Deserialize, Serialize)]
pub struct HostedLeaseChange {
    pub sandbox: HostedSandbox,
    pub expires_at_ms: u64,
    pub mutation_id: String,
    pub fingerprint: [u8; 32],
}

pub struct HostedRecord {
    pub sandbox: HostedSandbox,
    pub grant: Option<ContinuationGrant>,
    pub expires_at_ms: u64,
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
                let outcome = serde_json::from_str(&outcome)?;
                if let CreateOutcome::Ready { sandbox, .. } = &outcome
                    && self.hosted_record(&sandbox.target)?.is_none()
                {
                    return Ok(CreateOutcome::Unknown {
                        attempt: attempt.clone(),
                    });
                }
                Ok(outcome)
            }
            _ => Ok(CreateOutcome::Unknown {
                attempt: attempt.clone(),
            }),
        }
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
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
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
            if let CreateOutcome::Ready { sandbox, .. } = &outcome
                && self.hosted_record(&sandbox.target)?.is_none()
            {
                return Ok(HostedAdmission::Outcome(CreateOutcome::Unknown {
                    attempt: attempt.clone(),
                }));
            }
            return Ok(HostedAdmission::Outcome(outcome));
        }
        let now_ms: i64 = tx.query_row(
            "SELECT CAST(unixepoch('subsec') * 1000 AS INTEGER)",
            [],
            |row| row.get(0),
        )?;
        let (draining, fenced) =
            hosted_admission_status(&tx, &attempt.account_id, &attempt.host_id, now_ms)?;
        let now_ms = now_ms as u64;
        let disk_needed = hosted_disk_reserved(&tx, &attempt.account_id, &attempt.host_id)?
            .saturating_add(u64::from(limits.disk_mib))
            .saturating_sub(u64::from(limits.max_disk_mib));
        let reason = match rejection()? {
            Some(reason) => Some(reason),
            None if fenced => Some(RejectionReason::TeardownDraining),
            None if draining => Some(RejectionReason::Draining),
            None if disk_needed > 0
                && (!limits.reclaim_finished || limits.disk_mib > limits.max_disk_mib) =>
            {
                Some(RejectionReason::Capacity)
            }
            None => match reserve(
                &tx,
                &self.account_id,
                &mut AdmissionCounts::default(),
                reservation,
                None,
                limits.max_per_node,
                limits.max_sandboxes,
                now_ms,
            ) {
                Ok(Reservation::New) => None,
                Err(StoreError::Capacity(_)) => Some(RejectionReason::Capacity),
                Err(StoreError::TeardownFence(_)) => Some(RejectionReason::TeardownDraining),
                Err(error) => return Err(error),
                Ok(Reservation::Existing(_)) => {
                    unreachable!("hosted attempts use a separate key space")
                }
            },
        };
        let launch = reason.is_none();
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
        tx.commit()?;
        Ok(if launch && disk_needed > 0 {
            HostedAdmission::DiskPressure(disk_needed)
        } else if launch {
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
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let id = record.sandbox.target.sandbox_id;
        if tx.execute(
            "UPDATE sandboxes SET ready = 1 WHERE account_id = ?1 AND id = ?2 AND ready = 0",
            params![self.account_id, id],
        )? != 1
        {
            return Err(StoreError::SandboxMissing(id));
        }
        tx.execute(
            "INSERT INTO hosted_sandboxes
             (account_id, host_id, sandbox_id, runtime_account_id, expires_at_ms, summary, grant)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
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
                    .transpose()?
            ],
        )?;
        let outcome = CreateOutcome::Ready {
            attempt: attempt.clone(),
            sandbox: Box::new(record.sandbox.clone()),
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
        self.finish_failed_hosted(id, |attempt| CreateOutcome::Failed {
            attempt,
            reason: reason.into(),
            released_at: Some(released_at),
        })
    }

    pub fn refuse_hosted_capacity(
        &mut self,
        id: Uuid,
    ) -> Result<Option<CreateOutcome>, StoreError> {
        self.finish_failed_hosted(id, |attempt| rejected(&attempt, RejectionReason::Capacity))
    }

    fn finish_failed_hosted(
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
                 ) FROM hosted_sandboxes AS h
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
        include_terminal: bool,
    ) -> Result<Vec<Uuid>, StoreError> {
        Ok(self.db.prepare_cached(
            "SELECT h.sandbox_id FROM hosted_sandboxes AS h
             JOIN sandboxes AS s ON s.account_id = h.runtime_account_id AND s.id = h.sandbox_id
             WHERE h.account_id = ?1 AND h.host_id = ?2 AND h.sandbox_id > ?3
               AND h.runtime_account_id = ?4 AND (s.deleted = 0 OR (?6 AND h.reclaimed_at_ms IS NOT NULL))
               AND json_type(s.labels, '$.\"ppr.ignore\"') IS NULL
             ORDER BY h.sandbox_id LIMIT ?5",
        )?.query_map(params![account, host, after, self.account_id, limit, include_terminal], |row| row.get(0))?
            .collect::<Result<_, _>>()?)
    }

    pub fn due_hosted(&self, now: u64) -> Result<Vec<Target>, StoreError> {
        Ok(self.db.prepare_cached(
            "SELECT h.account_id, h.host_id, h.sandbox_id, json_extract(h.summary, '$.target.generation')
             FROM hosted_sandboxes AS h
             JOIN sandboxes AS s ON s.account_id = h.runtime_account_id AND s.id = h.sandbox_id
             WHERE h.runtime_account_id = ?1 AND s.deleted = 0 AND json_type(s.labels, '$.\"ppr.ignore\"') IS NULL
               AND (json_extract(h.summary, '$.state') = 'running' OR expiry_pending = 1)
               AND h.expires_at_ms <= ?2",
        )?.query_map(params![self.account_id, i64::try_from(now).map_err(|_| StoreError::Timestamp)?], |row| Ok(Target {
            account_id: row.get(0)?, host_id: row.get(1)?, sandbox_id: row.get(2)?, generation: u64::from(row.get::<_, u32>(3)?),
        }))?.collect::<Result<_, _>>()?)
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
        self.begin_hosted_delete_for(mutation, None)
    }

    pub fn begin_hosted_delete_for(
        &self,
        mutation: HostedMutation<'_>,
        id: Option<Uuid>,
    ) -> Result<bool, StoreError> {
        Ok(self.db.execute(
            "INSERT INTO hosted_mutations (account_id, host_id, purpose, resource_id, mutation_id, fingerprint, sandbox_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) ON CONFLICT DO NOTHING",
            params![mutation.account_id, mutation.host_id, mutation.purpose, mutation.resource,
                mutation.id, mutation.fingerprint, id],
        )? == 1)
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
        tx.execute(
            "UPDATE hosted_sandboxes SET stop_backup_owed = 0 WHERE runtime_account_id = ?1 AND sandbox_id = ?2",
            params![self.account_id, id],
        )?;
        save_receipt(&tx, mutation, Some(serde_json::to_string(outcome)?))?;
        tx.commit()?;
        Ok(())
    }

    pub fn require_hosted_stop_backup(&self, id: Uuid) -> Result<(), StoreError> {
        self.db.execute(
            "UPDATE hosted_sandboxes SET stop_backup_owed = 1 WHERE runtime_account_id = ?1 AND sandbox_id = ?2",
            params![self.account_id, id],
        )?;
        Ok(())
    }

    pub fn acknowledge_hosted_stop_backup(&self, id: Uuid) -> Result<(), StoreError> {
        self.db.execute(
            "UPDATE hosted_sandboxes SET stop_backup_owed = 0 WHERE runtime_account_id = ?1 AND sandbox_id = ?2",
            params![self.account_id, id],
        )?;
        Ok(())
    }

    pub fn hosted_stop_capture(&self, id: Uuid) -> Result<Option<Uuid>, StoreError> {
        Ok(self.db.query_row(
            "SELECT stop_capture_id FROM hosted_sandboxes WHERE runtime_account_id = ?1 AND sandbox_id = ?2",
            params![self.account_id, id], |row| row.get(0),
        ).optional()?.flatten())
    }

    pub fn record_hosted_stop_capture(&self, id: Uuid, capture: Uuid) -> Result<(), StoreError> {
        self.db.execute(
            "UPDATE hosted_sandboxes SET stop_capture_id = ?3 WHERE runtime_account_id = ?1 AND sandbox_id = ?2",
            params![self.account_id, id, capture],
        )?;
        Ok(())
    }

    pub fn hosted_reclaim_candidates(
        &self,
        account: &str,
        host: &str,
        node: &str,
    ) -> Result<Vec<HostedReclaimCandidate>, StoreError> {
        self.hosted_reclaim_candidates_for(account, host, node, None)
    }

    fn hosted_reclaim_candidates_for(
        &self,
        account: &str,
        host: &str,
        node: &str,
        id: Option<Uuid>,
    ) -> Result<Vec<HostedReclaimCandidate>, StoreError> {
        Ok(self.db.prepare_cached(
            "SELECT h.sandbox_id, a.disk_mib, h.stop_backup_owed FROM hosted_sandboxes h
             JOIN sandboxes s ON s.account_id = h.runtime_account_id AND s.id = h.sandbox_id
             JOIN hosted_attempts a ON a.account_id = h.account_id AND a.host_id = h.host_id
                AND a.sandbox_id = h.sandbox_id
             WHERE h.account_id = ?1 AND h.host_id = ?2 AND h.runtime_account_id = ?3
               AND s.node_id = ?4 AND (?5 IS NULL OR h.sandbox_id = ?5)
               AND s.ready = 1 AND s.dead = 1 AND s.deleted = 0 AND h.expiry_pending = 0
               AND json_extract(h.summary, '$.state') IN ('expired', 'stopped')
               AND json_type(s.labels, '$.\"ppr.ignore\"') IS NULL
               AND NOT EXISTS (SELECT 1 FROM hosted_lease_changes l WHERE l.sandbox_id = h.sandbox_id)
               AND NOT EXISTS (SELECT 1 FROM hosted_reclaims r WHERE r.sandbox_id = h.sandbox_id)
               AND NOT EXISTS (SELECT 1 FROM hosted_mutations m
                  WHERE m.account_id = h.account_id AND m.host_id = h.host_id AND m.outcome IS NULL
                    AND (m.sandbox_id = h.sandbox_id OR m.resource_id = json_extract(h.summary, '$.target.sandbox_id')
                         OR (m.purpose = 'delete' AND m.sandbox_id IS NULL)))
             ORDER BY coalesce(h.finished_at_ms, CASE WHEN json_extract(h.summary, '$.state') = 'expired'
                   THEN h.expires_at_ms ELSE s.created_at_ms END), h.sandbox_id",
        )?.query_map(params![account, host, self.account_id, node, id], |row| Ok(HostedReclaimCandidate {
            id: row.get(0)?,
            disk_mib: nonnegative_u64(row, 1)?,
            backup_owed: row.get(2)?,
        }))?.collect::<Result<_, _>>()?)
    }

    pub fn begin_hosted_reclaim(
        &mut self,
        account: &str,
        host: &str,
        node: &str,
        id: Uuid,
        create_id: Option<Uuid>,
    ) -> Result<bool, StoreError> {
        // The caller holds the sandbox lifecycle lock; the store writer guard
        // spans eligibility and the committed intent.
        if self
            .hosted_reclaim_candidates_for(account, host, node, Some(id))?
            .is_empty()
        {
            return Ok(false);
        }
        let now = self.db.query_row(
            "SELECT CAST(unixepoch('subsec') * 1000 AS INTEGER)",
            [],
            |row| row.get(0),
        )?;
        if hosted_admission_status(&self.db, account, host, now)? != (false, false) {
            return Ok(false);
        }
        Ok(self.db.execute(
            "INSERT INTO hosted_reclaims (sandbox_id, create_id) VALUES (?1, ?2)",
            params![id, create_id],
        )? == 1)
    }

    pub fn cancel_hosted_reclaim(&self, id: Uuid) -> Result<(), StoreError> {
        self.db
            .execute("DELETE FROM hosted_reclaims WHERE sandbox_id = ?1", [id])?;
        Ok(())
    }

    pub fn pending_hosted_reclaims(&self) -> Result<Vec<(Uuid, Option<Uuid>)>, StoreError> {
        Ok(self.db.prepare_cached(
            "SELECT r.sandbox_id, r.create_id FROM hosted_reclaims r JOIN hosted_sandboxes h USING (sandbox_id)
             JOIN sandboxes s ON s.id = h.sandbox_id AND s.account_id = h.runtime_account_id
             WHERE h.runtime_account_id = ?1 AND s.dead = 1
               AND json_type(s.labels, '$.\"ppr.ignore\"') IS NULL",
        )?.query_map([&self.account_id], |row| Ok((row.get(0)?, row.get(1)?)))?.collect::<Result<_, _>>()?)
    }

    pub fn finish_hosted_reclaim(&mut self, id: Uuid, now: u64) -> Result<(), StoreError> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if tx.execute("DELETE FROM hosted_reclaims WHERE sandbox_id = ?1", [id])? == 1 {
            tx.execute(
                "UPDATE hosted_sandboxes SET reclaimed_at_ms = ?3,
                   finished_state = coalesce(finished_state, json_extract(summary, '$.state')),
                   finished_at_ms = coalesce(finished_at_ms,
                     CASE WHEN json_extract(summary, '$.state') = 'expired' THEN expires_at_ms END)
                 WHERE runtime_account_id = ?1 AND sandbox_id = ?2",
                params![
                    self.account_id,
                    id,
                    i64::try_from(now).map_err(|_| StoreError::Timestamp)?
                ],
            )?;
            tx.execute(
                "UPDATE sandboxes SET deleted = 1 WHERE account_id = ?1 AND id = ?2 AND deleted = 0",
                params![self.account_id, id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn hosted_terminal(&self, target: &Target) -> Result<Option<HostedTerminal>, StoreError> {
        Ok(self
            .db
            .query_row(
                "SELECT h.finished_state, h.finished_at_ms, h.reclaimed_at_ms, a.disk_mib
             FROM hosted_sandboxes h JOIN hosted_attempts a USING (sandbox_id)
             WHERE h.account_id = ?1 AND h.host_id = ?2 AND h.sandbox_id = ?3
               AND h.runtime_account_id = ?4 AND h.finished_state IS NOT NULL",
                params![
                    target.account_id,
                    target.host_id,
                    target.sandbox_id,
                    self.account_id
                ],
                |row| {
                    Ok(HostedTerminal {
                        finished_state: row.get(0)?,
                        finished_at_ms: row.get::<_, Option<i64>>(1)?.map(|ms| ms as u64),
                        reclaimed_at_ms: row.get::<_, Option<i64>>(2)?.map(|ms| ms as u64),
                        disk_mib: nonnegative_u64(row, 3)?,
                    })
                },
            )
            .optional()?)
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

// Each admitted disk can become retained. Reserve its full profile size through
// retirement and release it only once cleanup has been committed.
fn nonnegative_u64(row: &Row<'_>, column: usize) -> rusqlite::Result<u64> {
    let value: i64 = row.get(column)?;
    u64::try_from(value).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(column, value))
}

fn hosted_disk_reserved(db: &Connection, account: &str, host: &str) -> Result<u64, StoreError> {
    Ok(db
        .prepare_cached(
            "SELECT coalesce(sum(a.disk_mib), 0) FROM hosted_attempts AS a
         JOIN sandboxes AS s ON s.account_id = a.runtime_account_id AND s.id = a.sandbox_id
         WHERE a.account_id = ?1 AND a.host_id = ?2 AND s.deleted = 0",
        )?
        .query_row(params![account, host], |row| nonnegative_u64(row, 0))?)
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
    })
}

fn deserialize_column<T: DeserializeOwned>(row: &Row<'_>, index: usize) -> rusqlite::Result<T> {
    serde_json::from_str(row.get_ref(index)?.as_str()?).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(index, Type::Text, Box::new(error))
    })
}

fn save_receipt(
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
