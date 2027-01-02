use super::*;
use pp_api::{
    hosted::{Attempt, Target},
    placement::{LastDisk, Origin, SnapshotFallback},
};

pub struct PlacementAdmission<'a> {
    pub target: &'a Target,
    /// Only same-host retained-disk orders may replace a local catalog row.
    pub retained_predecessor: Option<&'a Target>,
    pub revision_floor: u64,
    pub started_from: Origin,
    pub profile_id: &'a str,
    pub profile_revision: &'a str,
    /// What to publish if the start never gets an answer, but its disk is here.
    pub if_stopped: Option<&'a HostedRecord>,
    /// When the time of this order is over.
    pub order_ends_at_ms: u64,
}

/// Replays must use the same attempt key. A successor or a durable fence always wins,
/// including when an old attempt still has a receipt.
pub(super) fn check_order(
    db: &Connection,
    runtime_account: &str,
    placement: &PlacementAdmission<'_>,
    attempt: &Attempt,
) -> Result<(), StoreError> {
    let target = placement.target;
    let generation = i64::try_from(target.generation).map_err(|_| StoreError::PlacementConflict)?;
    let conflict: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM hosted_placement_orders
           WHERE runtime_account_id=?1 AND sandbox_id=?2
             AND (disposition='deleted' AND successor_host_id IS NULL AND copy_deleted=0
               OR generation>?3
               OR generation=?3 AND (disposition!='placed' OR attempt_key IS NOT ?4)))",
        params![
            runtime_account,
            target.sandbox_id,
            generation,
            attempt.attempt_key
        ],
        |row| row.get(0),
    )?;
    if conflict {
        return Err(StoreError::PlacementConflict);
    }
    Ok(())
}

/// Remove a stopped predecessor from admission accounting. The caller rolls back
/// the savepoint if admission fails, including profile or quota rejection.
pub(super) fn prepare_order(
    db: &Connection,
    runtime_account: &str,
    placement: &PlacementAdmission<'_>,
) -> Result<(), StoreError> {
    let id = placement.target.sandbox_id;
    let Some(previous) = placement.retained_predecessor else {
        let local: Option<bool> = db
            .query_row(
                "SELECT s.deleted=1 AND EXISTS(
                SELECT 1 FROM hosted_placement_orders p
                WHERE p.runtime_account_id=s.account_id AND p.sandbox_id=s.id
                    AND p.generation=json_extract(h.summary,'$.target.generation')
                    AND p.generation<?3 AND p.disposition='deleted'
                    AND (p.successor_host_id IS NOT NULL OR p.copy_deleted=1))
             FROM sandboxes s LEFT JOIN hosted_sandboxes h
             ON h.runtime_account_id=s.account_id AND h.sandbox_id=s.id
             WHERE s.account_id=?1 AND s.id=?2",
                params![runtime_account, id, placement.target.generation as i64],
                |row| row.get(0),
            )
            .optional()?;
        return match local {
            None => Ok(()),
            Some(true) => remove_local_copy(db, runtime_account, placement.target),
            Some(false) => Err(StoreError::PlacementConflict),
        };
    };

    let allowed: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM hosted_sandboxes h
         JOIN sandboxes s ON s.account_id=h.runtime_account_id AND s.id=h.sandbox_id
         JOIN hosted_attempts a ON a.runtime_account_id=s.account_id AND a.sandbox_id=s.id
         WHERE h.runtime_account_id=?1 AND h.sandbox_id=?2 AND h.account_id=?3 AND h.host_id=?4
           AND json_extract(h.summary,'$.target.generation')=?5
           AND json_extract(h.summary,'$.revision')<=?6
           AND json_extract(h.summary,'$.profile_id')=?7
           AND json_extract(h.summary,'$.profile_revision')=?8
           AND json_extract(h.summary,'$.state') IN ('running','stopped') AND h.expiry_pending=0
           AND s.dead=1 AND s.ready=1 AND s.deleted=0 AND s.reclaiming=0 AND a.disk_mib>0
           AND json_type(s.labels,'$.\"ppr.ignore\"') IS NULL
           AND NOT EXISTS(SELECT 1 FROM hosted_lease_changes l
               WHERE l.runtime_account_id=?1 AND l.sandbox_id=?2)
           AND NOT EXISTS(SELECT 1 FROM hosted_placement_orders p
               WHERE p.runtime_account_id=?1 AND p.sandbox_id=?2 AND p.generation=?5
                 AND (p.disposition='deleted' OR p.disposition='superseded' AND p.successor_host_id!=?4)))",
        params![
            runtime_account,
            id,
            previous.account_id,
            previous.host_id,
            previous.generation as i64,
            placement.revision_floor as i64,
            placement.profile_id,
            placement.profile_revision
        ],
        |row| row.get(0),
    )?;
    if !allowed {
        return Err(StoreError::PlacementConflict);
    }
    remove_local_copy(db, runtime_account, previous)
}

fn remove_local_copy(
    db: &Connection,
    runtime_account: &str,
    target: &Target,
) -> Result<(), StoreError> {
    let id = target.sandbox_id;
    // The disk of the next generation is here, and counts.
    super::hosted::forget_disk_in_storage(db, id)?;
    db.execute(
        "DELETE FROM hosted_challenges WHERE account_id=?1 AND host_id=?2 AND sandbox_id=?3",
        params![target.account_id, target.host_id, id],
    )?;
    db.execute(
        "UPDATE hosted_attempts SET sandbox_id=NULL WHERE runtime_account_id=?1 AND sandbox_id=?2",
        params![runtime_account, id],
    )?;
    db.execute(
        "DELETE FROM hosted_sandboxes WHERE runtime_account_id=?1 AND sandbox_id=?2",
        params![runtime_account, id],
    )?;
    db.execute(
        "DELETE FROM sandboxes WHERE account_id=?1 AND id=?2",
        params![runtime_account, id],
    )?;
    Ok(())
}

