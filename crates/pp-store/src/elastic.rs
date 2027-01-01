//! Durable admission epochs, the lease deadline and empty receipts.
use super::*;
use pp_api::elastic::{Admission, BlockReason, Blockers, Outcome, ReceiptRef, Refusal, State};
use rusqlite::Transaction;
use serde::{Deserialize, Serialize};

/// The two processes and the machine boot a receipt was taken from.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ElasticWitness {
    pub boot_id: Uuid,
    pub runtime_instance: Uuid,
    pub node_instance: Option<Uuid>,
}

/// What the node and the open connections add to the catalog's own inventory.
#[derive(Clone, Debug)]
pub struct ElasticCensus {
    pub witness: ElasticWitness,
    pub blockers: Blockers,
    /// Backup markers are only delivered when the node has backups set up.
    pub backups: bool,
}

pub struct ElasticOrder<'a> {
    pub operation_id: &'a str,
    pub fingerprint: &'a [u8],
}

#[derive(Clone, Debug)]
pub struct ElasticReceipt {
    pub admission: Admission,
    pub epoch: u64,
    pub sequence: u64,
    pub blockers: Blockers,
}

#[derive(Deserialize, Serialize)]
struct SavedReceipt {
    witness: ElasticWitness,
    epoch: u64,
    receipt: ReceiptRef,
    expires_at_ms: u64,
    empty: bool,
}

struct Row {
    admission: Admission,
    epoch: u64,
    opened: bool,
    lease_deadline_ms: Option<u64>,
    sequence: u64,
    receipt: Option<String>,
}

type Change = Result<(), (Refusal, Blockers)>;

fn refuse(reason: Refusal) -> Change {
    Err((reason, Blockers::default()))
}

const fn name(admission: Admission) -> &'static str {
    match admission {
        Admission::Verifying => "verifying",
        Admission::Open => "open",
        Admission::Closed => "closed",
        Admission::Retiring => "retiring",
    }
}

fn installed(db: &Connection) -> Result<bool, StoreError> {
    Ok(db
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'elastic_admission')",
        )?
        .query_row([], |row| row.get(0))?)
}

fn read(db: &Connection) -> Result<Option<Row>, StoreError> {
    if !installed(db)? {
        return Ok(None);
    }
    Ok(db
        .prepare_cached(
            "SELECT admission, epoch, opened, lease_deadline_ms, sequence, receipt
             FROM elastic_admission",
        )?
        .query_row([], |row| {
            let unsigned = |index| row.get::<_, i64>(index).map(|value| value as u64);
            Ok(Row {
                admission: match row.get::<_, String>(0)?.as_str() {
                    "verifying" => Admission::Verifying,
                    "open" => Admission::Open,
                    "closed" => Admission::Closed,
                    _ => Admission::Retiring,
                },
                epoch: unsigned(1)?,
                opened: row.get(2)?,
                lease_deadline_ms: row.get::<_, Option<i64>>(3)?.map(|value| value as u64),
                sequence: unsigned(4)?,
                receipt: row.get(5)?,
            })
        })
        .optional()?)
}

fn write(db: &Connection, row: &Row) -> Result<(), StoreError> {
    let signed = |value: u64| i64::try_from(value).map_err(|_| StoreError::Timestamp);
    db.execute(
        "UPDATE elastic_admission SET admission = ?1, epoch = ?2, opened = ?3,
             sequence = ?4, receipt = ?5",
        params![
            name(row.admission),
            signed(row.epoch)?,
            row.opened,
            signed(row.sequence)?,
            row.receipt
        ],
    )?;
    Ok(())
}

/// Hosted creates need an open server. Local ones are also allowed before the
/// first opening, so the server can be checked, and never under a deadline
/// afterwards because they have no lease to compare with it.
pub(super) fn refuses(db: &Connection, leased: bool) -> Result<bool, StoreError> {
    Ok(read(db)?.is_some_and(|row| match row.admission {
        Admission::Open => !leased && row.lease_deadline_ms.is_some(),
        Admission::Verifying => leased,
        Admission::Closed | Admission::Retiring => true,
    }))
}

