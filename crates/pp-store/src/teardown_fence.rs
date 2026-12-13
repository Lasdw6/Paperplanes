use super::{Store, StoreError};
use pp_api::{Sandbox, SandboxState};
use rusqlite::{OptionalExtension, TransactionBehavior, params, types::Type};
pub const TEARDOWN_FENCE_MIN_LEASE_MS: u64 = 30_000;
pub const TEARDOWN_FENCE_MAX_LEASE_MS: u64 = 600_000;
type ActiveFenceRow = (Vec<u8>, String, u64, bool);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TeardownFence {
    pub token: Vec<u8>,
    pub operation_id: String,
    pub expires_at_ms: u64,
    pub destroy_started: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TeardownFenceInventory {
    pub items: Vec<Sandbox>,
}

impl Store {
    pub fn wall_clock_ms(&self) -> Result<u64, StoreError> {
        Ok(self.db.query_row(
            "SELECT CAST(unixepoch('subsec') * 1000 AS INTEGER)",
            [],
            |row| row.get::<_, i64>(0),
        )? as u64)
    }

    pub fn teardown_fence_blocks_admission(&self, now_ms: u64) -> Result<bool, StoreError> {
        let now_ms = i64::try_from(now_ms).map_err(|_| StoreError::Timestamp)?;
        Ok(self.db.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM admission_control
                WHERE teardown_fence_token IS NOT NULL
                  AND (teardown_destroy_started = 1 OR teardown_fence_expires_at_ms > ?1)
             )",
            [now_ms],
            |row| row.get(0),
        )?)
    }

    pub fn acquire_teardown_fence(
        &mut self,
        operation_id: &str,
        lease_ms: u64,
        now_ms: u64,
        token: &[u8],
    ) -> Result<(TeardownFence, TeardownFenceInventory), StoreError> {
        validate_operation_id(operation_id)?;
        validate_lease_ms(lease_ms)?;
        let expires_at_ms = now_ms.saturating_add(lease_ms);
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        clear_expired_teardown_fence_tx(&tx, now_ms)?;
        if let Some((active_token, active_operation, expires_at, destroy_started)) =
            read_teardown_fence_tx(&tx)?
        {
            if active_operation == operation_id {
                let inventory = teardown_inventory_tx(&tx, &self.account_id)?;
                if destroy_started || expires_at > now_ms {
                    tx.commit()?;
                    return Ok((
                        TeardownFence {
                            token: active_token,
                            operation_id: active_operation,
                            expires_at_ms: expires_at,
                            destroy_started,
                        },
                        inventory,
                    ));
                }
            } else if destroy_started || expires_at > now_ms {
                tx.rollback()?;
                return Err(StoreError::TeardownFence(
                    "another teardown fence is already active",
                ));
            }
        }
        write_teardown_fence_tx(&tx, token, operation_id, expires_at_ms, false)?;
        let inventory = teardown_inventory_tx(&tx, &self.account_id)?;
        tx.commit()?;
        Ok((
            TeardownFence {
                token: token.to_vec(),
                operation_id: operation_id.into(),
                expires_at_ms,
                destroy_started: false,
            },
            inventory,
        ))
    }

    pub fn renew_teardown_fence(
        &mut self,
        token: &[u8],
        lease_ms: u64,
        now_ms: u64,
    ) -> Result<TeardownFence, StoreError> {
        validate_lease_ms(lease_ms)?;
        let expires_at_ms = now_ms.saturating_add(lease_ms);
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        clear_expired_teardown_fence_tx(&tx, now_ms)?;
        let (active_token, operation_id, _, _) = read_teardown_fence_tx(&tx)?
            .ok_or(StoreError::TeardownFence("teardown fence is not active"))?;
        if active_token != token {
            return Err(StoreError::TeardownFence(
                "teardown fence token did not match",
            ));
        }
        tx.execute(
            "UPDATE admission_control SET teardown_fence_expires_at_ms = ?1 WHERE singleton = 1",
            [i64::try_from(expires_at_ms).map_err(|_| StoreError::Timestamp)?],
        )?;
        let destroy_started: i64 = tx.query_row(
            "SELECT teardown_destroy_started FROM admission_control WHERE singleton = 1",
            [],
            |row| row.get(0),
        )?;
        tx.commit()?;
        Ok(TeardownFence {
            token: active_token,
            operation_id,
            expires_at_ms,
            destroy_started: destroy_started == 1,
        })
    }

    pub fn release_teardown_fence(&mut self, token: &[u8]) -> Result<(), StoreError> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (active_token, _, _, destroy_started) = read_teardown_fence_tx(&tx)?
            .ok_or(StoreError::TeardownFence("teardown fence is not active"))?;
        if active_token != token {
            return Err(StoreError::TeardownFence(
                "teardown fence token did not match",
            ));
        }
        if destroy_started {
            return Err(StoreError::TeardownFence(
                "teardown destroy already started; fence cannot be released",
            ));
        }
        clear_teardown_fence_tx(&tx)?;
        tx.commit()?;
        Ok(())
    }

    pub fn begin_teardown_destroy(&mut self, token: &[u8], now_ms: u64) -> Result<(), StoreError> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        clear_expired_teardown_fence_tx(&tx, now_ms)?;
        let (active_token, _, _, destroy_started) = read_teardown_fence_tx(&tx)?
            .ok_or(StoreError::TeardownFence("teardown fence is not active"))?;
        if active_token != token {
            return Err(StoreError::TeardownFence(
                "teardown fence token did not match",
            ));
        }
        if !destroy_started {
            tx.execute(
                "UPDATE admission_control SET teardown_destroy_started = 1 WHERE singleton = 1",
                [],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn clear_expired_teardown_fence(&mut self, now_ms: u64) -> Result<(), StoreError> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        clear_expired_teardown_fence_tx(&tx, now_ms)?;
        tx.commit()?;
        Ok(())
    }

    pub fn active_teardown_fence(&self, now_ms: u64) -> Result<Option<TeardownFence>, StoreError> {
        self.db
            .query_row(
                "SELECT teardown_fence_token, teardown_fence_operation_id,
                        teardown_fence_expires_at_ms, teardown_destroy_started
                 FROM admission_control
                 WHERE singleton = 1 AND teardown_fence_token IS NOT NULL
                   AND (teardown_destroy_started = 1 OR teardown_fence_expires_at_ms > ?1)",
                [i64::try_from(now_ms).map_err(|_| StoreError::Timestamp)?],
                |row| {
                    Ok(TeardownFence {
                        token: row.get(0)?,
                        operation_id: row.get(1)?,
                        expires_at_ms: row.get::<_, i64>(2)? as u64,
                        destroy_started: row.get::<_, i64>(3)? == 1,
                    })
                },
            )
            .optional()
            .map_err(StoreError::from)
    }

    pub fn teardown_fence_inventory(&self) -> Result<TeardownFenceInventory, StoreError> {
        let mut statement = self.db.prepare_cached(
            "SELECT id, profile_id, template_id, node_id,
                    CASE WHEN dead = 1 THEN 'dead' ELSE state END, labels, created_at_ms
             FROM sandboxes
             WHERE account_id = ?1 AND deleted = 0",
        )?;
        let items = statement
            .query_map([&self.account_id], sandbox_inventory_row)?
            .collect::<Result<_, _>>()?;
        Ok(TeardownFenceInventory { items })
    }
}