pub(super) fn save_order(
    db: &Connection,
    runtime_account: &str,
    placement: &PlacementAdmission<'_>,
    attempt: &Attempt,
) -> Result<(), StoreError> {
    let target = placement.target;
    let stopped = placement.if_stopped;
    db.execute(
        "INSERT INTO hosted_placement_orders
         (runtime_account_id, account_id, host_id, sandbox_id, generation, attempt_key, started_from,
          disposition, lease_expires_at_ms, boot_id, stopped_sandbox, start_grant,
          order_ends_at_ms)
         VALUES (?1,?2,?3,?4,?5,?6,?7,'placed',?8,?9,?10,?11,?12)",
        params![
            runtime_account,
            target.account_id,
            target.host_id,
            target.sandbox_id,
            target.generation as i64,
            attempt.attempt_key,
            serde_json::to_string(&placement.started_from)?,
            stopped
                .map(|record| i64::try_from(record.expires_at_ms))
                .transpose()
                .map_err(|_| StoreError::Timestamp)?,
            stopped.and_then(|record| record.boot_id),
            stopped
                .map(|record| serde_json::to_string(&record.sandbox))
                .transpose()?,
            stopped
                .and_then(|record| record.grant.as_ref())
                .map(serde_json::to_string)
                .transpose()?,
            i64::try_from(placement.order_ends_at_ms).map_err(|_| StoreError::Timestamp)?,
        ],
    )?;
    Ok(())
}