fn count(db: &Connection, sql: &str) -> Result<u32, StoreError> {
    Ok(db.prepare_cached(sql)?.query_row([], |row| row.get(0))?)
}

/// Every catalog record that could still have data, compute, access or
/// unsettled work here. Counts cover all accounts in the database.
fn catalog_blockers(
    db: &Connection,
    census: &ElasticCensus,
    now_ms: u64,
) -> Result<Blockers, StoreError> {
    use BlockReason::*;
    let mut found = census.blockers.clone();
    for (reason, sql) in [
        (
            // A stopped sandbox stops blocking only once its disk is released.
            Stopped,
            "SELECT count(*) FROM sandboxes s WHERE s.deleted = 0 AND s.dead = 1
             AND NOT EXISTS (SELECT 1 FROM hosted_attempts a
                 WHERE a.runtime_account_id = s.account_id AND a.sandbox_id = s.id AND a.disk_mib = 0)",
        ),
        (
            Protected,
            "SELECT count(*) FROM sandboxes
             WHERE deleted = 0 AND json_type(labels, '$.\"ppr.ignore\"') IS NOT NULL",
        ),
        (
            UnfinishedCreate,
            "SELECT count(*) FROM (
                 SELECT id FROM sandboxes WHERE deleted = 0 AND ready = 0
                 UNION
                 SELECT coalesce(sandbox_id, attempt_key) FROM hosted_attempts
                 WHERE json_extract(outcome, '$.state') = 'pending')",
        ),
        (
            // A confirmed later fence also covers the generations before it.
            UnfinishedMove,
            "SELECT count(*) FROM hosted_placement_orders p
             WHERE p.disposition = 'superseded' AND p.retirement_confirmed = 0
             AND NOT EXISTS (SELECT 1 FROM hosted_placement_orders n
                 WHERE n.runtime_account_id = p.runtime_account_id AND n.sandbox_id = p.sandbox_id
                   AND n.generation > p.generation AND n.retirement_confirmed = 1)",
        ),
        (
            Deleting,
            "SELECT count(*) FROM sandboxes s WHERE s.deleted = 0 AND (s.reclaiming = 1
             OR EXISTS (SELECT 1 FROM hosted_sandboxes h
                 WHERE h.runtime_account_id = s.account_id AND h.sandbox_id = s.id AND h.expiry_pending = 1))",
        ),
        (
            Unpublished,
            "SELECT count(*) FROM sandboxes
             WHERE deleted = 0 AND dead = 0 AND unpublished_since_ms IS NOT NULL",
        ),
        (
            LocalDisk,
            "SELECT count(*) FROM hosted_attempts a
             JOIN sandboxes s ON s.account_id = a.runtime_account_id AND s.id = a.sandbox_id
             WHERE s.deleted = 0 AND s.dead = 1 AND a.disk_mib > 0",
        ),
        (
            ExpiredDisk,
            "SELECT count(*) FROM hosted_attempts a
             JOIN hosted_sandboxes h ON h.runtime_account_id = a.runtime_account_id
                 AND h.sandbox_id = a.sandbox_id
             JOIN sandboxes s ON s.account_id = a.runtime_account_id AND s.id = a.sandbox_id
             WHERE s.deleted = 0 AND a.disk_mib > 0
               AND json_extract(h.summary, '$.state') = 'expired'",
        ),
        (LeaseActive, "SELECT count(*) FROM hosted_lease_changes"),
        (
            Unclassified,
            "SELECT count(*) FROM hosted_sandboxes h
             JOIN sandboxes s ON s.account_id = h.runtime_account_id AND s.id = h.sandbox_id
             WHERE json_extract(h.summary, '$.state') NOT IN ('running', 'stopped', 'expired', 'deleted')
                OR (s.deleted = 1 AND json_extract(h.summary, '$.state') <> 'deleted')",
        ),
    ] {
        found.add(reason, count(db, sql)?);
    }
    if census.backups {
        found.add(
            BackupUnfinished,
            count(db, "SELECT count(*) FROM backup_retirements")?,
        );
    }
    let (leases, grants): (u32, u32) = db
        .prepare_cached(
            "SELECT count(*), count(h.grant) FROM hosted_sandboxes h
             JOIN sandboxes s ON s.account_id = h.runtime_account_id AND s.id = h.sandbox_id
             WHERE s.deleted = 0 AND json_extract(h.summary, '$.state') = 'running'
               AND h.expires_at_ms > ?1",
        )?
        .query_row(
            [i64::try_from(now_ms).map_err(|_| StoreError::Timestamp)?],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
    found.add(LeaseActive, leases);
    found.add(AccessActive, grants);
    // The catalog expects these to be running. The node said which it has, and
    // one it did not report cannot be explained.
    let live = count(
        db,
        "SELECT count(*) FROM sandboxes WHERE deleted = 0 AND dead = 0 AND ready = 1",
    )?;
    let reported = census
        .blockers
        .count(Awake)
        .saturating_add(census.blockers.count(Sleeping));
    found.add(Unclassified, live.saturating_sub(reported));
    if census.witness.node_instance.is_none() && found.count(InventoryUnavailable) == 0 {
        found.add(InventoryUnavailable, 1);
    }
    Ok(found)
}