fn validate_lease_ms(lease_ms: u64) -> Result<(), StoreError> {
    if !(TEARDOWN_FENCE_MIN_LEASE_MS..=TEARDOWN_FENCE_MAX_LEASE_MS).contains(&lease_ms) {
        return Err(StoreError::TeardownFence(
            "lease_ms is outside the supported teardown fence range",
        ));
    }
    Ok(())
}

fn validate_operation_id(operation_id: &str) -> Result<(), StoreError> {
    if operation_id.is_empty() || operation_id.len() > 128 {
        return Err(StoreError::TeardownFence("invalid teardown operation_id"));
    }
    Ok(())
}

fn read_teardown_fence_tx(
    tx: &rusqlite::Transaction<'_>,
) -> Result<Option<ActiveFenceRow>, StoreError> {
    tx.query_row(
        "SELECT teardown_fence_token, teardown_fence_operation_id,
                teardown_fence_expires_at_ms, teardown_destroy_started
         FROM admission_control
         WHERE singleton = 1 AND teardown_fence_token IS NOT NULL",
        [],
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get::<_, i64>(2)? as u64,
                row.get::<_, i64>(3)? == 1,
            ))
        },
    )
    .optional()
    .map_err(StoreError::from)
}

fn write_teardown_fence_tx(
    tx: &rusqlite::Transaction<'_>,
    token: &[u8],
    operation_id: &str,
    expires_at_ms: u64,
    destroy_started: bool,
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE admission_control
         SET teardown_fence_token = ?1, teardown_fence_operation_id = ?2,
             teardown_fence_expires_at_ms = ?3, teardown_destroy_started = ?4
         WHERE singleton = 1",
        params![
            token,
            operation_id,
            i64::try_from(expires_at_ms).map_err(|_| StoreError::Timestamp)?,
            i64::from(destroy_started)
        ],
    )?;
    Ok(())
}