impl Store {
    pub fn verify_placement_target(&self, target: &Target) -> Result<(), StoreError> {
        let conflicts: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM hosted_placement_orders
              WHERE runtime_account_id=?1 AND sandbox_id=?2 AND generation=?3
                AND (copy_deleted=0 OR attempt_key IS NOT NULL OR successor_host_id IS NOT NULL)
                AND (account_id!=?4 OR host_id!=?5))",
            params![
                self.account_id,
                target.sandbox_id,
                target.generation as i64,
                target.account_id,
                target.host_id
            ],
            |row| row.get(0),
        )?;
        if conflicts
            || self
                .hosted_target(target.sandbox_id)?
                .is_some_and(|local| local.generation == target.generation && local != *target)
        {
            Err(StoreError::PlacementConflict)
        } else {
            Ok(())
        }
    }

    pub fn verify_placement_provenance(&self, proof: &SnapshotFallback) -> Result<(), StoreError> {
        for (target, origin) in std::iter::once((&proof.snapshot_release.target, None)).chain(
            proof
                .superseded
                .iter()
                .map(|item| (&item.target, Some(item.started_from))),
        ) {
            let saved = self
                .db
                .query_row(
                    "SELECT account_id,host_id,started_from FROM hosted_placement_orders
                 WHERE runtime_account_id=?1 AND sandbox_id=?2 AND generation=?3",
                    params![self.account_id, target.sandbox_id, target.generation as i64],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, Option<String>>(2)?,
                        ))
                    },
                )
                .optional()?;
            if let Some((account, host, started_from)) = saved {
                let recorded = started_from
                    .as_deref()
                    .map(serde_json::from_str::<Origin>)
                    .transpose()?;
                if account != target.account_id
                    || host != target.host_id
                    || matches!((origin, recorded), (Some(claimed), Some(actual)) if claimed != actual)
                {
                    return Err(StoreError::PlacementConflict);
                }
            }
        }
        Ok(())
    }

    pub fn pending_placement(&self, id: Uuid) -> Result<Option<Target>, StoreError> {
        Ok(self
            .db
            .query_row(
                "SELECT p.account_id,p.host_id,p.generation FROM hosted_placement_orders p
             JOIN hosted_attempts a ON a.account_id=p.account_id AND a.host_id=p.host_id
                AND a.attempt_key=p.attempt_key
             WHERE p.runtime_account_id=?1 AND p.sandbox_id=?2
               AND json_extract(a.outcome,'$.state')='pending'
             ORDER BY p.generation DESC LIMIT 1",
                params![self.account_id, id],
                |row| {
                    Ok(Target {
                        account_id: row.get(0)?,
                        host_id: row.get(1)?,
                        sandbox_id: id,
                        generation: row.get::<_, i64>(2)? as u64,
                    })
                },
            )
            .optional()?)
    }

    /// The same order came again, with its own time and signer.
    pub fn repeat_placement_order(
        &self,
        target: &Target,
        ends_at_ms: u64,
        signer: Option<&OrderSigner>,
    ) -> Result<(), StoreError> {
        self.db.execute(
            "UPDATE hosted_placement_orders SET order_ends_at_ms=?4, order_signer=?5
             WHERE runtime_account_id=?1 AND sandbox_id=?2 AND generation=?3",
            params![
                self.account_id,
                target.sandbox_id,
                i64::try_from(target.generation).map_err(|_| StoreError::PlacementConflict)?,
                i64::try_from(ends_at_ms).map_err(|_| StoreError::Timestamp)?,
                signer.map(serde_json::to_string).transpose()?,
            ],
        )?;
        Ok(())
    }

    /// A start without an answer whose lease is over, or whose last order ended before
    /// `ended_by_ms`. And what to publish if its disk is still here, and who signed it.
    pub fn unanswered_placement(
        &self,
        id: Uuid,
        now_ms: u64,
        ended_by_ms: u64,
    ) -> Result<Option<(Attempt, HostedRecord, Option<OrderSigner>)>, StoreError> {
        let now_ms = i64::try_from(now_ms).map_err(|_| StoreError::Timestamp)?;
        let ended_by_ms = i64::try_from(ended_by_ms).map_err(|_| StoreError::Timestamp)?;
        Ok(self
            .db
            .query_row(
                "SELECT a.account_id,a.host_id,a.operation_id,a.attempt_key,
                        p.stopped_sandbox,p.lease_expires_at_ms,p.boot_id,p.start_grant,
                        p.order_signer
                 FROM hosted_placement_orders p
                 JOIN hosted_attempts a ON a.account_id=p.account_id AND a.host_id=p.host_id
                    AND a.attempt_key=p.attempt_key
                 WHERE p.runtime_account_id=?1 AND p.sandbox_id=?2
                   AND json_extract(a.outcome,'$.state')='pending'
                   AND p.stopped_sandbox IS NOT NULL
                   AND (p.lease_expires_at_ms<=?3 OR p.order_ends_at_ms<=?4)
                 ORDER BY p.generation DESC LIMIT 1",
                params![self.account_id, id, now_ms, ended_by_ms],
                |row| {
                    let grant: Option<String> = row.get(7)?;
                    let signer: Option<String> = row.get(8)?;
                    Ok((
                        Attempt {
                            account_id: row.get(0)?,
                            host_id: row.get(1)?,
                            operation_id: row.get(2)?,
                            attempt_key: row.get(3)?,
                        },
                        HostedRecord {
                            sandbox: super::hosted::deserialize_column(row, 4)?,
                            grant: grant
                                .map(|_| super::hosted::deserialize_column(row, 7))
                                .transpose()?,
                            expires_at_ms: row.get::<_, i64>(5)? as u64,
                            boot_id: row.get(6)?,
                        },
                        signer
                            .map(|_| super::hosted::deserialize_column(row, 8))
                            .transpose()?,
                    ))
                },
            )
            .optional()?)
    }

    pub fn placement_fenced(&self, target: &Target) -> Result<bool, StoreError> {
        Ok(self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM hosted_placement_orders WHERE runtime_account_id=?1
               AND sandbox_id=?2 AND (generation>?3 AND disposition!='deleted' OR generation=?3 AND disposition!='placed'))",
            params![self.account_id,target.sandbox_id,target.generation as i64], |row| row.get(0),
        )?)
    }

    pub fn placement_superseded(&self, target: &Target) -> Result<bool, StoreError> {
        Ok(self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM hosted_placement_orders WHERE runtime_account_id=?1
               AND sandbox_id=?2 AND account_id=?3 AND host_id=?4
               AND (generation>?5 AND disposition!='deleted' OR generation=?5 AND successor_host_id IS NOT NULL))",
            params![self.account_id,target.sandbox_id,target.account_id,target.host_id,target.generation as i64],
            |row| row.get(0),
        )?)
    }

    pub fn delete_placement(&self, target: &Target) -> Result<(), StoreError> {
        self.db.execute(
            "INSERT INTO hosted_placement_orders
             (runtime_account_id,account_id,host_id,sandbox_id,generation,disposition,copy_deleted)
             VALUES (?1,?2,?3,?4,?5,'deleted',EXISTS (
                SELECT 1 FROM hosted_placement_orders
                WHERE runtime_account_id=?1 AND sandbox_id=?4 AND generation>?5
                  AND disposition IN ('placed','superseded')
             ))
             ON CONFLICT DO UPDATE SET disposition='deleted',
                copy_deleted=MAX(hosted_placement_orders.copy_deleted, excluded.copy_deleted,
                    hosted_placement_orders.disposition='superseded')",
            params![
                self.account_id,
                target.account_id,
                target.host_id,
                target.sandbox_id,
                target.generation as i64
            ],
        )?;
        Ok(())
    }

    /// The check of `supersede_placement` on its own, before the node is asked.
    pub fn placement_can_be_superseded(
        &self,
        target: &Target,
        successor: &Target,
    ) -> Result<bool, StoreError> {
        Ok(self.db.query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM hosted_placement_orders
               WHERE runtime_account_id=?1 AND account_id=?2 AND host_id=?3
                 AND sandbox_id=?4 AND generation=?5
                 AND NOT (disposition='placed' OR (disposition='superseded'
                   AND (successor_host_id IS NULL OR successor_host_id=?6))))",
            params![
                self.account_id,
                target.account_id,
                target.host_id,
                target.sandbox_id,
                target.generation as i64,
                successor.host_id,
            ],
            |row| row.get(0),
        )?)
    }

    /// Saved before the release itself. Without one, nothing is known about the disk.
    pub fn save_released_disk(&self, target: &Target, disk: LastDisk) -> Result<(), StoreError> {
        super::hosted::save_receipt(
            &self.db,
            super::hosted::disk_backup_receipt(
                target,
                "disk-released",
                &target.sandbox_id.to_string(),
                &target.generation.to_string(),
            ),
            Some(serde_json::to_string(&disk)?),
        )
    }

    pub fn released_disk(&self, target: &Target) -> Result<Option<LastDisk>, StoreError> {
        Ok(
            match self.hosted_receipt(super::hosted::disk_backup_receipt(
                target,
                "disk-released",
                &target.sandbox_id.to_string(),
                &target.generation.to_string(),
            ))? {
                crate::HostedReceipt::Complete(disk) => Some(disk),
                _ => None,
            },
        )
    }

    /// Whether an order started this generation here from a snapshot, and never got it
    /// ready. Nobody could use that copy.
    pub fn placement_never_ready(&self, target: &Target) -> Result<bool, StoreError> {
        let origin: Option<String> = self
            .db
            .query_row(
                "SELECT p.started_from FROM hosted_placement_orders p
                 JOIN hosted_attempts a ON a.account_id=p.account_id AND a.host_id=p.host_id
                    AND a.attempt_key=p.attempt_key
                 WHERE p.runtime_account_id=?1 AND p.account_id=?2 AND p.host_id=?3
                   AND p.sandbox_id=?4 AND p.generation=?5
                   AND json_extract(a.outcome,'$.state') IN ('pending','failed')",
                params![
                    self.account_id,
                    target.account_id,
                    target.host_id,
                    target.sandbox_id,
                    target.generation as i64
                ],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        Ok(origin
            .map(|origin| serde_json::from_str(&origin))
            .transpose()?
            .is_some_and(|origin: Origin| matches!(origin, Origin::Snapshot { .. })))
    }

    /// After the node gave the copy up. Everything is saved at once, so that the same
    /// order gets the same answer from here on, also after the copy is deleted.
    pub fn supersede_placement(
        &mut self,
        target: &Target,
        successor: &Target,
        earlier: Option<&Target>,
    ) -> Result<(), StoreError> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let updated = tx.execute(
            "INSERT INTO hosted_placement_orders
             (runtime_account_id,account_id,host_id,sandbox_id,generation,disposition,successor_host_id,
              retirement_confirmed)
             VALUES (?1,?2,?3,?4,?5,'superseded',?6,1)
             ON CONFLICT DO UPDATE SET successor_host_id=excluded.successor_host_id,retirement_confirmed=1,
                disposition=CASE hosted_placement_orders.disposition
                  WHEN 'deleted' THEN 'deleted' ELSE 'superseded' END
             WHERE hosted_placement_orders.successor_host_id IS NULL
                OR hosted_placement_orders.successor_host_id=excluded.successor_host_id",
            params![self.account_id,target.account_id,target.host_id,target.sandbox_id,target.generation as i64,
                    successor.host_id],
        )?;
        if updated != 1 {
            return Err(StoreError::PlacementConflict);
        }
        if let Some(earlier) = earlier {
            // An acknowledgement through a later generation also supersedes
            // the earlier local copy. Preserve an existing successor or delete.
            tx.execute(
                "INSERT INTO hosted_placement_orders
                 (runtime_account_id,account_id,host_id,sandbox_id,generation,disposition)
                 VALUES (?1,?2,?3,?4,?5,'superseded')
                 ON CONFLICT DO UPDATE SET disposition='superseded'
                 WHERE hosted_placement_orders.disposition='placed'",
                params![
                    self.account_id,
                    earlier.account_id,
                    earlier.host_id,
                    earlier.sandbox_id,
                    earlier.generation as i64
                ],
            )?;
        }
        // A restore that never answered cannot run here any more, so it must not
        // take a place on the server. Its disk stays, and counts, until the delete.
        tx.execute(
            "UPDATE sandboxes SET dead=1
              WHERE account_id=?1 AND id=?2 AND ready=0 AND deleted=0
                AND NOT EXISTS (SELECT 1 FROM hosted_placement_orders
                  WHERE runtime_account_id=?1 AND sandbox_id=?2 AND disposition='placed')",
            params![self.account_id, target.sandbox_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Whether the release to this successor has taken effect. It may still have to end.
    pub fn placement_release_recorded(
        &self,
        target: &Target,
        successor: &Target,
    ) -> Result<bool, StoreError> {
        Ok(self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM hosted_placement_orders
               WHERE runtime_account_id=?1 AND sandbox_id=?2 AND generation=?3
                 AND account_id=?4 AND host_id=?5 AND successor_host_id=?6
                 AND disposition='superseded')",
            params![
                self.account_id,
                target.sandbox_id,
                target.generation as i64,
                target.account_id,
                target.host_id,
                successor.host_id,
            ],
            |row| row.get(0),
        )?)
    }

    pub fn placement_retirement_confirmed(
        &self,
        target: &Target,
        successor: &Target,
    ) -> Result<bool, StoreError> {
        Ok(self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM hosted_placement_orders
               WHERE runtime_account_id=?1 AND sandbox_id=?2 AND generation=?3
                 AND account_id=?4 AND host_id=?5 AND successor_host_id=?6
                 AND disposition IN ('superseded','deleted') AND retirement_confirmed=1)",
            params![
                self.account_id,
                target.sandbox_id,
                target.generation as i64,
                target.account_id,
                target.host_id,
                successor.host_id,
            ],
            |row| row.get(0),
        )?)
    }

    /// Running sandboxes that were last confirmed in another boot, or never.
    pub fn unconfirmed_placements(&self, boot: Uuid) -> Result<Vec<Target>, StoreError> {
        Ok(self
            .db
            .prepare_cached(
                "SELECT json_extract(h.summary,'$.target') FROM hosted_sandboxes h
                 JOIN sandboxes s ON s.account_id=h.runtime_account_id AND s.id=h.sandbox_id
                 WHERE h.runtime_account_id=?1 AND h.boot_id IS NOT ?2
                   AND json_extract(h.summary,'$.state')='running'
                   AND s.ready=1 AND s.deleted=0 AND json_type(s.labels,'$.\"ppr.ignore\"') IS NULL",
            )?
            .query_map(params![self.account_id, boot], |row| {
                super::hosted::deserialize_column(row, 0)
            })?
            .collect::<Result<_, _>>()?)
    }

    /// `confirm_placement` for a control plane that never sent an order.
    pub fn confirm_unordered_placement(
        &self,
        target: &Target,
        boot: Uuid,
    ) -> Result<bool, StoreError> {
        if self.boot_confirmation_required(&target.account_id, &target.host_id)? {
            return Ok(false);
        }
        self.confirm_placement(target, boot)
    }

    pub fn confirm_placement(&self, target: &Target, boot: Uuid) -> Result<bool, StoreError> {
        Ok(self.db.execute(
            "UPDATE hosted_sandboxes SET boot_id=?4 WHERE runtime_account_id=?1 AND sandbox_id=?2
             AND json_extract(summary,'$.target.generation')=?3
             AND json_extract(summary,'$.state') IN ('running','stopped')
             AND NOT EXISTS (SELECT 1 FROM hosted_placement_orders p
               WHERE p.runtime_account_id=?1 AND p.sandbox_id=?2
                 AND (p.generation>?3 AND p.disposition!='deleted' OR p.generation=?3 AND p.disposition!='placed'))",
            params![self.account_id,target.sandbox_id,target.generation as i64,boot],
        )?==1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pp_api::hosted::{CreateOutcome, SandboxState};

    fn reservation(id: Uuid) -> PreparedReservation {
        PreparedReservation::new(&pp_api::Sandbox {
            id,
            profile_id: "agent".into(),
            template_id: "agent".into(),
            node_id: "node".into(),
            state: pp_api::SandboxState::Running,
            labels: Default::default(),
            created_at_ms: 1,
        })
        .unwrap()
    }

    fn limits() -> HostedLimits {
        HostedLimits {
            max_per_node: 1,
            max_sandboxes: 1,
            disk_mib: 1,
            max_disk_mib: 1,
        }
    }

    #[test]
    fn a_through_fence_outlives_removal_of_the_later_generation() {
        let mut store = Store::in_memory("local").unwrap();
        store
            .pin_hosted_enrollment("account", "host", "https://host.example")
            .unwrap();
        let earlier = Target {
            account_id: "account".into(),
            host_id: "host".into(),
            sandbox_id: Uuid::new_v4(),
            generation: 2,
        };
        let unseen = Target {
            generation: 3,
            ..earlier.clone()
        };
        let successor = Target {
            generation: 4,
            host_id: "elsewhere".into(),
            ..earlier.clone()
        };
        store
            .supersede_placement(&unseen, &successor, Some(&earlier))
            .unwrap();
        store.delete_placement(&unseen).unwrap();
        assert!(store.placement_fenced(&earlier).unwrap());
        let actual = Target {
            generation: 3,
            host_id: "true-successor".into(),
            ..earlier.clone()
        };
        store.supersede_placement(&earlier, &actual, None).unwrap();
        store.supersede_placement(&earlier, &actual, None).unwrap();
    }

    #[test]
    fn snapshot_fallback_checks_the_host_of_an_intervening_placement() {
        use pp_api::placement::{Fence, SnapshotRelease, SupersededSource};

        let mut store = Store::in_memory("local").unwrap();
        store
            .pin_hosted_enrollment("account", "host", "https://host.example")
            .unwrap();
        let intervening = Target {
            account_id: "account".into(),
            host_id: "host".into(),
            sandbox_id: Uuid::new_v4(),
            generation: 2,
        };
        let predecessor = Target {
            host_id: "predecessor".into(),
            generation: 3,
            ..intervening.clone()
        };
        store
            .supersede_placement(&intervening, &predecessor, None)
            .unwrap();
        let snapshot_id = Uuid::new_v4();
        let fence = Fence::RuntimeReleased {
            evidence_id: "released".into(),
        };
        let mut proof = SnapshotFallback {
            latest_confirmed_snapshot_id: snapshot_id,
            snapshot_release: SnapshotRelease {
                target: Target {
                    host_id: "snapshot-source".into(),
                    generation: 1,
                    ..intervening.clone()
                },
                fence: fence.clone(),
            },
            superseded: vec![
                SupersededSource {
                    target: intervening,
                    started_from: Origin::Snapshot { snapshot_id },
                    fence: fence.clone(),
                },
                SupersededSource {
                    target: predecessor,
                    started_from: Origin::RetainedDisk,
                    fence,
                },
            ],
        };
        store.verify_placement_provenance(&proof).unwrap();
        proof.superseded[0].target.host_id = "wrong-host".into();
        assert!(matches!(
            store.verify_placement_provenance(&proof),
            Err(StoreError::PlacementConflict)
        ));
    }

    fn placement_attempt(target: &Target, operation: &str) -> Attempt {
        Attempt {
            account_id: target.account_id.clone(),
            host_id: target.host_id.clone(),
            attempt_key: operation.into(),
            operation_id: operation.into(),
        }
    }

    fn record(target: &Target, boot_id: Uuid) -> HostedRecord {
        HostedRecord {
            sandbox: pp_api::hosted::Sandbox {
                target: target.clone(),
                state: SandboxState::Running,
                revision: 11,
                profile_id: "agent".into(),
                profile_revision: "rev-1".into(),
                metadata: Default::default(),
                data_origin: "https://host.example".into(),
                observed_at: "2026-12-28T00:00:00Z".into(),
                lease: pp_api::hosted::Lease {
                    ready_at: "2026-12-28T00:00:00Z".into(),
                    expires_at: "2026-12-28T00:05:00Z".into(),
                    maximum_expires_at: "2026-12-28T00:10:00Z".into(),
                },
            },
            grant: None,
            expires_at_ms: 1_798_416_300_000,
            boot_id: Some(boot_id),
        }
    }

    /// The start may have protected its backup from the cleanup of the storage.
    #[test]
    fn a_failed_start_from_a_backup_is_marked_as_over_in_the_storage() {
        let snapshot_id = Uuid::new_v4();
        for (started_from, marks) in [
            (Origin::Snapshot { snapshot_id }, 1),
            (Origin::RetainedDisk, 0),
        ] {
            let mut store = Store::in_memory("local").unwrap();
            store
                .pin_hosted_enrollment("account", "host", "https://host.example")
                .unwrap();
            store
                .register_catalog(
                    &pp_profile::built_in_profiles().unwrap(),
                    &pp_api::Node {
                        id: "node".into(),
                        state: pp_api::NodeState::Ready,
                        protocol_version: pp_api::NODE_PROTOCOL_VERSION.into(),
                    },
                )
                .unwrap();
            let target = Target {
                account_id: "account".into(),
                host_id: "host".into(),
                sandbox_id: Uuid::new_v4(),
                generation: 2,
            };
            let id = target.sandbox_id;
            let stopped = record(&target, Uuid::new_v4());
            let admitted = store.admit_hosted_placement(
                &placement_attempt(&target, "restore"),
                b"restore",
                &reservation(id),
                limits(),
                None,
                PlacementAdmission {
                    target: &target,
                    retained_predecessor: None,
                    revision_floor: 10,
                    started_from,
                    profile_id: "agent",
                    profile_revision: "rev-1",
                    if_stopped: Some(&stopped),
                    order_ends_at_ms: 0,
                },
                || Ok(None),
            );
            assert!(matches!(admitted, Ok(HostedAdmission::Launch)));
            let end = stopped.expires_at_ms;
            let signer = OrderSigner {
                trust_root: "root".into(),
                kid: "key".into(),
            };
            store
                .repeat_placement_order(&target, 5_000, Some(&signer))
                .unwrap();
            let due = |now, ended_by| store.unanswered_placement(id, now, ended_by).unwrap();
            assert!(due(end - 1, 4_999).is_none());
            assert!(due(end - 1, 5_000).is_some());
            let (attempt, found, signed_by) = due(end, 0).unwrap();
            assert_eq!(signed_by, Some(signer));
            assert_eq!(found.grant, stopped.grant);
            assert_eq!(attempt, placement_attempt(&target, "restore"));
            assert_eq!(found.sandbox, stopped.sandbox);
            assert_eq!(found.boot_id, stopped.boot_id);

            let failed =
                store.fail_hosted(id, "placement_interrupted", "2027-01-02T00:00:00Z".into());
            assert!(failed.unwrap().is_some());
            assert!(
                store
                    .unanswered_placement(id, end, u64::MAX >> 1)
                    .unwrap()
                    .is_none()
            );
            let due = store.due_backup_retirements(i64::MAX as u64).unwrap();
            assert_eq!(due.len(), marks);
            for mark in due {
                assert_eq!((mark.sandbox_id, mark.generation), (id, 2));
                assert!(mark.expired_at_ms.is_some());
            }
        }
    }

    #[test]
    fn a_superseded_restore_frees_its_place_but_not_its_disk() {
        // The order that supersedes it names its generation, or a later one that
        // this server never saw.
        for through in [2, 3] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("placements.sqlite3");
            let mut store = Store::open(&path, "local").unwrap();
            store
                .pin_hosted_enrollment("account", "host", "https://host.example")
                .unwrap();
            store
                .register_catalog(
                    &pp_profile::built_in_profiles().unwrap(),
                    &pp_api::Node {
                        id: "node".into(),
                        state: pp_api::NodeState::Ready,
                        protocol_version: pp_api::NODE_PROTOCOL_VERSION.into(),
                    },
                )
                .unwrap();
            let new_target = || Target {
                account_id: "account".into(),
                host_id: "host".into(),
                sandbox_id: Uuid::new_v4(),
                generation: 2,
            };
            let admit = |store: &mut Store, target: &Target, max_disk_mib| {
                store.admit_hosted_placement(
                    &placement_attempt(target, &target.sandbox_id.to_string()),
                    b"restore",
                    &reservation(target.sandbox_id),
                    HostedLimits {
                        max_disk_mib,
                        ..limits()
                    },
                    None,
                    PlacementAdmission {
                        target,
                        retained_predecessor: None,
                        revision_floor: 10,
                        started_from: Origin::RetainedDisk,
                        profile_id: "agent",
                        profile_revision: "rev-1",
                        if_stopped: None,
                        order_ends_at_ms: 0,
                    },
                    || Ok(None),
                )
            };
            let refused = |result: Result<HostedAdmission, StoreError>| {
                matches!(
                    result,
                    Ok(HostedAdmission::Outcome(CreateOutcome::Rejected {
                        reason: pp_api::hosted::RejectionReason::Capacity,
                        ..
                    }))
                )
            };
            let usage = |store: &Store| {
                let usage = store
                    .hosted_capacity_usage("account", "host", "node", "agent")
                    .unwrap();
                (usage.active, usage.profile_active, usage.disk_mib)
            };

            let pending = new_target();
            assert!(matches!(
                admit(&mut store, &pending, 1).unwrap(),
                HostedAdmission::Launch
            ));
            assert!(refused(admit(&mut store, &new_target(), 2)));

            let named = Target {
                generation: through,
                ..pending.clone()
            };
            let successor = Target {
                host_id: "elsewhere".into(),
                generation: through + 1,
                ..pending.clone()
            };
            let earlier = (named != pending).then_some(&pending);
            assert_eq!(usage(&store), (1, 1, 1));
            for _ in 0..2 {
                store
                    .supersede_placement(&named, &successor, earlier)
                    .unwrap();
                assert_eq!(usage(&store), (0, 0, 1));
            }
            drop(store);

            let mut store = Store::open(&path, "local").unwrap();
            assert_eq!(usage(&store), (0, 0, 1));
            // The delete still finds it and removes its disk.
            assert_eq!(
                store.pending_placement(pending.sandbox_id).unwrap(),
                Some(pending.clone())
            );
            assert!(refused(admit(&mut store, &new_target(), 1)));
            assert!(matches!(
                admit(&mut store, &new_target(), 2).unwrap(),
                HostedAdmission::Launch
            ));
            store.delete_placement(&pending).unwrap();
            store
                .fail_hosted(
                    pending.sandbox_id,
                    "deleted_during_placement",
                    "2026-12-31T00:00:00Z".into(),
                )
                .unwrap()
                .unwrap();
            assert_eq!(usage(&store), (1, 1, 1));
        }
    }

    #[test]
    fn placement_receipts_fences_and_cancellation_survive_reopen() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("placements.sqlite3");
        let mut store = Store::open(&path, "local").unwrap();
        let target = Target {
            account_id: "account".into(),
            host_id: "host".into(),
            sandbox_id: Uuid::new_v4(),
            generation: 2,
        };
        store
            .pin_hosted_enrollment(&target.account_id, &target.host_id, "https://host.example")
            .unwrap();
        store
            .register_catalog(
                &pp_profile::built_in_profiles().unwrap(),
                &pp_api::Node {
                    id: "node".into(),
                    state: pp_api::NodeState::Ready,
                    protocol_version: pp_api::NODE_PROTOCOL_VERSION.into(),
                },
            )
            .unwrap();
        let attempt = placement_attempt(&target, "restore-2");
        let placement = || PlacementAdmission {
            target: &target,
            retained_predecessor: None,
            revision_floor: 10,
            started_from: Origin::RetainedDisk,
            profile_id: "agent",
            profile_revision: "rev-1",
            if_stopped: None,
            order_ends_at_ms: 0,
        };
        let admit = |store: &mut Store, fingerprint: &[u8]| {
            store.admit_hosted_placement(
                &attempt,
                fingerprint,
                &reservation(target.sandbox_id),
                limits(),
                None,
                placement(),
                || Ok(None),
            )
        };
        let mut full = limits();
        full.max_disk_mib = 0;
        assert!(matches!(
            store
                .admit_hosted_placement(
                    &attempt,
                    b"restore",
                    &reservation(target.sandbox_id),
                    full,
                    None,
                    placement(),
                    || Ok(None)
                )
                .unwrap(),
            HostedAdmission::Outcome(CreateOutcome::Rejected {
                reason: pp_api::hosted::RejectionReason::Capacity,
                ..
            })
        ));
        assert!(matches!(
            admit(&mut store, b"restore").unwrap(),
            HostedAdmission::Launch
        ));
        assert_eq!(
            store.pending_placement(target.sandbox_id).unwrap(),
            Some(target.clone())
        );
        drop(store);

        let mut store = Store::open(&path, "local").unwrap();
        assert!(matches!(
            admit(&mut store, b"restore").unwrap(),
            HostedAdmission::Outcome(CreateOutcome::Pending { .. })
        ));
        let boot = Uuid::new_v4();
        store
            .publish_hosted(&attempt, &record(&target, boot))
            .unwrap();
        assert!(matches!(admit(&mut store, b"restore").unwrap(),
            HostedAdmission::Outcome(CreateOutcome::Ready { sandbox, .. })
            if sandbox.target == target && sandbox.revision == 11));
        assert!(matches!(
            admit(&mut store, b"changed").unwrap(),
            HostedAdmission::Outcome(CreateOutcome::Rejected { .. })
        ));
        let previous = Target {
            generation: 1,
            ..target.clone()
        };
        assert!(store.placement_fenced(&previous).unwrap());
        let successor = Target {
            host_id: "replacement".into(),
            generation: 3,
            ..target.clone()
        };
        let confirmed = |store: &Store, successor| {
            store
                .placement_retirement_confirmed(&target, successor)
                .unwrap()
        };
        assert!(!confirmed(&store, &successor));
        for _ in 0..2 {
            store
                .supersede_placement(&target, &successor, None)
                .unwrap();
            assert!(confirmed(&store, &successor));
        }
        let different = Target {
            host_id: "other".into(),
            ..successor.clone()
        };
        assert!(matches!(
            store.supersede_placement(&target, &different, None),
            Err(StoreError::PlacementConflict)
        ));
        store.delete_placement(&target).unwrap();
        drop(store);

        let mut store = Store::open(&path, "local").unwrap();
        // The release keeps its answer after the delete.
        assert!(
            store
                .placement_retirement_confirmed(&target, &successor)
                .unwrap()
        );
        assert!(matches!(
            admit(&mut store, b"restore"),
            Err(StoreError::PlacementConflict)
        ));
        assert!(!store.confirm_placement(&target, Uuid::new_v4()).unwrap());
        let queued = Target {
            sandbox_id: Uuid::new_v4(),
            ..target
        };
        store.delete_placement(&queued).unwrap();
        assert!(matches!(
            store.admit_hosted_placement(
                &placement_attempt(&queued, "queued"),
                b"queued",
                &reservation(queued.sandbox_id),
                limits(),
                None,
                PlacementAdmission {
                    target: &queued,
                    retained_predecessor: None,
                    revision_floor: 10,
                    started_from: Origin::RetainedDisk,
                    profile_id: "agent",
                    profile_revision: "rev-1",
                    if_stopped: None,
                    order_ends_at_ms: 0,
                },
                || Ok(None),
            ),
            Err(StoreError::PlacementConflict)
        ));
        assert!(store.sandbox(queued.sandbox_id).unwrap().is_none());
    }

    #[test]
    fn cancelled_placement_delete_queues_its_generation_even_without_a_catalog_row() {
        let mut store = Store::in_memory("local").unwrap();
        let target = Target {
            account_id: "fixture".into(),
            host_id: "host".into(),
            sandbox_id: Uuid::new_v4(),
            generation: 4,
        };
        store
            .pin_hosted_enrollment(&target.account_id, &target.host_id, "https://host.example")
            .unwrap();
        store.delete_placement(&target).unwrap();
        let receipt = HostedMutation {
            account_id: &target.account_id,
            host_id: &target.host_id,
            id: "delete",
            purpose: "delete",
            resource: "",
            fingerprint: b"test",
        };
        store
            .finish_placement_delete(
                receipt,
                &pp_api::hosted::DeleteOutcome::Absent {
                    target: target.clone(),
                    operation_id: "delete".into(),
                    observed_at: "fixture".into(),
                },
            )
            .unwrap();
        let pending = store.due_backup_retirements(0).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(
            (pending[0].sandbox_id, pending[0].generation),
            (target.sandbox_id, target.generation)
        );
        assert!(pending[0].expired_at_ms.is_none());
    }

    #[test]
    fn superseded_and_purged_copy_allows_return_but_customer_delete_stays_final() {
        for moved in [true, false] {
            let mut store = Store::in_memory("local").unwrap();
            let previous = Target {
                account_id: "account".into(),
                host_id: "host".into(),
                sandbox_id: Uuid::new_v4(),
                generation: 1,
            };
            store
                .pin_hosted_enrollment(
                    &previous.account_id,
                    &previous.host_id,
                    "https://host.example",
                )
                .unwrap();
            store
                .register_catalog(
                    &pp_profile::built_in_profiles().unwrap(),
                    &pp_api::Node {
                        id: "node".into(),
                        state: pp_api::NodeState::Ready,
                        protocol_version: pp_api::NODE_PROTOCOL_VERSION.into(),
                    },
                )
                .unwrap();
            let create = placement_attempt(&previous, "create");
            let reservation = reservation(previous.sandbox_id);
            store
                .admit_hosted(&create, b"create", &reservation, limits(), || Ok(None))
                .unwrap();
            store
                .publish_hosted(&create, &record(&previous, Uuid::new_v4()))
                .unwrap();
            if moved {
                let away = Target {
                    generation: 2,
                    host_id: "other".into(),
                    ..previous.clone()
                };
                store.supersede_placement(&previous, &away, None).unwrap();
            }
            store.delete_placement(&previous).unwrap();
            store.mark_sandbox_deleted(previous.sandbox_id).unwrap();
            let back = Target {
                generation: 3,
                ..previous.clone()
            };
            let result = store.admit_hosted_placement(
                &placement_attempt(&back, "return"),
                b"return",
                &reservation,
                limits(),
                None,
                PlacementAdmission {
                    target: &back,
                    retained_predecessor: None,
                    revision_floor: 12,
                    started_from: Origin::RetainedDisk,
                    profile_id: "agent",
                    profile_revision: "rev-1",
                    if_stopped: None,
                    order_ends_at_ms: 0,
                },
                || Ok(None),
            );
            if moved {
                assert!(matches!(result, Ok(HostedAdmission::Launch)));
                assert!(store.placement_fenced(&previous).unwrap());
            } else {
                assert!(matches!(result, Err(StoreError::PlacementConflict)));
            }
        }
    }

    #[test]
    fn a_disk_in_the_storage_takes_no_room_until_it_comes_back() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("storage.sqlite3");
        let mut store = Store::open(&path, "local").unwrap();
        store
            .pin_hosted_enrollment("account", "host", "https://host.example")
            .unwrap();
        store
            .register_catalog(
                &pp_profile::built_in_profiles().unwrap(),
                &pp_api::Node {
                    id: "node".into(),
                    state: pp_api::NodeState::Ready,
                    protocol_version: pp_api::NODE_PROTOCOL_VERSION.into(),
                },
            )
            .unwrap();
        let admit = |store: &mut Store, max_disk_mib| {
            let target = Target {
                account_id: "account".into(),
                host_id: "host".into(),
                sandbox_id: Uuid::new_v4(),
                generation: 1,
            };
            let attempt = placement_attempt(&target, &target.sandbox_id.to_string());
            let limits = HostedLimits {
                max_per_node: 9,
                max_sandboxes: 9,
                max_disk_mib,
                ..limits()
            };
            let reservation = reservation(target.sandbox_id);
            let admitted =
                store.admit_hosted(&attempt, b"create", &reservation, limits, || Ok(None));
            if !matches!(admitted.unwrap(), HostedAdmission::Launch) {
                return None;
            }
            let ready = record(&target, Uuid::new_v4());
            store.publish_hosted(&attempt, &ready).unwrap();
            Some(target.sandbox_id)
        };
        let disk_mib = |store: &Store| {
            let usage = store.hosted_capacity_usage("account", "host", "node", "agent");
            usage.unwrap().disk_mib
        };
        let first = admit(&mut store, 1).unwrap();
        assert!(admit(&mut store, 1).is_none());
        assert!(store.disks_in_storage().unwrap().is_empty());
        // Nothing to take, so the limit does not matter.
        assert!(store.take_disk_from_storage(first, 0).unwrap());
        assert_eq!(disk_mib(&store), 1);

        for _ in 0..2 {
            store.set_disk_in_storage(first).unwrap();
            assert_eq!(disk_mib(&store), 0);
        }
        drop(store);
        let mut store = Store::open(&path, "local").unwrap();
        assert_eq!(store.disks_in_storage().unwrap(), [first].into());
        assert!(store.disk_in_storage(first).unwrap());
        let second = admit(&mut store, 1).unwrap();
        assert!(!store.disk_in_storage(second).unwrap());

        // The other one has its room now.
        assert!(!store.take_disk_from_storage(first, 1).unwrap());
        assert!(store.disk_in_storage(first).unwrap());
        assert_eq!(disk_mib(&store), 1);
        for _ in 0..2 {
            assert!(store.take_disk_from_storage(first, 2).unwrap());
            assert!(!store.disk_in_storage(first).unwrap());
            assert_eq!(disk_mib(&store), 2);
        }

        // One that is here counts, whatever the limit says.
        store.set_disk_in_storage(first).unwrap();
        store.set_disk_in_storage(second).unwrap();
        store.count_disk_here(second).unwrap();
        assert_eq!(store.disks_in_storage().unwrap(), [first].into());
        assert_eq!(disk_mib(&store), 1);
        // A stopped one never needs its disk here again.
        store.mark_sandbox_dead(first).unwrap();
        assert!(store.disks_in_storage().unwrap().is_empty());
        assert_eq!(disk_mib(&store), 1);
        store.mark_sandbox_dead(second).unwrap();
        store.set_disk_in_storage(second).unwrap();
        assert!(!store.disk_in_storage(second).unwrap());
    }

    #[test]
    fn retained_placement_requires_a_stopped_predecessor_and_rolls_back_rejected_admission() {
        let mut store = Store::in_memory("local").unwrap();
        let previous = Target {
            account_id: "account".into(),
            host_id: "host".into(),
            sandbox_id: Uuid::new_v4(),
            generation: 1,
        };
        store
            .pin_hosted_enrollment(
                &previous.account_id,
                &previous.host_id,
                "https://host.example",
            )
            .unwrap();
        store
            .register_catalog(
                &pp_profile::built_in_profiles().unwrap(),
                &pp_api::Node {
                    id: "node".into(),
                    state: pp_api::NodeState::Ready,
                    protocol_version: pp_api::NODE_PROTOCOL_VERSION.into(),
                },
            )
            .unwrap();
        let create = placement_attempt(&previous, "create");
        let reservation = reservation(previous.sandbox_id);
        store
            .admit_hosted(&create, b"create", &reservation, limits(), || Ok(None))
            .unwrap();
        store
            .publish_hosted(&create, &record(&previous, Uuid::new_v4()))
            .unwrap();
        let next = Target {
            generation: 2,
            ..previous.clone()
        };
        let move_with = |store: &mut Store, operation: &str, invalid_profile: bool| {
            store.admit_hosted_placement(
                &placement_attempt(&next, operation),
                operation.as_bytes(),
                &reservation,
                limits(),
                None,
                PlacementAdmission {
                    target: &next,
                    retained_predecessor: Some(&previous),
                    revision_floor: 12,
                    started_from: Origin::RetainedDisk,
                    profile_id: "agent",
                    profile_revision: "rev-1",
                    if_stopped: None,
                    order_ends_at_ms: 0,
                },
                || {
                    Ok(invalid_profile
                        .then_some(pp_api::hosted::RejectionReason::ProfileUnavailable))
                },
            )
        };
        assert!(matches!(
            move_with(&mut store, "running", false),
            Err(StoreError::PlacementConflict)
        ));
        // It stops while only the backup storage has its disk.
        store.set_disk_in_storage(previous.sandbox_id).unwrap();
        store.mark_sandbox_dead(previous.sandbox_id).unwrap();
        let disk_mib = |store: &Store| {
            let usage = store.hosted_capacity_usage("account", "host", "node", "agent");
            usage.unwrap().disk_mib
        };
        assert_eq!(disk_mib(&store), 0);
        store.db.execute(
            "INSERT INTO hosted_challenges VALUES (?1,?2,?3,1,'grant','key','unused',9999999999)",
            params![previous.account_id, previous.host_id, previous.sandbox_id],
        ).unwrap();

        assert!(matches!(
            move_with(&mut store, "rejected", true).unwrap(),
            HostedAdmission::Outcome(CreateOutcome::Rejected { .. })
        ));
        assert_eq!(
            store.hosted_target(previous.sandbox_id).unwrap(),
            Some(previous.clone())
        );
        assert_eq!(disk_mib(&store), 0);
        assert!(matches!(
            move_with(&mut store, "retained", false).unwrap(),
            HostedAdmission::Launch
        ));
        // The next generation has a disk here.
        assert_eq!(disk_mib(&store), 1);
        assert_eq!(
            store.pending_placement(next.sandbox_id).unwrap(),
            Some(next)
        );
    }
}