fn clock(db: &Connection) -> Result<u64, StoreError> {
    Ok(db.query_row(
        "SELECT CAST(unixepoch('subsec') * 1000 AS INTEGER)",
        [],
        |row| row.get::<_, i64>(0),
    )? as u64)
}

impl Row {
    fn state(&self) -> Result<State, StoreError> {
        Ok(State {
            admission: self.admission,
            epoch: self.epoch,
            lease_deadline: self.lease_deadline_ms.map(timestamp).transpose()?,
        })
    }
}

fn timestamp(ms: u64) -> Result<String, StoreError> {
    time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
        .ok()
        .and_then(|time| {
            time.format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
        .ok_or(StoreError::Timestamp)
}

impl Store {
    /// Install the tables on first use. A server that already has sandbox
    /// records keeps admitting. A new one waits for an explicit opening.
    /// Receipts from an earlier runtime process stop counting here.
    ///
    /// Starting without a deadline keeps the saved one. A new deadline applies
    /// to later creates and extensions and never shortens a granted lease.
    pub fn enable_elastic(
        &mut self,
        account: &str,
        host: &str,
        lease_deadline_ms: Option<u64>,
    ) -> Result<(), StoreError> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !installed(&tx)? {
            tx.execute_batch(include_str!("elastic_v1.sql"))?;
            let served: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM sandboxes) OR EXISTS(SELECT 1 FROM hosted_attempts)",
                [],
                |row| row.get(0),
            )?;
            tx.execute(
                "INSERT INTO elastic_admission (singleton, account_id, host_id, admission, opened)
                 VALUES (1, ?1, ?2, ?3, ?4)",
                params![
                    account,
                    host,
                    name(if served {
                        Admission::Open
                    } else {
                        Admission::Verifying
                    }),
                    served
                ],
            )?;
        }
        tx.execute(
            "UPDATE elastic_admission
             SET receipt = NULL, lease_deadline_ms = coalesce(?1, lease_deadline_ms)",
            [lease_deadline_ms
                .map(i64::try_from)
                .transpose()
                .map_err(|_| StoreError::Timestamp)?],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn elastic_state(&self) -> Result<Option<State>, StoreError> {
        read(&self.db)?.map(|row| row.state()).transpose()
    }

    /// The latest time a lease may end, if this server has a limit.
    pub fn elastic_lease_deadline(&self) -> Result<Option<u64>, StoreError> {
        Ok(read(&self.db)?.and_then(|row| row.lease_deadline_ms))
    }

    pub fn elastic_replay(&self, order: &ElasticOrder<'_>) -> Result<Option<Outcome>, StoreError> {
        replay(&self.db, order)
    }

    fn change_elastic(
        &mut self,
        order: ElasticOrder<'_>,
        change: impl FnOnce(&Transaction<'_>, &mut Row) -> Result<Change, StoreError>,
    ) -> Result<Outcome, StoreError> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(outcome) = replay(&tx, &order)? {
            return Ok(outcome);
        }
        let refused = |(reason, blockers): (Refusal, Blockers)| Outcome::Refused {
            operation_id: order.operation_id.into(),
            reason,
            blockers: blockers.to_vec(),
        };
        let Some(mut row) = read(&tx)? else {
            return Ok(refused((Refusal::NotReady, Blockers::default())));
        };
        if row.admission == Admission::Retiring {
            return Ok(refused((Refusal::Retiring, Blockers::default())));
        }
        if let Err(refusal) = change(&tx, &mut row)? {
            return Ok(refused(refusal));
        }
        write(&tx, &row)?;
        let outcome = Outcome::Applied {
            operation_id: order.operation_id.into(),
            state: row.state()?,
        };
        tx.execute(
            "INSERT INTO elastic_orders (operation_id, fingerprint, outcome) VALUES (?1, ?2, ?3)",
            params![
                order.operation_id,
                order.fingerprint,
                serde_json::to_string(&outcome)?
            ],
        )?;
        tx.commit()?;
        Ok(outcome)
    }

    pub fn close_elastic(
        &mut self,
        order: ElasticOrder<'_>,
        epoch: u64,
    ) -> Result<Outcome, StoreError> {
        self.change_elastic(order, |_, row| {
            if row.epoch != epoch {
                return Ok(refuse(Refusal::EpochChanged));
            }
            if row.admission == Admission::Closed {
                return Ok(refuse(Refusal::WrongState));
            }
            row.admission = Admission::Closed;
            row.epoch += 1;
            row.receipt = None;
            Ok(Ok(()))
        })
    }

    /// The first opening also needs everything the checks created to be gone.
    /// `unlock` lets the node take work again. It runs last, so a refused order
    /// leaves the node as it was.
    pub fn open_elastic(
        &mut self,
        order: ElasticOrder<'_>,
        epoch: u64,
        census: &ElasticCensus,
        unlock: impl FnOnce() -> bool,
    ) -> Result<Outcome, StoreError> {
        self.change_elastic(order, |tx, row| {
            if row.epoch != epoch {
                return Ok(refuse(Refusal::EpochChanged));
            }
            if row.admission == Admission::Open {
                return Ok(refuse(Refusal::WrongState));
            }
            let now_ms = clock(tx)?;
            let fenced: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM admission_control
                 WHERE teardown_fence_token IS NOT NULL
                   AND (teardown_destroy_started = 1 OR teardown_fence_expires_at_ms > ?1))",
                [i64::try_from(now_ms).map_err(|_| StoreError::Timestamp)?],
                |row| row.get(0),
            )?;
            if census.witness.node_instance.is_none()
                || fenced
                || row
                    .lease_deadline_ms
                    .is_some_and(|deadline| deadline <= now_ms)
            {
                return Ok(refuse(Refusal::NotReady));
            }
            if !row.opened {
                let blockers = catalog_blockers(tx, census, now_ms)?;
                if !blockers.is_empty() {
                    return Ok(Err((Refusal::NotEmpty, blockers)));
                }
            }
            if !unlock() {
                return Ok(refuse(Refusal::NotReady));
            }
            row.admission = Admission::Open;
            row.epoch += 1;
            row.opened = true;
            row.receipt = None;
            Ok(Ok(()))
        })
    }

    /// Permanent. Needs the newest receipt of this epoch and repeats its check
    /// in the same transaction that commits the change.
    ///
    /// `census` was taken earlier and only avoids locking a node that is in
    /// use. `lock` takes the one that counts: when it finds nothing, the node
    /// has stopped accepting work. This transaction keeps every other writer
    /// out, so the catalog and the node are both still empty when it commits.
    pub fn retire_elastic(
        &mut self,
        order: ElasticOrder<'_>,
        epoch: u64,
        receipt: &ReceiptRef,
        census: &ElasticCensus,
        lock: impl FnOnce() -> Option<ElasticCensus>,
    ) -> Result<Outcome, StoreError> {
        self.change_elastic(order, |tx, row| {
            if row.epoch != epoch {
                return Ok(refuse(Refusal::EpochChanged));
            }
            if row.admission != Admission::Closed {
                return Ok(refuse(Refusal::WrongState));
            }
            let now_ms = clock(tx)?;
            let saved: Option<SavedReceipt> = row
                .receipt
                .as_deref()
                .map(serde_json::from_str)
                .transpose()?;
            if !saved.is_some_and(|saved| {
                saved.empty
                    && saved.epoch == epoch
                    && saved.receipt == *receipt
                    && saved.witness == census.witness
                    && saved.expires_at_ms > now_ms
            }) {
                return Ok(refuse(Refusal::ReceiptStale));
            }
            let blockers = catalog_blockers(tx, census, now_ms)?;
            if !blockers.is_empty() {
                return Ok(Err((Refusal::NotEmpty, blockers)));
            }
            let Some(locked) = lock() else {
                return Ok(refuse(Refusal::NotReady));
            };
            let blockers = catalog_blockers(tx, &locked, clock(tx)?)?;
            if !blockers.is_empty() {
                return Ok(Err((Refusal::NotEmpty, blockers)));
            }
            if locked.witness != census.witness {
                return Ok(refuse(Refusal::ReceiptStale));
            }
            row.admission = Admission::Retiring;
            Ok(Ok(()))
        })
    }

    /// Returns nothing when `epoch` is not the current one. The number is used
    /// up even if the caller never sees the receipt.
    pub fn issue_elastic_receipt(
        &mut self,
        epoch: u64,
        nonce: &str,
        expires_at_ms: u64,
        census: &ElasticCensus,
    ) -> Result<Option<ElasticReceipt>, StoreError> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(mut row) = read(&tx)?.filter(|row| row.epoch == epoch) else {
            return Ok(None);
        };
        let mut blockers = catalog_blockers(&tx, census, clock(&tx)?)?;
        if !matches!(row.admission, Admission::Closed | Admission::Retiring) {
            blockers.add(BlockReason::AdmissionOpen, 1);
        }
        row.sequence += 1;
        row.receipt = Some(serde_json::to_string(&SavedReceipt {
            witness: census.witness,
            epoch,
            receipt: ReceiptRef {
                nonce: nonce.into(),
                sequence: row.sequence,
            },
            expires_at_ms,
            empty: blockers.is_empty(),
        })?);
        write(&tx, &row)?;
        tx.commit()?;
        Ok(Some(ElasticReceipt {
            admission: row.admission,
            epoch,
            sequence: row.sequence,
            blockers,
        }))
    }
}

fn replay(db: &Connection, order: &ElasticOrder<'_>) -> Result<Option<Outcome>, StoreError> {
    if !installed(db)? {
        return Ok(None);
    }
    let saved: Option<(Vec<u8>, String)> = db
        .query_row(
            "SELECT fingerprint, outcome FROM elastic_orders WHERE operation_id = ?1",
            [order.operation_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    Ok(match saved {
        None => None,
        Some((fingerprint, outcome)) if fingerprint == order.fingerprint => {
            Some(serde_json::from_str(&outcome)?)
        }
        Some(_) => Some(Outcome::Refused {
            operation_id: order.operation_id.into(),
            reason: Refusal::OperationConflict,
            blockers: Vec::new(),
        }),
    })
}

#[cfg(test)]
mod tests;
