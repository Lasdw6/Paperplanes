//! SQLite persistence for the self-hosted runtime.

use pp_api::{
    CapacityDetails, CapacityScope, Node, NodeState, ProfileInfo, Sandbox, SandboxState, Template,
};
use pp_profile::Profile;
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Params, Row, TransactionBehavior, params, types::Type,
};
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use thiserror::Error;
use uuid::Uuid;

const SCHEMA_VERSION: u32 = 2;
const IDEMPOTENCY_TTL_MS: u64 = 24 * 60 * 60 * 1_000;
const SANDBOX_COLUMNS: &str = "id, profile_id, template_id, node_id, state, labels, created_at_ms";
const BUSY_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Error)]
pub enum StoreError {
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("cannot lock the SQLite state for exclusive server use: {0}")]
    Locked(#[source] std::fs::TryLockError),
    #[error("unsupported SQLite schema version {0}")]
    UnsupportedVersion(u32),
    #[error("SQLite did not enable WAL mode (journal mode is {0})")]
    JournalMode(String),
    #[error("workload profile {0} has changed; use a new profile ID for a new definition")]
    ProfileChanged(String),
    #[error("sandbox timestamp exceeds SQLite integer range")]
    Timestamp,
    #[error("sandbox {0} is missing or already deleted")]
    SandboxMissing(Uuid),
    #[error("sandbox capacity reached")]
    Capacity(CapacityDetails),
}

pub enum Reservation {
    New { commit: Duration },
    Existing(ExistingReservation),
}

pub enum ExistingReservation {
    Replay(Sandbox),
    Pending(Uuid),
    KeyConflict,
}

pub struct PreparedReservation<'a> {
    sandbox: &'a Sandbox,
    labels: String,
    timestamp: i64,
}

impl<'a> PreparedReservation<'a> {
    pub fn new(sandbox: &'a Sandbox) -> Result<Self, StoreError> {
        Ok(Self {
            sandbox,
            labels: serde_json::to_string(&sandbox.labels)?,
            timestamp: i64::try_from(sandbox.created_at_ms).map_err(|_| StoreError::Timestamp)?,
        })
    }

    fn key_cutoff(&self) -> i64 {
        self.timestamp - IDEMPOTENCY_TTL_MS as i64
    }
}

pub struct Store {
    db: Connection,
    account_id: String,
    file: Option<Arc<DatabaseFile>>,
}

struct DatabaseFile {
    path: PathBuf,
    _lock: File,
}