fn clear_expired_teardown_fence_tx(
    tx: &rusqlite::Transaction<'_>,
    now_ms: u64,
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE admission_control
         SET teardown_fence_token = NULL, teardown_fence_operation_id = NULL,
             teardown_fence_expires_at_ms = NULL, teardown_destroy_started = 0
         WHERE singleton = 1 AND teardown_fence_token IS NOT NULL
           AND teardown_destroy_started = 0
           AND teardown_fence_expires_at_ms <= ?1",
        [i64::try_from(now_ms).map_err(|_| StoreError::Timestamp)?],
    )?;
    Ok(())
}

fn clear_teardown_fence_tx(tx: &rusqlite::Transaction<'_>) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE admission_control
         SET teardown_fence_token = NULL, teardown_fence_operation_id = NULL,
             teardown_fence_expires_at_ms = NULL, teardown_destroy_started = 0
         WHERE singleton = 1",
        [],
    )?;
    Ok(())
}

fn teardown_inventory_tx(
    tx: &rusqlite::Transaction<'_>,
    account_id: &str,
) -> Result<TeardownFenceInventory, StoreError> {
    let mut statement = tx.prepare_cached(
        "SELECT id, profile_id, template_id, node_id,
                CASE WHEN dead = 1 THEN 'dead' ELSE state END, labels, created_at_ms
         FROM sandboxes
         WHERE account_id = ?1 AND deleted = 0",
    )?;
    let items = statement
        .query_map([account_id], sandbox_inventory_row)?
        .collect::<Result<_, _>>()?;
    Ok(TeardownFenceInventory { items })
}

