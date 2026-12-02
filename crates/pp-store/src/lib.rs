//! SQLite persistence for the self-hosted runtime.

use pp_api::{Node, NodeState, ProfileInfo, Sandbox, SandboxState, Template};
use pp_profile::Profile;
use rusqlite::{Connection, OptionalExtension, Params, Row, params, types::Type};
use std::fs::{File, OpenOptions};
use std::path::Path;
use thiserror::Error;
use uuid::Uuid;

const SCHEMA_VERSION: u32 = 1;
const SANDBOX_COLUMNS: &str = "id, profile_id, template_id, node_id, state, labels, created_at_ms";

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
    #[error("workload profile {0} has changed; use a new profile ID for a new definition")]
    ProfileChanged(String),
    #[error("sandbox timestamp exceeds SQLite integer range")]
    Timestamp,
    #[error("sandbox {0} is missing or already deleted")]
    SandboxMissing(Uuid),
}

pub struct Store {
    db: Connection,
    account_id: String,
    _lock: Option<File>,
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
        Self::initialize(Connection::open(path)?, account_id, Some(lock))
    }

    pub fn in_memory(account_id: &str) -> Result<Self, StoreError> {
        Self::initialize(Connection::open_in_memory()?, account_id, None)
    }

    fn initialize(
        mut db: Connection,
        account_id: &str,
        lock: Option<File>,
    ) -> Result<Self, StoreError> {
        db.pragma_update(None, "foreign_keys", true)?;
        let version = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
        match version {
            0 => {
                let tx = db.transaction()?;
                tx.execute_batch(include_str!("../migrations/0001_initial.sql"))?;
                tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
                tx.commit()?;
            }
            SCHEMA_VERSION => {}
            _ => return Err(StoreError::UnsupportedVersion(version)),
        }
        Ok(Self {
            db,
            account_id: account_id.to_owned(),
            _lock: lock,
        })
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

    pub fn profile_definition(&self, id: &str) -> Result<Option<Profile>, StoreError> {
        let definition: Option<String> = self.find(
            "SELECT definition FROM profiles WHERE account_id = ?1 AND id = ?2",
            id,
            |row| row.get(0),
        )?;
        Ok(definition
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?)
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

    pub fn insert_sandbox(&self, sandbox: &Sandbox, key: Option<&str>) -> Result<(), StoreError> {
        self.db.execute(
            "INSERT INTO sandboxes (
                account_id, id, profile_id, template_id, node_id, state, labels, created_at_ms,
                idempotency_key
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                self.account_id,
                sandbox.id,
                sandbox.profile_id,
                sandbox.template_id,
                sandbox.node_id,
                sandbox_state_name(sandbox.state),
                serde_json::to_string(&sandbox.labels)?,
                i64::try_from(sandbox.created_at_ms).map_err(|_| StoreError::Timestamp)?,
                key,
            ],
        )?;
        Ok(())
    }

    pub fn sandboxes(&self) -> Result<Vec<Sandbox>, StoreError> {
        self.list(
            &format!(
                "SELECT {SANDBOX_COLUMNS} FROM sandboxes
                      WHERE account_id = ?1 AND deleted = 0 ORDER BY created_at_ms, id"
            ),
            sandbox_row,
        )
    }

    /// Returns the last sandbox representation and whether it was deleted.
    pub fn sandbox(&self, id: Uuid) -> Result<Option<(Sandbox, bool)>, StoreError> {
        self.find(
            &format!(
                "SELECT {SANDBOX_COLUMNS}, deleted FROM sandboxes
                      WHERE account_id = ?1 AND id = ?2"
            ),
            id,
            |row| Ok((sandbox_row(row)?, row.get(7)?)),
        )
    }

    pub fn sandbox_by_idempotency_key(&self, key: &str) -> Result<Option<Sandbox>, StoreError> {
        self.find(
            &format!(
                "SELECT {SANDBOX_COLUMNS} FROM sandboxes
                      WHERE account_id = ?1 AND idempotency_key = ?2"
            ),
            key,
            sandbox_row,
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
        if self.db.execute(sql, params)? == 0 {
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
            .query_row(sql, params![self.account_id, id], map)
            .optional()?)
    }

    fn list<T>(
        &self,
        sql: &str,
        map: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
    ) -> Result<Vec<T>, StoreError> {
        let mut statement = self.db.prepare(sql)?;
        let rows = statement.query_map([&self.account_id], map)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }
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