impl Store {
    pub fn open(path: &Path, account_id: &str) -> Result<Self, StoreError> {
        let mut lock_path = path.as_os_str().to_os_string();
        lock_path.push(".lock");
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(lock_path)?;
        lock.try_lock().map_err(StoreError::Locked)?;
        let path = std::path::absolute(path)?;
        let db = Connection::open(&path)?;
        db.busy_timeout(BUSY_TIMEOUT)?;
        let journal: String =
            db.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))?;
        if journal != "wal" {
            return Err(StoreError::JournalMode(journal));
        }
        // A committed claim or readiness update must survive a host crash.
        db.pragma_update(None, "synchronous", "FULL")?;
        Self::initialize(
            db,
            account_id,
            Some(Arc::new(DatabaseFile { path, _lock: lock })),
        )
    }

    pub fn in_memory(account_id: &str) -> Result<Self, StoreError> {
        Self::initialize(Connection::open_in_memory()?, account_id, None)
    }

    fn initialize(
        mut db: Connection,
        account_id: &str,
        file: Option<Arc<DatabaseFile>>,
    ) -> Result<Self, StoreError> {
        db.pragma_update(None, "foreign_keys", true)?;
        let version = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
        match version {
            0 | 1 => {
                let tx = db.transaction()?;
                if version == 0 {
                    tx.execute_batch(include_str!("../migrations/0001_initial.sql"))?;
                }
                tx.execute_batch(include_str!("../migrations/0002_admission.sql"))?;
                tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
                tx.commit()?;
            }
            SCHEMA_VERSION => {}
            _ => return Err(StoreError::UnsupportedVersion(version)),
        }
        Ok(Self {
            db,
            account_id: account_id.to_owned(),
            file,
        })
    }

    /// Opens a reader on the same WAL while retaining the exclusive server lock.
    pub fn open_reader(&self) -> Result<Option<Self>, StoreError> {
        let Some(file) = &self.file else {
            return Ok(None);
        };
        let db = Connection::open_with_flags(&file.path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        db.busy_timeout(BUSY_TIMEOUT)?;
        Ok(Some(Self {
            db,
            account_id: self.account_id.clone(),
            file: Some(Arc::clone(file)),
        }))
    }

    pub fn register_catalog(
        &mut self,
        profiles: &[Profile],
        node: &Node,
    ) -> Result<(), StoreError> {
        let account_id = &self.account_id;
        let tx = self.db.transaction()?;
        tx.execute(
            "INSERT INTO nodes (account_id, id, protocol_version) VALUES (?1, ?2, ?3)
             ON CONFLICT (account_id, id) DO UPDATE SET protocol_version = excluded.protocol_version",
            params![account_id, node.id, node.protocol_version],
        )?;
        for profile in profiles {
            let existing: Option<String> = tx
                .query_row(
                    "SELECT definition FROM profiles WHERE account_id = ?1 AND id = ?2",
                    params![account_id, profile.id],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(existing) = existing {
                if &serde_json::from_str::<Profile>(&existing)? != profile {
                    return Err(StoreError::ProfileChanged(profile.id.clone()));
                }
                continue;
            }

            tx.execute(
                "INSERT INTO templates (account_id, id, image_ref, kernel_ref) VALUES (?1, ?2, ?3, ?4)",
                params![account_id, profile.id, profile.guest.image_ref, profile.guest.kernel_ref],
            )?;
            tx.execute(
                "INSERT INTO profiles (account_id, id, template_id, definition) VALUES (?1, ?2, ?2, ?3)",
                params![account_id, profile.id, serde_json::to_string(profile)?],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn profile_definitions(&self) -> Result<Vec<Profile>, StoreError> {
        let definitions: Vec<String> = self.list(
            "SELECT definition FROM profiles WHERE account_id = ?1",
            |row| row.get(0),
        )?;
        Ok(definitions
            .iter()
            .map(|value| serde_json::from_str(value))
            .collect::<Result<_, _>>()?)
    }

    pub fn profiles(&self) -> Result<Vec<ProfileInfo>, StoreError> {
        self.list(
            "SELECT id, template_id FROM profiles WHERE account_id = ?1 ORDER BY id",
            profile_row,
        )
    }

    pub fn profile(&self, id: &str) -> Result<Option<ProfileInfo>, StoreError> {
        self.find(
            "SELECT id, template_id FROM profiles WHERE account_id = ?1 AND id = ?2",
            id,
            profile_row,
        )
    }

    pub fn templates(&self) -> Result<Vec<Template>, StoreError> {
        self.list(
            "SELECT id, image_ref, kernel_ref FROM templates WHERE account_id = ?1 ORDER BY id",
            template_row,
        )
    }

    pub fn template(&self, id: &str) -> Result<Option<Template>, StoreError> {
        self.find(
            "SELECT id, image_ref, kernel_ref FROM templates WHERE account_id = ?1 AND id = ?2",
            id,
            template_row,
        )
    }

    pub fn nodes(&self) -> Result<Vec<Node>, StoreError> {
        self.list(
            "SELECT id, protocol_version FROM nodes WHERE account_id = ?1 ORDER BY id",
            node_row,
        )
    }

    pub fn node(&self, id: &str) -> Result<Option<Node>, StoreError> {
        self.find(
            "SELECT id, protocol_version FROM nodes WHERE account_id = ?1 AND id = ?2",
            id,
            node_row,
        )
    }

    pub fn idempotent_reservation(
        &self,
        request: &PreparedReservation<'_>,
        key: &str,
    ) -> Result<Option<ExistingReservation>, StoreError> {
        idempotent_reservation(&self.db, &self.account_id, request, key)
    }

    pub fn reserve_sandbox(
        &mut self,
        request: &PreparedReservation<'_>,
        key: Option<&str>,
        max_per_node: u32,
        max_sandboxes: u32,
    ) -> Result<Reservation, StoreError> {
        let sandbox = request.sandbox;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        // The read connection may have missed a concurrent claim. Check
        // again under the same transaction as capacity and the insert.
        if let Some(key) = key
            && let Some(previous) = idempotent_reservation(&tx, &self.account_id, request, key)?
        {
            return Ok(Reservation::Existing(previous));
        }

        // Both counts use the capacity index and include pending reservations.
        // The server cap counts every account in this database.
        let (total, on_node): (u32, u32) = tx
            .prepare_cached(
                "SELECT
                    (SELECT count(*) FROM sandboxes WHERE deleted = 0),
                    (SELECT count(*) FROM sandboxes
                     WHERE deleted = 0 AND account_id = ?1 AND node_id = ?2 AND profile_id = ?3)",
            )?
            .query_row(
                params![self.account_id, sandbox.node_id, sandbox.profile_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
        let capacity = if total >= max_sandboxes {
            Some(CapacityDetails {
                scope: CapacityScope::Server,
                limit: max_sandboxes,
                current: total,
            })
        } else if on_node >= max_per_node {
            Some(CapacityDetails {
                scope: CapacityScope::Profile,
                limit: max_per_node,
                current: on_node,
            })
        } else {
            None
        };
        if let Some(details) = capacity {
            return Err(StoreError::Capacity(details));
        }
        if let Some(key) = key {
            // Only reclaim this key here. Maintenance sweeps other expired keys.
            tx.prepare_cached(
                "UPDATE sandboxes SET idempotency_key = NULL
                 WHERE account_id = ?1 AND idempotency_key = ?2 AND created_at_ms <= ?3",
            )?
            .execute(params![self.account_id, key, request.key_cutoff()])?;
        }
        tx.prepare_cached(
            "INSERT INTO sandboxes (
                account_id, id, profile_id, template_id, node_id, state, labels, created_at_ms,
                idempotency_key, ready
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0)",
        )?
        .execute(params![
            self.account_id,
            sandbox.id,
            sandbox.profile_id,
            sandbox.template_id,
            sandbox.node_id,
            sandbox_state_name(sandbox.state),
            request.labels,
            request.timestamp,
            key,
        ])?;
        let started = Instant::now();
        tx.commit()?;
        Ok(Reservation::New {
            commit: started.elapsed(),
        })
    }

    pub fn finish_reservation(&self, id: Uuid) -> Result<(), StoreError> {
        self.update_sandbox(
            id,
            "UPDATE sandboxes SET ready = 1 WHERE account_id = ?1 AND id = ?2 AND ready = 0",
            params![self.account_id, id],
        )
    }

    /// Reads a claim and its readiness, including completed claims later deleted.
    pub fn reservation_result(&self, id: Uuid) -> Result<Option<(Sandbox, bool)>, StoreError> {
        self.find(
            &format!(
                "SELECT {SANDBOX_COLUMNS}, ready FROM sandboxes WHERE account_id = ?1 AND id = ?2"
            ),
            id,
            |row| Ok((sandbox_row(row)?, row.get(7)?)),
        )
    }

    pub fn cancel_reservation(&self, id: Uuid) -> Result<(), StoreError> {
        self.update_sandbox(
            id,
            "DELETE FROM sandboxes WHERE account_id = ?1 AND id = ?2 AND ready = 0",
            params![self.account_id, id],
        )
    }

    pub fn pending_sandboxes(&self) -> Result<Vec<Sandbox>, StoreError> {
        self.list(
            &format!("SELECT {SANDBOX_COLUMNS} FROM sandboxes WHERE account_id = ?1 AND ready = 0"),
            sandbox_row,
        )
    }

    pub fn purge_expired_keys(&self, now_ms: u64) -> Result<(), StoreError> {
        expire_keys(&self.db, &self.account_id, now_ms)?;
        Ok(())
    }

    pub fn sandboxes(&self) -> Result<Vec<Sandbox>, StoreError> {
        self.list(
            &format!(
                "SELECT {SANDBOX_COLUMNS} FROM sandboxes
                      WHERE account_id = ?1 AND deleted = 0 AND ready = 1 ORDER BY created_at_ms, id"
            ),
            sandbox_row,
        )
    }

    /// Returns the last sandbox representation and whether it was deleted.
    pub fn sandbox(&self, id: Uuid) -> Result<Option<(Sandbox, bool)>, StoreError> {
        self.find(
            &format!(
                "SELECT {SANDBOX_COLUMNS}, deleted FROM sandboxes
                      WHERE account_id = ?1 AND id = ?2 AND ready = 1"
            ),
            id,
            |row| Ok((sandbox_row(row)?, row.get(7)?)),
        )
    }

    pub fn update_sandbox_state(&self, id: Uuid, state: SandboxState) -> Result<(), StoreError> {
        self.update_sandbox(
            id,
            "UPDATE sandboxes SET state = ?3 WHERE account_id = ?1 AND id = ?2 AND deleted = 0",
            params![self.account_id, id, sandbox_state_name(state)],
        )
    }

    pub fn mark_sandbox_deleted(&self, id: Uuid) -> Result<(), StoreError> {
        self.update_sandbox(
            id,
            "UPDATE sandboxes SET deleted = 1 WHERE account_id = ?1 AND id = ?2 AND deleted = 0",
            params![self.account_id, id],
        )
    }

    fn update_sandbox(&self, id: Uuid, sql: &str, params: impl Params) -> Result<(), StoreError> {
        if self.db.prepare_cached(sql)?.execute(params)? == 0 {
            return Err(StoreError::SandboxMissing(id));
        }
        Ok(())
    }

    fn find<T>(
        &self,
        sql: &str,
        id: impl rusqlite::ToSql,
        map: impl FnOnce(&Row<'_>) -> rusqlite::Result<T>,
    ) -> Result<Option<T>, StoreError> {
        Ok(self
            .db
            .prepare_cached(sql)?
            .query_row(params![self.account_id, id], map)
            .optional()?)
    }

    fn list<T>(
        &self,
        sql: &str,
        map: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
    ) -> Result<Vec<T>, StoreError> {
        let mut statement = self.db.prepare_cached(sql)?;
        let rows = statement.query_map([&self.account_id], map)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }
}

fn idempotent_reservation(
    db: &Connection,
    account_id: &str,
    request: &PreparedReservation<'_>,
    key: &str,
) -> Result<Option<ExistingReservation>, StoreError> {
    let previous = db
        .prepare_cached(concat!(
            "SELECT id, profile_id, template_id, node_id, state, labels, created_at_ms, ready ",
            "FROM sandboxes WHERE account_id = ?1 AND idempotency_key = ?2 AND created_at_ms > ?3"
        ))?
        .query_row(params![account_id, key, request.key_cutoff()], |row| {
            Ok((sandbox_row(row)?, row.get::<_, bool>(7)?))
        })
        .optional()?;
    Ok(previous.map(|(mut original, ready)| {
        if original.profile_id != request.sandbox.profile_id
            || original.labels != request.sandbox.labels
        {
            return ExistingReservation::KeyConflict;
        }
        original.state = SandboxState::Running;
        if ready {
            ExistingReservation::Replay(original)
        } else {
            ExistingReservation::Pending(original.id)
        }
    }))
}

fn expire_keys(db: &Connection, account_id: &str, now_ms: u64) -> Result<(), StoreError> {
    if let Some(cutoff) = now_ms.checked_sub(IDEMPOTENCY_TTL_MS) {
        db.prepare_cached(
            "UPDATE sandboxes SET idempotency_key = NULL
             WHERE account_id = ?1 AND idempotency_key IS NOT NULL AND created_at_ms <= ?2",
        )?
        .execute(params![
            account_id,
            i64::try_from(cutoff).map_err(|_| StoreError::Timestamp)?
        ])?;
    }
    Ok(())
}

fn sandbox_state_name(state: SandboxState) -> &'static str {
    match state {
        SandboxState::Running => "running",
        SandboxState::Paused => "paused",
    }
}

fn sandbox_row(row: &Row<'_>) -> rusqlite::Result<Sandbox> {
    let state = match row.get_ref(4)?.as_str()? {
        "running" => SandboxState::Running,
        "paused" => SandboxState::Paused,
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

fn profile_row(row: &Row<'_>) -> rusqlite::Result<ProfileInfo> {
    Ok(ProfileInfo {
        id: row.get(0)?,
        template_id: row.get(1)?,
        schema_version: pp_profile::SCHEMA_VERSION.into(),
    })
}

fn template_row(row: &Row<'_>) -> rusqlite::Result<Template> {
    Ok(Template {
        id: row.get(0)?,
        image_ref: row.get(1)?,
        kernel_ref: row.get(2)?,
    })
}

fn node_row(row: &Row<'_>) -> rusqlite::Result<Node> {
    Ok(Node {
        id: row.get(0)?,
        state: NodeState::Ready,
        protocol_version: row.get(1)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_accepts_profiles_registered_with_legacy_admission_fields() {
        let mut store = Store::in_memory("legacy-profile").unwrap();
        let profiles = pp_profile::built_in_profiles().unwrap();
        let profile = &profiles[0];
        let node = Node {
            id: "node".into(),
            protocol_version: pp_api::NODE_PROTOCOL_VERSION.into(),
            state: NodeState::Ready,
        };
        store.register_catalog(&profiles, &node).unwrap();
        let mut legacy = serde_json::to_value(profile).unwrap();
        legacy["admission"]["launch_concurrency"] = 4.into();
        store
            .db
            .execute(
                "UPDATE profiles SET definition = ?1 WHERE account_id = ?2 AND id = ?3",
                params![legacy.to_string(), store.account_id, profile.id],
            )
            .unwrap();
        store.register_catalog(&profiles, &node).unwrap();
        assert!(store.profile_definitions().unwrap().contains(profile));
    }

    #[test]
    fn idempotency_key_replays_including_deleted_rows_until_24_hours() {
        let mut store = Store::in_memory("ttl").unwrap();
        let profile = pp_profile::built_in_profiles().unwrap().remove(0);
        let node = Node {
            id: "node".into(),
            protocol_version: pp_api::NODE_PROTOCOL_VERSION.into(),
            state: NodeState::Ready,
        };
        let original = Sandbox {
            id: Uuid::new_v4(),
            profile_id: profile.id.clone(),
            template_id: profile.id.clone(),
            node_id: node.id.clone(),
            state: SandboxState::Running,
            labels: Default::default(),
            created_at_ms: IDEMPOTENCY_TTL_MS,
        };
        store.register_catalog(&[profile], &node).unwrap();
        let mut reserve = |sandbox: &Sandbox| {
            store.reserve_sandbox(
                &PreparedReservation::new(sandbox).unwrap(),
                Some("key"),
                10,
                10,
            )
        };
        assert!(matches!(
            reserve(&original).unwrap(),
            Reservation::New { .. }
        ));
        store.finish_reservation(original.id).unwrap();
        store.mark_sandbox_deleted(original.id).unwrap();
        let mut retry = Sandbox {
            id: Uuid::new_v4(),
            created_at_ms: original.created_at_ms + IDEMPOTENCY_TTL_MS - 1,
            ..original.clone()
        };
        assert!(matches!(
            store.reserve_sandbox(&PreparedReservation::new(&retry).unwrap(), Some("key"), 10, 10).unwrap(),
            Reservation::Existing(ExistingReservation::Replay(sandbox)) if sandbox == original
        ));
        retry.created_at_ms += 1;
        assert!(matches!(
            store
                .reserve_sandbox(
                    &PreparedReservation::new(&retry).unwrap(),
                    Some("key"),
                    10,
                    10
                )
                .unwrap(),
            Reservation::New { .. }
        ));
    }
}