fn sandbox_inventory_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Sandbox> {
    let state = match row.get_ref(4)?.as_str()? {
        "running" => SandboxState::Running,
        "paused" => SandboxState::Paused,
        "dead" => SandboxState::Dead,
        _ => return Err(rusqlite::Error::InvalidQuery),
    };
    let timestamp: i64 = row.get(6)?;
    let labels = serde_json::from_str(row.get_ref(5)?.as_str()?)
        .map_err(|err| rusqlite::Error::FromSqlConversionFailure(5, Type::Text, Box::new(err)))?;
    Ok(Sandbox {
        id: row.get(0)?,
        profile_id: row.get(1)?,
        template_id: row.get(2)?,
        node_id: row.get(3)?,
        state,
        labels,
        created_at_ms: u64::try_from(timestamp)
            .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(6, timestamp))?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PreparedReservation, ReservationWrite};
    use pp_api::{Node, NodeState, SandboxState};
    use pp_profile::built_in_profiles;
    use std::collections::BTreeMap;
    use uuid::Uuid;

    #[test]
    fn same_operation_reacquire_preserves_destroy_started() {
        let mut store = Store::in_memory("fence-idempotent").unwrap();
        let now_ms = store.wall_clock_ms().unwrap();
        let token = Uuid::new_v4().as_bytes().to_vec();
        let retry = Uuid::new_v4().as_bytes().to_vec();
        let (fence, _) = store
            .acquire_teardown_fence("fleet-op-5", 120_000, now_ms, &token)
            .unwrap();
        store.begin_teardown_destroy(&fence.token, now_ms).unwrap();
        let (again, _) = store
            .acquire_teardown_fence("fleet-op-5", 120_000, now_ms + 120_001, &retry)
            .unwrap();
        assert_eq!(again.token, token);
        assert!(again.destroy_started);
    }

    #[test]
    fn expired_pending_fence_can_be_reacquired_by_the_same_operation() {
        let mut store = Store::in_memory("fence-expired").unwrap();
        let now = store.wall_clock_ms().unwrap();
        let (first, _) = store
            .acquire_teardown_fence("first", 30_000, now, b"old")
            .unwrap();
        let (live, _) = store
            .acquire_teardown_fence("first", 30_000, now + 1, b"new")
            .unwrap();
        assert_eq!(live.token, first.token);
        let (expired, _) = store
            .acquire_teardown_fence("first", 30_000, now + 30_001, b"new")
            .unwrap();
        assert_eq!(expired.token, b"new");
        assert!(!expired.destroy_started);
    }

    #[test]
    fn another_operation_cannot_replace_a_live_or_started_fence() {
        let mut store = Store::in_memory("fence-competing").unwrap();
        let now = store.wall_clock_ms().unwrap();
        store
            .acquire_teardown_fence("first", 30_000, now, b"old")
            .unwrap();
        assert!(
            store
                .acquire_teardown_fence("second", 30_000, now + 1, b"other")
                .is_err()
        );
        store.begin_teardown_destroy(b"old", now + 2).unwrap();
        assert!(
            store
                .acquire_teardown_fence("second", 30_000, now + 30_001, b"other")
                .is_err()
        );
    }

    #[test]
    fn expired_started_fence_survives_cleanup_and_refuses_release() {
        let mut store = Store::in_memory("fence-cleanup").unwrap();
        let now = store.wall_clock_ms().unwrap();
        store
            .acquire_teardown_fence("first", 30_000, now, b"old")
            .unwrap();
        store.begin_teardown_destroy(b"old", now + 1).unwrap();
        let later = now + 30_001;
        store.clear_expired_teardown_fence(later).unwrap();
        assert!(store.teardown_fence_blocks_admission(later).unwrap());
        assert!(store.release_teardown_fence(b"old").is_err());
        assert!(
            store
                .active_teardown_fence(later)
                .unwrap()
                .unwrap()
                .destroy_started
        );
    }

    #[test]
    fn protection_change_is_rejected_while_teardown_fence_is_active() {
        let mut store = Store::in_memory("fence-protect").unwrap();
        let profiles = built_in_profiles().unwrap();
        let node = Node {
            id: "node".into(),
            protocol_version: pp_api::NODE_PROTOCOL_VERSION.into(),
            state: NodeState::Ready,
        };
        store.register_catalog(&profiles, &node).unwrap();
        let sandbox = Sandbox {
            id: Uuid::new_v4(),
            profile_id: "agent".into(),
            template_id: "agent".into(),
            node_id: node.id,
            state: SandboxState::Running,
            labels: Default::default(),
            created_at_ms: 1,
        };
        store
            .reserve_sandbox(&PreparedReservation::new(&sandbox).unwrap(), None, 4, 4)
            .unwrap();
        store
            .write_reservations([ReservationWrite::Ready(sandbox.id)])
            .unwrap();
        let now_ms = store.wall_clock_ms().unwrap();
        let token = Uuid::new_v4().as_bytes().to_vec();
        store
            .acquire_teardown_fence("fleet-op-2", 120_000, now_ms, &token)
            .unwrap();
        let labels =
            serde_json::to_string(&BTreeMap::from([("ppr.ignore".to_string(), String::new())]))
                .unwrap();
        let error = store
            .db
            .execute(
                "UPDATE sandboxes SET labels = ?1 WHERE id = ?2",
                params![labels, sandbox.id],
            )
            .unwrap_err();
        assert!(
            matches!(error, rusqlite::Error::SqliteFailure(_, Some(message)) if message == "teardown_fence")
        );
    }
}
