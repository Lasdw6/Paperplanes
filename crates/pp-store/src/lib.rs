//! SQLite persistence for the self-hosted runtime.

mod boot_confirmation;
mod elastic;
pub use elastic::{ElasticCensus, ElasticOrder, ElasticReceipt, ElasticWitness};
mod hosted;
mod hosted_data;
mod hosted_placement;
pub use hosted_placement::PlacementAdmission;
mod hosted_types;
mod teardown_fence;
mod wake_commands;
pub use hosted::{
    BackupRetirement, HostedAdmission, HostedCapacityUsage, HostedDisk, HostedLeaseChange,
    HostedLimits, HostedMutation, HostedReceipt, HostedRecord,
};
pub use hosted_data::{JournalUpdate, NonceUse, OrderSigner, ProofUse};
pub use hosted_types::{HostedTypeAdmission, HostedTypeState, HostedTypeUpdate, HostedTypeVersion};
pub use teardown_fence::{
    TEARDOWN_FENCE_MAX_LEASE_MS, TEARDOWN_FENCE_MIN_LEASE_MS, TeardownFence, TeardownFenceInventory,
};

use pp_api::{
    CapacityDetails, CapacityScope, Node, NodeState, ProfileInfo, Sandbox, SandboxState, Template,
};
use pp_profile::{OnWake, Profile, SleepPolicy};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Params, Row, TransactionBehavior, params, types::Type,
};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use thiserror::Error;
use uuid::Uuid;

pub const SCHEMA_VERSION: u32 = 16;

pub struct IdleSleepCandidate {
    pub policy: pp_profile::SleepPolicy,
    pub eligible: bool,
    pub hosted: bool,
    pub lease_cutoff_ms: Option<u64>,
}

pub struct BackupCandidate {
    pub account: Option<String>,
    pub paused_at_ms: Option<u64>,
}
const IDEMPOTENCY_TTL_MS: u64 = 24 * 60 * 60 * 1_000;
const SANDBOX_COLUMNS: &str = "id, profile_id, template_id, node_id,     CASE WHEN dead = 1 THEN 'dead' ELSE state END, labels, created_at_ms";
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
    #[error("SQLite quick_check failed: {0}")]
    Integrity(String),
    #[error("workload profile {0} has changed; use a new profile ID for a new definition")]
    ProfileChanged(String),
    #[error(transparent)]
    InvalidVcpu(#[from] pp_profile::InvalidVcpu),
    #[error("sandbox timestamp exceeds SQLite integer range")]
    Timestamp,
    #[error("sandbox {0} is missing or already deleted")]
    SandboxMissing(Uuid),
    #[error("sandbox capacity reached")]
    Capacity(CapacityDetails),
    #[error("teardown admission fence: {0}")]
    TeardownFence(&'static str),
    #[error("hosted admissions are draining")]
    HostedDraining,
    #[error("hosted placement conflicts with local state")]
    PlacementConflict,
    #[error("hosted sandbox type catalog is full")]
    TooManyHostedTypes,
}

impl StoreError {
    pub fn storage_unavailable(&self) -> bool {
        use rusqlite::ErrorCode;

        matches!(self, Self::Io(_) | Self::Integrity(_))
            || matches!(
                self,
                Self::Sqlite(rusqlite::Error::SqliteFailure(error, _))
                    if matches!(
                        error.code,
                        ErrorCode::SystemIoFailure | ErrorCode::ReadOnly | ErrorCode::DiskFull
                            | ErrorCode::CannotOpen | ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase
                            | ErrorCode::FileLockingProtocolFailed | ErrorCode::PermissionDenied
                    )
            )
    }
}

pub enum Reservation {
    New,
    Existing(ExistingReservation),
}

pub enum ExistingReservation {
    Replay(Sandbox),
    Pending(Uuid),
    KeyConflict,
}

pub enum ReservationWrite<'a> {
    Reserve {
        request: &'a PreparedReservation,
        key: Option<&'a str>,
        max_per_node: u32,
        max_sandboxes: u32,
    },
    Ready(Uuid),
}

pub enum ReservationWriteResult {
    Reserve(Reservation),
    Ready,
}

pub struct CommittedReservations {
    pub results: Vec<Result<ReservationWriteResult, StoreError>>,
    pub begin_wait: Duration,
    pub commit: Duration,
}

pub struct PreparedReservation {
    sandbox: Sandbox,
    labels: String,
    timestamp: i64,
    on_wake: Option<OnWake>,
    type_sleep: Option<TypeSleep>,
}

/// How the sandboxes of one type sleep and wake.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TypeSleep {
    /// `None` never sleeps.
    pub policy: Option<SleepPolicy>,
    pub keep_memory: bool,
    pub on_wake: Option<OnWake>,
}

impl PreparedReservation {
    pub fn new(sandbox: &Sandbox) -> Result<Self, StoreError> {
        Ok(Self {
            sandbox: sandbox.clone(),
            labels: serde_json::to_string(&sandbox.labels)?,
            timestamp: i64::try_from(sandbox.created_at_ms).map_err(|_| StoreError::Timestamp)?,
            on_wake: None,
            type_sleep: None,
        })
    }

    /// Replaces everything that the profile says about sleep.
    pub fn with_type_sleep(mut self, sleep: Option<TypeSleep>) -> Self {
        self.type_sleep = sleep;
        self
    }

    /// Replaces the profile's `on_wake` command for this sandbox.
    pub fn with_on_wake(mut self, on_wake: Option<OnWake>) -> Self {
        self.on_wake = on_wake;
        self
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
    lock: File,
    lock_path: PathBuf,
    db_metadata: std::fs::Metadata,
}

impl Drop for DatabaseFile {
    fn drop(&mut self) {
        // A concurrent fork can temporarily inherit the open file description.
        // Release the lock explicitly when the last runtime connection closes.
        let _ = self.lock.unlock();
    }
}

impl DatabaseFile {
    fn verify_identity(&self) -> Result<(), StoreError> {
        let current = std::fs::metadata(&self.lock_path)?;
        let held = self.lock.metadata()?;
        let current_db = std::fs::metadata(&self.path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if (current.dev(), current.ino()) != (held.dev(), held.ino()) {
                return Err(std::io::Error::other("SQLite state lock has been replaced").into());
            }
            if (current_db.dev(), current_db.ino())
                != (self.db_metadata.dev(), self.db_metadata.ino())
            {
                return Err(
                    std::io::Error::other("SQLite state database has been replaced").into(),
                );
            }
        }
        #[cfg(not(unix))]
        let _ = (current, held, current_db, &self.db_metadata);
        Ok(())
    }
}

impl Store {
    pub fn open(path: &Path, account_id: &str) -> Result<Self, StoreError> {
        Self::open_inner(path, account_id, false)
    }

    /// Validate the database under the exclusive state lock before initializing the writer.
    pub fn open_checked(path: &Path, account_id: &str) -> Result<Self, StoreError> {
        Self::open_inner(path, account_id, true)
    }

    fn open_inner(path: &Path, account_id: &str, check: bool) -> Result<Self, StoreError> {
        let path = std::path::absolute(path)?;
        let mut lock_path = path.as_os_str().to_os_string();
        lock_path.push(".lock");
        let lock_path = PathBuf::from(lock_path);
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)?;
        lock.try_lock().map_err(StoreError::Locked)?;
        let db = Connection::open(&path)?;
        if check {
            Self::quick_check(&db)?;
        }
        Self::configure_writer(&db)?;
        let store = Self::initialize(
            db,
            account_id,
            Some(Arc::new(DatabaseFile {
                db_metadata: std::fs::metadata(&path)?,
                path,
                lock,
                lock_path,
            })),
        )?;
        if check {
            store.probe_write()?;
        }
        Ok(store)
    }

    fn quick_check(db: &Connection) -> Result<(), StoreError> {
        db.busy_timeout(BUSY_TIMEOUT)?;
        let result: String = db.pragma_query_value(None, "quick_check", |row| row.get(0))?;
        if result != "ok" {
            return Err(StoreError::Integrity(result));
        }
        Ok(())
    }

    fn configure_writer(db: &Connection) -> Result<(), StoreError> {
        db.busy_timeout(BUSY_TIMEOUT)?;
        let journal: String =
            db.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))?;
        if journal != "wal" {
            return Err(StoreError::JournalMode(journal));
        }
        // A committed claim or readiness update must survive a host crash.
        db.pragma_update(None, "synchronous", "FULL")?;
        Ok(())
    }

    /// Force a FULL-synchronous WAL commit even when there are no rows to update.
    pub fn probe_write(&self) -> Result<(), StoreError> {
        self.db
            .pragma_update(None, "user_version", SCHEMA_VERSION)?;
        Ok(())
    }

    /// Reopen after an I/O error without releasing the exclusive server lock or
    /// creating a database if the state volume is missing.
    pub fn reopen_writer(&self) -> Result<Option<Self>, StoreError> {
        let Some(file) = &self.file else {
            return Ok(None);
        };
        file.verify_identity()?;
        let db = Connection::open_with_flags(&file.path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        Self::quick_check(&db)?;
        let version = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version != SCHEMA_VERSION {
            return Err(StoreError::UnsupportedVersion(version));
        }
        Self::configure_writer(&db)?;
        let reopened = Self::initialize(db, &self.account_id, Some(Arc::clone(file)))?;
        file.verify_identity()?;
        reopened.probe_write()?;
        Ok(Some(reopened))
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
            0..=15 => {
                let tx = db.transaction()?;
                if version == 0 {
                    tx.execute_batch(include_str!("../migrations/0001_initial.sql"))?;
                }
                if version < 2 {
                    tx.execute_batch(include_str!("../migrations/0002_admission.sql"))?;
                }
                if version < 3 {
                    tx.execute_batch(include_str!("../migrations/0003_sandbox_death.sql"))?;
                }
                if version < 4 {
                    tx.execute_batch(include_str!("../migrations/0004_create_publication.sql"))?;
                }
                if version < 5 {
                    tx.execute_batch(include_str!("../migrations/0005_create_reclaim.sql"))?;
                }
                if version < 6 {
                    tx.execute_batch(include_str!("../migrations/0006_hosted.sql"))?;
                }
                // Version 7 can contain either the lifecycle lease journal or the
                // earlier data journal. Install whichever component is missing.
                for (table, migration) in [
                    (
                        "hosted_lease_changes",
                        include_str!("../migrations/0007_hosted_leases.sql"),
                    ),
                    (
                        "hosted_data_pins",
                        include_str!("../migrations/0008_hosted_data.sql"),
                    ),
                ] {
                    let installed: bool = tx.query_row(
                        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = ?1)",
                        [table], |row| row.get(0),
                    )?;
                    if !installed {
                        tx.execute_batch(migration)?;
                    }
                }
                if version < 9 {
                    tx.execute_batch(include_str!("../migrations/0009_teardown_fence.sql"))?;
                }
                if version < 10 {
                    tx.execute_batch(include_str!("../migrations/0010_hosted_boot.sql"))?;
                }
                if version < 11 {
                    tx.execute_batch(include_str!("../migrations/0011_backup_retirements.sql"))?;
                }
                if version < 12 {
                    tx.execute_batch(include_str!("../migrations/0012_pause_backup.sql"))?;
                }
                if version < 13 {
                    tx.execute_batch(include_str!("../migrations/0013_sleep_policy.sql"))?;
                }
                if version < 14 {
                    tx.execute_batch(include_str!("../migrations/0014_sandbox_types.sql"))?;
                }
                if version < 15 {
                    tx.execute_batch(include_str!("../migrations/0015_hosted_placements.sql"))?;
                }
                tx.execute_batch(include_str!("../migrations/0016_placement_lease_end.sql"))?;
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
        file.verify_identity()?;
        let db = Connection::open_with_flags(&file.path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        file.verify_identity()?;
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
            register_profile(&tx, account_id, profile)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn idle_sleep_candidates(
        &self,
        node: &str,
        now_ms: u64,
        only_id: Option<Uuid>,
    ) -> Result<HashMap<Uuid, IdleSleepCandidate>, StoreError> {
        let mut statement = self.db.prepare_cached(
            r#"SELECT p.sandbox_id, p.policy,
                      s.ready = 1 AND s.state = 'running' AND s.reclaiming = 0
                        AND s.unpublished_since_ms IS NULL
                        AND NOT EXISTS (SELECT 1 FROM hosted_enrollment WHERE draining = 1)
                        AND NOT EXISTS (
                            SELECT 1 FROM admission_control
                            WHERE teardown_fence_token IS NOT NULL
                              AND (teardown_destroy_started = 1 OR teardown_fence_expires_at_ms > ?3)
                        )
                        AND (h.sandbox_id IS NULL OR (
                            json_extract(h.summary, '$.state') = 'running'
                            AND h.expires_at_ms > ?3 + 15000
                            AND (l.change IS NULL OR json_extract(l.change, '$.expires_at_ms') > ?3 + 15000)
                        )),
                      h.sandbox_id IS NOT NULL,
                      MIN(h.expires_at_ms, COALESCE(json_extract(l.change, '$.expires_at_ms'), h.expires_at_ms))
               FROM sandbox_sleep_policies p
               JOIN sandboxes s ON s.account_id = p.account_id AND s.id = p.sandbox_id
               LEFT JOIN hosted_sandboxes h ON h.runtime_account_id = s.account_id AND h.sandbox_id = s.id
               LEFT JOIN hosted_lease_changes l ON l.runtime_account_id = s.account_id
                   AND l.sandbox_id = s.id AND l.account_id = h.account_id AND l.host_id = h.host_id
               WHERE p.account_id = ?1 AND s.node_id = ?2 AND s.deleted = 0 AND s.dead = 0
                 AND (?4 IS NULL OR s.id = ?4)
                 AND json_extract(p.policy, '$.enabled') = 1
                 AND json_type(s.labels, '$."ppr.ignore"') IS NULL"#,
        )?;
        let now_ms = i64::try_from(now_ms).map_err(|_| StoreError::Timestamp)?;
        let candidates =
            statement.query_map(params![self.account_id, node, now_ms, only_id], |row| {
                Ok((
                    row.get(0)?,
                    IdleSleepCandidate {
                        policy: hosted::deserialize_column(row, 1)?,
                        eligible: row.get::<_, Option<bool>>(2)?.unwrap_or(false),
                        hosted: row.get(3)?,
                        lease_cutoff_ms: row
                            .get::<_, Option<i64>>(4)?
                            .and_then(|ms| u64::try_from(ms).ok()),
                    },
                ))
            })?;
        Ok(candidates.collect::<Result<_, _>>()?)
    }

    pub fn sandbox_sleep_policy(
        &self,
        id: Uuid,
    ) -> Result<Option<pp_profile::SleepPolicy>, StoreError> {
        let policy: Option<String> = self.find(
            "SELECT policy FROM sandbox_sleep_policies WHERE account_id = ?1 AND sandbox_id = ?2",
            id,
            |row| row.get(0),
        )?;
        Ok(policy
            .map(|value| serde_json::from_str(&value))
            .transpose()?)
    }

    pub fn sandbox_keeps_memory(&self, id: Uuid) -> Result<bool, StoreError> {
        wake_commands::keeps_memory(&self.db, &self.account_id, id)
    }

    pub fn sandbox_on_wake(&self, id: Uuid) -> Result<Option<OnWake>, StoreError> {
        Ok(wake_commands::sandbox(&self.db, &self.account_id, id)?.map(|(command, _)| command))
    }

    pub fn parked_backup_snapshot(
        &self,
        id: Uuid,
        epoch_ms: u64,
    ) -> Result<Option<Uuid>, StoreError> {
        Ok(self
            .db
            .query_row(
                "SELECT backup_snapshot_id FROM sandbox_sleep_policies
             WHERE account_id = ?1 AND sandbox_id = ?2 AND backup_epoch_ms = ?3",
                params![
                    self.account_id,
                    id,
                    i64::try_from(epoch_ms).map_err(|_| StoreError::Timestamp)?
                ],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn record_parked_backup(
        &mut self,
        id: Uuid,
        epoch_ms: u64,
        snapshot: Uuid,
    ) -> Result<(), StoreError> {
        self.db.execute(
            "UPDATE sandbox_sleep_policies SET backup_epoch_ms = ?3, backup_snapshot_id = ?4
             WHERE account_id = ?1 AND sandbox_id = ?2",
            params![
                self.account_id,
                id,
                i64::try_from(epoch_ms).map_err(|_| StoreError::Timestamp)?,
                snapshot
            ],
        )?;
        Ok(())
    }

    pub fn set_profile_sleep_policy(
        &mut self,
        id: &str,
        policy: pp_profile::SleepPolicy,
    ) -> Result<bool, StoreError> {
        let changed = self.db.execute(
            "INSERT INTO profile_sleep_policies (account_id, profile_id, policy)
             SELECT account_id, id, ?3 FROM profiles WHERE account_id = ?1 AND id = ?2
             ON CONFLICT (account_id, profile_id) DO UPDATE SET policy = excluded.policy",
            params![self.account_id, id, serde_json::to_string(&policy)?],
        )?;
        Ok(changed == 1)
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
            "SELECT id, template_id FROM profiles WHERE account_id = ?1 AND NOT EXISTS (SELECT 1 FROM hosted_type_profiles i WHERE i.account_id = profiles.account_id AND i.catalog_id = profiles.id) ORDER BY id",
            profile_row,
        )
    }

    pub fn profile(&self, id: &str) -> Result<Option<ProfileInfo>, StoreError> {
        self.find(
            "SELECT id, template_id FROM profiles WHERE account_id = ?1 AND id = ?2 AND NOT EXISTS (SELECT 1 FROM hosted_type_profiles i WHERE i.account_id = profiles.account_id AND i.catalog_id = profiles.id)",
            id,
            profile_row,
        )
    }

    pub fn templates(&self) -> Result<Vec<Template>, StoreError> {
        self.list(
            "SELECT id, image_ref, kernel_ref FROM templates WHERE account_id = ?1 AND NOT EXISTS (SELECT 1 FROM hosted_type_profiles i WHERE i.account_id = templates.account_id AND i.catalog_id = templates.id) ORDER BY id",
            template_row,
        )
    }

    pub fn template(&self, id: &str) -> Result<Option<Template>, StoreError> {
        self.find(
            "SELECT id, image_ref, kernel_ref FROM templates WHERE account_id = ?1 AND id = ?2 AND NOT EXISTS (SELECT 1 FROM hosted_type_profiles i WHERE i.account_id = templates.account_id AND i.catalog_id = templates.id)",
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
        request: &PreparedReservation,
        key: &str,
    ) -> Result<Option<ExistingReservation>, StoreError> {
        idempotent_reservation(&self.db, &self.account_id, request, key)
    }

    pub fn reserve_sandbox(
        &mut self,
        request: &PreparedReservation,
        key: Option<&str>,
        max_per_node: u32,
        max_sandboxes: u32,
    ) -> Result<Reservation, StoreError> {
        let batch = self.write_reservations([ReservationWrite::Reserve {
            request,
            key,
            max_per_node,
            max_sandboxes,
        }])?;
        match batch
            .results
            .into_iter()
            .next()
            .expect("one write result")?
        {
            ReservationWriteResult::Reserve(reservation) => Ok(reservation),
            ReservationWriteResult::Ready => unreachable!("expected a reservation"),
        }
    }

    /// Applies a batch in order. Only capacity and missing-row errors are local
    /// to a request. Unexpected SQLite errors roll back the entire transaction.
    pub fn write_reservations<'a>(
        &mut self,
        writes: impl IntoIterator<Item = ReservationWrite<'a>>,
    ) -> Result<CommittedReservations, StoreError> {
        let started = Instant::now();
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let begin_wait = started.elapsed();
        let mut counts = AdmissionCounts::default();
        let now_ms: i64 = tx.query_row(
            "SELECT CAST(unixepoch('subsec') * 1000 AS INTEGER)",
            [],
            |row| row.get(0),
        )?;
        let now_ms = now_ms as u64;
        let mut results = Vec::new();
        for write in writes {
            let result = match write {
                ReservationWrite::Reserve {
                    request,
                    key,
                    max_per_node,
                    max_sandboxes,
                } => {
                    match reserve(
                        &tx,
                        &self.account_id,
                        &mut counts,
                        request,
                        key,
                        max_per_node,
                        max_sandboxes,
                        now_ms,
                    ) {
                        Ok(reservation) => Ok(ReservationWriteResult::Reserve(reservation)),
                        Err(error @ StoreError::Capacity(_)) => Err(error),
                        Err(error @ StoreError::TeardownFence(_)) => Err(error),
                        Err(error @ StoreError::HostedDraining) => Err(error),
                        Err(error) => return Err(error),
                    }
                }
                ReservationWrite::Ready(id) => {
                    if tx
                        .prepare_cached(
                            "UPDATE sandboxes SET ready = 1,
                         unpublished_since_ms = CAST(unixepoch('subsec') * 1000 AS INTEGER)
                         WHERE account_id = ?1 AND id = ?2 AND ready = 0",
                        )?
                        .execute(params![self.account_id, id])?
                        == 0
                    {
                        Err(StoreError::SandboxMissing(id))
                    } else {
                        Ok(ReservationWriteResult::Ready)
                    }
                }
            };
            results.push(result);
        }
        let started = Instant::now();
        tx.commit()?;
        Ok(CommittedReservations {
            results,
            begin_wait,
            commit: started.elapsed(),
        })
    }

    /// Read the live catalog without taking the server's exclusive writer lock.
    pub fn sandbox_deleted(
        path: &Path,
        account: &str,
        id: Uuid,
    ) -> Result<Option<bool>, StoreError> {
        let db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        Ok(db
            .query_row(
                "SELECT deleted FROM sandboxes WHERE account_id=?1 AND id=?2",
                params![account, id],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// Reads a claim and whether it can be replayed, including completed claims later deleted.
    pub fn reservation_result(&self, id: Uuid) -> Result<Option<(Sandbox, bool)>, StoreError> {
        self.find(
            &format!(
                "SELECT {SANDBOX_COLUMNS}, ready AND NOT reclaiming FROM sandboxes WHERE account_id = ?1 AND id = ?2"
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

    pub fn publish_sandbox(&self, id: Uuid) -> Result<(), StoreError> {
        self.update_sandbox(
            id,
            "UPDATE sandboxes SET unpublished_since_ms = NULL
             WHERE account_id = ?1 AND id = ?2 AND ready = 1 AND reclaiming = 0",
            params![self.account_id, id],
        )
    }

    pub fn unpublished_sandboxes(
        &self,
        node: &str,
        cutoff_ms: i64,
    ) -> Result<Vec<Sandbox>, StoreError> {
        self.db
            .prepare_cached(&format!(
                "SELECT {SANDBOX_COLUMNS} FROM sandboxes WHERE account_id = ?1 AND node_id = ?2
             AND unpublished_since_ms IS NOT NULL AND deleted = 0 AND dead = 0
             AND (reclaiming = 1 OR idempotency_key IS NULL OR unpublished_since_ms <= ?3)"
            ))?
            .query_map(params![self.account_id, node, cutoff_ms], sandbox_row)?
            .collect::<Result<_, _>>()
            .map_err(StoreError::from)
    }

    pub fn begin_reclaim_unpublished(&self, id: Uuid, cutoff_ms: i64) -> Result<bool, StoreError> {
        Ok(self
            .db
            .prepare_cached(
                "UPDATE sandboxes SET reclaiming = 1
             WHERE account_id = ?1 AND id = ?2 AND unpublished_since_ms IS NOT NULL
               AND deleted = 0 AND dead = 0
               AND (reclaiming = 1 OR idempotency_key IS NULL OR unpublished_since_ms <= ?3)",
            )?
            .execute(params![self.account_id, id, cutoff_ms])?
            != 0)
    }

    pub fn cancel_unpublished(&self, id: Uuid) -> Result<(), StoreError> {
        self.update_sandbox(
            id,
            "DELETE FROM sandboxes WHERE account_id = ?1 AND id = ?2
             AND reclaiming = 1 AND deleted = 0 AND dead = 0",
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
        self.db.execute(
            "DELETE FROM hosted_challenges WHERE expires_at<=?1",
            [i64::try_from(now_ms / 1000).map_err(|_| StoreError::Timestamp)?],
        )?;
        Ok(())
    }

    pub fn sandboxes(&self) -> Result<Vec<Sandbox>, StoreError> {
        self.list(
            &format!(
                "SELECT {SANDBOX_COLUMNS} FROM sandboxes
                      WHERE account_id = ?1 AND deleted = 0 AND dead = 0 AND ready = 1 AND reclaiming = 0 ORDER BY created_at_ms, id"
            ),
            sandbox_row,
        )
    }

    pub fn published_sandboxes(&self) -> Result<Vec<Sandbox>, StoreError> {
        self.list(
            &format!(
                "SELECT {SANDBOX_COLUMNS} FROM sandboxes
                 WHERE account_id = ?1 AND deleted = 0 AND dead = 0 AND ready = 1
                   AND unpublished_since_ms IS NULL ORDER BY created_at_ms, id"
            ),
            sandbox_row,
        )
    }

    pub fn backup_candidates(
        &self,
        hosted: bool,
    ) -> Result<std::collections::HashMap<Uuid, BackupCandidate>, StoreError> {
        let mut statement = self.db.prepare_cached(
            "SELECT s.id, h.account_id, s.backup_paused_at_ms FROM sandboxes s
             LEFT JOIN hosted_sandboxes h ON h.runtime_account_id = s.account_id AND h.sandbox_id = s.id
             WHERE s.account_id = ?1 AND s.deleted = 0 AND s.dead = 0 AND s.ready = 1
               AND s.reclaiming = 0 AND s.unpublished_since_ms IS NULL
               AND (h.account_id IS NOT NULL) = ?2
               AND (s.state = 'running' OR (
                   NOT ?2 AND s.state = 'paused' AND s.backup_paused_at_ms IS NOT NULL
               ))",
        )?;
        statement
            .query_map(params![self.account_id, hosted], |row| {
                Ok((
                    row.get(0)?,
                    BackupCandidate {
                        account: row.get(1)?,
                        paused_at_ms: row.get::<_, Option<i64>>(2)?.map(|ms| ms as u64),
                    },
                ))
            })?
            .collect::<Result<_, _>>()
            .map_err(Into::into)
    }

    pub fn finish_paused_backup(&self, id: Uuid, paused_at_ms: u64) -> Result<(), StoreError> {
        let paused_at_ms = i64::try_from(paused_at_ms).map_err(|_| StoreError::Timestamp)?;
        self.db.execute(
            "UPDATE sandboxes SET backup_paused_at_ms = NULL
             WHERE account_id = ?1 AND id = ?2 AND state = 'paused' AND backup_paused_at_ms = ?3",
            params![self.account_id, id, paused_at_ms],
        )?;
        Ok(())
    }

    /// Returns the last sandbox representation and whether it was deleted.
    pub fn sandbox(&self, id: Uuid) -> Result<Option<(Sandbox, bool)>, StoreError> {
        self.find(
            &format!(
                "SELECT {SANDBOX_COLUMNS}, deleted FROM sandboxes
                      WHERE account_id = ?1 AND id = ?2 AND ready = 1 AND reclaiming = 0"
            ),
            id,
            |row| Ok((sandbox_row(row)?, row.get(7)?)),
        )
    }

    pub fn sandbox_is_hosted(&self, id: Uuid) -> Result<bool, StoreError> {
        Ok(self.db.prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM hosted_sandboxes WHERE sandbox_id = ?2 AND runtime_account_id = ?1)",
        )?.query_row(params![self.account_id, id], |row| row.get(0))?)
    }

    pub fn hosted_backup_account(&self, id: Uuid) -> Result<Option<String>, StoreError> {
        Ok(self.db.prepare_cached(
            "SELECT account_id FROM hosted_sandboxes WHERE runtime_account_id = ?1 AND sandbox_id = ?2",
        )?.query_row(params![self.account_id, id], |row| row.get(0)).optional()?)
    }

    pub fn standalone_guest_sandbox(&self, id: Uuid) -> Result<Option<Sandbox>, StoreError> {
        self.find(&format!("SELECT {SANDBOX_COLUMNS} FROM sandboxes
            WHERE account_id = ?1 AND id = ?2 AND ready = 1 AND reclaiming = 0 AND deleted = 0
              AND NOT EXISTS (SELECT 1 FROM hosted_sandboxes WHERE runtime_account_id = ?1 AND sandbox_id = ?2)"),
            id, sandbox_row)
    }

    pub fn update_sandbox_state(&self, id: Uuid, state: SandboxState) -> Result<(), StoreError> {
        let paused_at = if state == SandboxState::Paused {
            Some(i64::try_from(self.wall_clock_ms()?).map_err(|_| StoreError::Timestamp)?)
        } else {
            None
        };
        self.update_sandbox(
            id,
            "UPDATE sandboxes SET state = ?3,
                 backup_paused_at_ms = CASE
                     WHEN ?3 = 'paused' AND state = 'paused' THEN backup_paused_at_ms
                     ELSE ?4
                 END
             WHERE account_id = ?1 AND id = ?2 AND deleted = 0 AND dead = 0",
            params![self.account_id, id, sandbox_state_name(state), paused_at],
        )
    }

    pub fn mark_sandbox_dead(&self, id: Uuid) -> Result<(), StoreError> {
        self.update_sandbox(
            id,
            "UPDATE sandboxes SET dead = 1
             WHERE account_id = ?1 AND id = ?2 AND deleted = 0 AND ready = 1",
            params![self.account_id, id],
        )
    }

    pub fn mark_sandbox_deleted(&self, id: Uuid) -> Result<(), StoreError> {
        let tx = self.db.unchecked_transaction()?;
        if tx.execute(
            "UPDATE sandboxes SET deleted = 1 WHERE account_id = ?1 AND id = ?2 AND deleted = 0",
            params![self.account_id, id],
        )? == 0
        {
            return Err(StoreError::SandboxMissing(id));
        }
        hosted::forget_disk_in_storage(&tx, id)?;
        tx.execute(
            "INSERT OR IGNORE INTO backup_retirements
             (runtime_account_id, account_id, sandbox_id, generation, expiry_ms)
             SELECT runtime_account_id, account_id, sandbox_id,
                    json_extract(summary, '$.target.generation'), 0
             FROM hosted_sandboxes WHERE runtime_account_id=?1 AND sandbox_id=?2",
            params![self.account_id, id],
        )?;
        tx.commit()?;
        Ok(())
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

#[derive(Default)]
struct AdmissionCounts<'a> {
    leased: bool,
    total: Option<u32>,
    per_profile: HashMap<(&'a str, &'a str), u32>,
}

const ACTIVE_COUNT_SQL: &str = "SELECT count(*) FROM sandboxes WHERE deleted = 0 AND dead = 0";
const ACTIVE_PROFILE_COUNT_SQL: &str = "SELECT count(*) FROM sandboxes
    WHERE deleted = 0 AND dead = 0 AND account_id = ?1 AND node_id = ?2 AND profile_id = ?3";

#[allow(clippy::too_many_arguments)]
fn reserve<'a>(
    db: &Connection,
    account_id: &str,
    counts: &mut AdmissionCounts<'a>,
    request: &'a PreparedReservation,
    key: Option<&str>,
    max_per_node: u32,
    max_sandboxes: u32,
    now_ms: u64,
) -> Result<Reservation, StoreError> {
    if db.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM admission_control
            WHERE teardown_fence_token IS NOT NULL
              AND (teardown_destroy_started = 1 OR teardown_fence_expires_at_ms > ?1)
         )",
        [i64::try_from(now_ms).map_err(|_| StoreError::Timestamp)?],
        |row| row.get(0),
    )? {
        return Err(StoreError::TeardownFence(
            "admission is fenced for teardown",
        ));
    }
    if let Some(key) = key
        && let Some(previous) = idempotent_reservation(db, account_id, request, key)?
    {
        return Ok(Reservation::Existing(previous));
    }
    if db
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM hosted_enrollment WHERE draining = 1)")?
        .query_row([], |row| row.get::<_, bool>(0))?
    {
        return Err(StoreError::HostedDraining);
    }
    if elastic::refuses(db, counts.leased)? {
        return Err(StoreError::HostedDraining);
    }

    // Counts are scoped to the transaction and include pending reservations.
    // The server limit counts every account in the database.
    let total = match &mut counts.total {
        Some(total) => total,
        slot @ None => slot.insert(
            db.prepare_cached(ACTIVE_COUNT_SQL)?
                .query_row([], |row| row.get(0))?,
        ),
    };
    if *total >= max_sandboxes {
        return Err(StoreError::Capacity(CapacityDetails {
            scope: CapacityScope::Server,
            limit: max_sandboxes,
            current: *total,
            resource: None,
        }));
    }
    let sandbox = &request.sandbox;
    let on_node = match counts
        .per_profile
        .entry((&sandbox.node_id, &sandbox.profile_id))
    {
        std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
        std::collections::hash_map::Entry::Vacant(entry) => {
            entry.insert(db.prepare_cached(ACTIVE_PROFILE_COUNT_SQL)?.query_row(
                params![account_id, sandbox.node_id, sandbox.profile_id],
                |row| row.get(0),
            )?)
        }
    };
    if *on_node >= max_per_node {
        return Err(StoreError::Capacity(CapacityDetails {
            scope: CapacityScope::Profile,
            limit: max_per_node,
            current: *on_node,
            resource: None,
        }));
    }
    if let Some(key) = key {
        db.prepare_cached(
            "UPDATE sandboxes SET idempotency_key = NULL
             WHERE account_id = ?1 AND idempotency_key = ?2 AND created_at_ms <= ?3",
        )?
        .execute(params![account_id, key, request.key_cutoff()])?;
    }
    db.prepare_cached(
        "INSERT INTO sandboxes (
            account_id, id, profile_id, template_id, node_id, state, labels, created_at_ms,
            idempotency_key, ready
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0)",
    )?
    .execute(params![
        account_id,
        sandbox.id,
        sandbox.profile_id,
        sandbox.template_id,
        sandbox.node_id,
        sandbox_state_name(sandbox.state),
        request.labels,
        request.timestamp,
        key,
    ])?;
    if let Some(sleep) = &request.type_sleep {
        wake_commands::assign_type(db, account_id, sandbox.id, sleep)?;
    } else {
        db.prepare_cached(
            "INSERT INTO sandbox_sleep_policies (account_id, sandbox_id, policy)
             SELECT account_id, ?2, policy FROM profile_sleep_policies
             WHERE account_id = ?1 AND profile_id = ?3",
        )?
        .execute(params![account_id, sandbox.id, sandbox.profile_id])?;
        wake_commands::assign(db, account_id, sandbox, request.on_wake.as_ref())?;
    }
    *total += 1;
    *on_node += 1;
    Ok(Reservation::New)
}

pub(crate) fn register_profile(
    db: &Connection,
    account_id: &str,
    profile: &Profile,
) -> Result<(), StoreError> {
    let mut definition = profile.clone();
    definition.sleep = None;
    definition.on_wake = None;
    let existing: Option<String> = db
        .query_row(
            "SELECT definition FROM profiles WHERE account_id = ?1 AND id = ?2",
            params![account_id, profile.id],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(existing) = existing {
        if serde_json::from_str::<Profile>(&existing)? != definition {
            return Err(StoreError::ProfileChanged(profile.id.clone()));
        }
    } else {
        db.execute(
            "INSERT INTO templates (account_id, id, image_ref, kernel_ref) VALUES (?1, ?2, ?3, ?4)",
            params![
                account_id,
                profile.id,
                profile.guest.image_ref,
                profile.guest.kernel_ref
            ],
        )?;
        db.execute(
            "INSERT INTO profiles (account_id, id, template_id, definition) VALUES (?1, ?2, ?2, ?3)",
            params![account_id, profile.id, serde_json::to_string(&definition)?],
        )?;
    }
    if let Some(policy) = profile.sleep {
        db.execute(
            "INSERT INTO profile_sleep_policies (account_id, profile_id, policy)
             VALUES (?1, ?2, ?3) ON CONFLICT DO NOTHING",
            params![account_id, profile.id, serde_json::to_string(&policy)?],
        )?;
    }
    wake_commands::set_profile(db, account_id, &profile.id, profile.on_wake.as_ref())
}

fn idempotent_reservation(
    db: &Connection,
    account_id: &str,
    request: &PreparedReservation,
    key: &str,
) -> Result<Option<ExistingReservation>, StoreError> {
    let previous = db
        .prepare_cached(&format!(
            "SELECT {SANDBOX_COLUMNS}, ready AND NOT reclaiming FROM sandboxes
             WHERE account_id = ?1 AND idempotency_key = ?2 AND created_at_ms > ?3"
        ))?
        .query_row(params![account_id, key, request.key_cutoff()], |row| {
            Ok((sandbox_row(row)?, row.get::<_, bool>(7)?))
        })
        .optional()?;
    let Some((mut original, ready)) = previous else {
        return Ok(None);
    };
    // Only a command sent with the create counts. The profile's may have changed.
    let on_wake = wake_commands::sandbox(db, account_id, original.id)?
        .and_then(|(command, from_create)| from_create.then_some(command));
    if original.profile_id != request.sandbox.profile_id
        || original.labels != request.sandbox.labels
        || on_wake != request.on_wake
    {
        return Ok(Some(ExistingReservation::KeyConflict));
    }
    if original.state != SandboxState::Dead {
        original.state = SandboxState::Running;
    }
    Ok(Some(if ready {
        ExistingReservation::Replay(original)
    } else {
        ExistingReservation::Pending(original.id)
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
        SandboxState::Dead => "dead",
    }
}

fn sandbox_row(row: &Row<'_>) -> rusqlite::Result<Sandbox> {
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
    fn integrity_failure_blocks_startup_and_writer_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.sqlite3");
        let store = Store::open_checked(&path, "state").unwrap();
        store
            .db
            .execute_batch(
                "CREATE TABLE check_fixture (value INTEGER CHECK (value > 0));
                 PRAGMA ignore_check_constraints = ON;
                 INSERT INTO check_fixture VALUES (0);",
            )
            .unwrap();
        assert!(matches!(
            store.reopen_writer(),
            Err(StoreError::Integrity(_))
        ));
        drop(store);
        assert!(matches!(
            Store::open_checked(&path, "state"),
            Err(StoreError::Integrity(_))
        ));
    }

    #[test]
    fn write_probe_detects_a_read_only_connection_and_reopens_under_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.sqlite3");
        let store = Store::open(&path, "write-probe").unwrap();
        store.db.pragma_update(None, "query_only", true).unwrap();
        assert!(store.probe_write().unwrap_err().storage_unavailable());
        let reopened = store.reopen_writer().unwrap().unwrap();
        reopened.probe_write().unwrap();
        assert!(matches!(
            Store::open(&path, "other"),
            Err(StoreError::Locked(_))
        ));
        assert!(
            !StoreError::from(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                None
            ))
            .storage_unavailable()
        );
    }

    #[cfg(unix)]
    #[test]
    fn closing_the_last_store_releases_its_lock_even_with_an_inherited_descriptor() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state.sqlite3");
        let store = Store::open(&path, "state").unwrap();
        let reader = store.open_reader().unwrap().unwrap();
        let inherited = store.file.as_ref().unwrap().lock.try_clone().unwrap();
        drop(store);
        assert!(matches!(
            Store::open(&path, "state"),
            Err(StoreError::Locked(_))
        ));
        drop(reader);
        let reopened = Store::open(&path, "state").unwrap();
        assert!(inherited.metadata().is_ok());
        drop(reopened);
    }

    #[cfg(unix)]
    #[test]
    fn writer_recovery_rejects_a_replaced_database_even_when_the_lock_is_held() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.sqlite3");
        let replacement = dir.path().join("replacement.sqlite3");
        let store = Store::open(&path, "state").unwrap();
        drop(Store::open(&replacement, "state").unwrap());
        std::fs::rename(&replacement, &path).unwrap();
        let Err(error) = store.reopen_writer() else {
            panic!("recovery opened a database that replaced the locked state");
        };
        assert!(error.to_string().contains("database has been replaced"));
    }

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

    fn idle_catalog() -> (Store, Uuid) {
        let mut store = Store::in_memory("idle-catalog").unwrap();
        let profiles = pp_profile::built_in_profiles().unwrap();
        let node = Node {
            id: "node".into(),
            protocol_version: pp_api::NODE_PROTOCOL_VERSION.into(),
            state: NodeState::Ready,
        };
        store.register_catalog(&profiles, &node).unwrap();
        store
            .set_profile_sleep_policy(
                "agent",
                pp_profile::SleepPolicy {
                    enabled: true,
                    idle_seconds: std::num::NonZeroU32::MIN,
                    allow_background: false,
                    allow_connections: false,
                    max_sleep_seconds: std::num::NonZeroU32::MIN,
                },
            )
            .unwrap();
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
            .reserve_sandbox(&PreparedReservation::new(&sandbox).unwrap(), None, 3, 3)
            .unwrap();
        (store, sandbox.id)
    }

    #[test]
    fn idle_catalog_checks_readiness_and_lifecycle() {
        let (store, id) = idle_catalog();
        let candidates = || {
            store
                .idle_sleep_candidates("node", 50_000, Some(id))
                .unwrap()
        };
        assert!(
            !candidates()[&id].eligible,
            "a pending reservation cannot sleep"
        );
        store
            .db
            .execute("UPDATE sandboxes SET ready=1", [])
            .unwrap();
        assert!(candidates()[&id].eligible);
        store
            .update_sandbox_state(id, SandboxState::Paused)
            .unwrap();
        assert!(!candidates()[&id].eligible, "a paused sandbox cannot sleep");
        store
            .update_sandbox_state(id, SandboxState::Running)
            .unwrap();
        store
            .db
            .execute(
                "UPDATE sandboxes SET labels = json_object('ppr.ignore', 'yes')",
                [],
            )
            .unwrap();
        assert!(candidates().is_empty(), "a protected sandbox cannot sleep");
        store
            .db
            .execute("UPDATE sandboxes SET labels = '{}', dead=1", [])
            .unwrap();
        assert!(candidates().is_empty(), "a dead sandbox cannot sleep");
        assert!(
            store
                .idle_sleep_candidates("other-node", 50_000, None)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn idle_catalog_honors_publication_reclaim_and_teardown_fences() {
        let (store, id) = idle_catalog();
        let eligible =
            |now| store.idle_sleep_candidates("node", now, Some(id)).unwrap()[&id].eligible;
        store
            .db
            .execute("UPDATE sandboxes SET ready=1, unpublished_since_ms=1", [])
            .unwrap();
        assert!(!eligible(50_000));
        store
            .db
            .execute(
                "UPDATE sandboxes SET unpublished_since_ms=NULL, reclaiming=1",
                [],
            )
            .unwrap();
        assert!(!eligible(50_000));
        store
            .db
            .execute("UPDATE sandboxes SET reclaiming=0", [])
            .unwrap();
        assert!(eligible(50_000));
        store.db.execute(
            "UPDATE admission_control SET teardown_fence_token = X'01', teardown_fence_expires_at_ms=51000",
            [],
        ).unwrap();
        assert!(!eligible(50_000));
        assert!(eligible(51_000));
        store
            .db
            .execute(
                "UPDATE admission_control SET teardown_destroy_started=1",
                [],
            )
            .unwrap();
        assert!(!eligible(51_000));
    }

    #[test]
    fn idle_catalog_respects_drain_and_lease_cutoffs() {
        let (store, id) = idle_catalog();
        store
            .db
            .execute("UPDATE sandboxes SET ready=1", [])
            .unwrap();
        assert!(
            store
                .pin_hosted_enrollment("account", "host", "https://example.test")
                .unwrap()
        );
        let candidates = |ms| store.idle_sleep_candidates("node", ms, Some(id)).unwrap();
        store.db.execute(
            "INSERT INTO hosted_sandboxes (account_id, host_id, sandbox_id, runtime_account_id, expires_at_ms, summary)
             VALUES ('account','host',?1,'idle-catalog',60_000,json_object('state','running'))", [id],
        ).unwrap();
        assert!(candidates(44_999)[&id].eligible);
        assert!(
            !candidates(45_000)[&id].eligible,
            "a lease close to expiry cannot sleep"
        );
        assert!(
            !candidates(60_000)[&id].eligible,
            "an expired lease cannot sleep"
        );
        store
            .db
            .execute("UPDATE hosted_enrollment SET draining=1", [])
            .unwrap();
        assert!(
            !candidates(40_000)[&id].eligible,
            "draining blocks automatic sleep"
        );
        store
            .db
            .execute("UPDATE hosted_enrollment SET draining=0", [])
            .unwrap();
        store.db.execute(
            "INSERT INTO hosted_lease_changes (account_id, host_id, sandbox_id, runtime_account_id, change)
             VALUES ('account','host',?1,'idle-catalog',json_object('expires_at_ms',50_000))", [id],
        ).unwrap();
        let earlier = candidates(40_000);
        assert!(
            !earlier[&id].eligible,
            "a staged earlier lease cutoff must be honored"
        );
        assert_eq!(earlier[&id].lease_cutoff_ms, Some(50_000));
    }

    #[test]
    fn sleep_profile_changes_only_apply_to_new_reservations() {
        let mut store = Store::in_memory("sleep-policy").unwrap();
        let profiles = pp_profile::built_in_profiles().unwrap();
        let node = Node {
            id: "node".into(),
            protocol_version: pp_api::NODE_PROTOCOL_VERSION.into(),
            state: NodeState::Ready,
        };
        store.register_catalog(&profiles, &node).unwrap();
        let original = Sandbox {
            id: Uuid::new_v4(),
            profile_id: "agent".into(),
            template_id: "agent".into(),
            node_id: node.id,
            state: SandboxState::Running,
            labels: Default::default(),
            created_at_ms: IDEMPOTENCY_TTL_MS,
        };
        store
            .reserve_sandbox(&PreparedReservation::new(&original).unwrap(), None, 3, 3)
            .unwrap();
        let policy = pp_profile::SleepPolicy {
            enabled: true,
            idle_seconds: std::num::NonZeroU32::MIN,
            allow_background: false,
            allow_connections: false,
            max_sleep_seconds: std::num::NonZeroU32::new(60).unwrap(),
        };
        assert!(store.set_profile_sleep_policy("agent", policy).unwrap());
        let new = Sandbox {
            id: Uuid::new_v4(),
            ..original.clone()
        };
        store
            .reserve_sandbox(&PreparedReservation::new(&new).unwrap(), None, 3, 3)
            .unwrap();
        assert!(
            store
                .set_profile_sleep_policy(
                    "agent",
                    pp_profile::SleepPolicy {
                        enabled: false,
                        ..policy
                    }
                )
                .unwrap()
        );
        assert_eq!(store.sandbox_sleep_policy(original.id).unwrap(), None);
        assert_eq!(store.sandbox_sleep_policy(new.id).unwrap(), Some(policy));
        let capture = Uuid::new_v4();
        store.record_parked_backup(new.id, 1, capture).unwrap();
        assert_eq!(
            store.parked_backup_snapshot(new.id, 1).unwrap(),
            Some(capture)
        );
        assert_eq!(store.parked_backup_snapshot(new.id, 2).unwrap(), None);
    }

    #[test]
    fn failed_batch_rolls_back_other_reservations_and_readiness() {
        let mut store = Store::in_memory("rollback").unwrap();
        let profiles = pp_profile::built_in_profiles().unwrap();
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
            created_at_ms: IDEMPOTENCY_TTL_MS,
        };
        let reserve = |request, key| ReservationWrite::Reserve {
            request,
            key,
            max_per_node: 3,
            max_sandboxes: 3,
        };
        store
            .reserve_sandbox(&PreparedReservation::new(&sandbox).unwrap(), None, 3, 3)
            .unwrap();
        store
            .db
            .execute_batch(
                "CREATE TRIGGER fail_reservation BEFORE INSERT ON sandboxes
             WHEN NEW.idempotency_key = 'fail'
             BEGIN SELECT RAISE(ABORT, 'injected write failure'); END;",
            )
            .unwrap();
        let new = Sandbox {
            id: Uuid::new_v4(),
            ..sandbox.clone()
        };
        let failed = Sandbox {
            id: Uuid::new_v4(),
            ..sandbox.clone()
        };
        let prepared_new = PreparedReservation::new(&new).unwrap();
        let prepared_failed = PreparedReservation::new(&failed).unwrap();
        assert!(matches!(
            store.write_reservations([
                ReservationWrite::Ready(sandbox.id),
                reserve(&prepared_new, Some("retry")),
                reserve(&prepared_failed, Some("fail")),
            ]),
            Err(StoreError::Sqlite(_))
        ));
        assert_eq!(
            store.reservation_result(sandbox.id).unwrap(),
            Some((sandbox.clone(), false))
        );
        assert!(store.reservation_result(new.id).unwrap().is_none());
        let results = store
            .write_reservations([
                ReservationWrite::Ready(sandbox.id),
                reserve(&prepared_new, Some("retry")),
                reserve(&prepared_failed, Some("retry")),
            ])
            .unwrap()
            .results;
        assert!(matches!(results.as_slice(), [
            Ok(ReservationWriteResult::Ready),
            Ok(ReservationWriteResult::Reserve(Reservation::New)),
            Ok(ReservationWriteResult::Reserve(Reservation::Existing(ExistingReservation::Pending(id)))),
        ] if *id == new.id));
    }

    #[test]
    fn a_paused_standalone_sandbox_stays_due_until_its_pause_is_checked() {
        let mut store = Store::in_memory("local-backup").unwrap();
        let profiles = pp_profile::built_in_profiles().unwrap();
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
            created_at_ms: store.wall_clock_ms().unwrap(),
        };
        let prepared = PreparedReservation::new(&sandbox).unwrap();
        store.reserve_sandbox(&prepared, None, 2, 2).unwrap();
        store
            .write_reservations([ReservationWrite::Ready(sandbox.id)])
            .unwrap();
        store.publish_sandbox(sandbox.id).unwrap();

        store
            .update_sandbox_state(sandbox.id, SandboxState::Paused)
            .unwrap();
        let paused = store.backup_candidates(false).unwrap()[&sandbox.id]
            .paused_at_ms
            .unwrap();
        assert!(store.backup_candidates(true).unwrap().is_empty());
        store.finish_paused_backup(sandbox.id, paused + 1).unwrap();
        assert_eq!(
            store.backup_candidates(false).unwrap()[&sandbox.id].paused_at_ms,
            Some(paused)
        );
        store.finish_paused_backup(sandbox.id, paused).unwrap();
        assert!(store.backup_candidates(false).unwrap().is_empty());

        store
            .update_sandbox_state(sandbox.id, SandboxState::Paused)
            .unwrap();
        assert!(store.backup_candidates(false).unwrap().is_empty());
        store
            .update_sandbox_state(sandbox.id, SandboxState::Running)
            .unwrap();
        assert_eq!(
            store.backup_candidates(false).unwrap()[&sandbox.id].paused_at_ms,
            None
        );
        store
            .update_sandbox_state(sandbox.id, SandboxState::Paused)
            .unwrap();
        assert!(
            store.backup_candidates(false).unwrap()[&sandbox.id]
                .paused_at_ms
                .is_some()
        );
    }

    #[test]
    fn local_hosted_delete_queues_the_same_generation_in_its_transaction() {
        let mut store = Store::in_memory("local-delete").unwrap();
        let profiles = pp_profile::built_in_profiles().unwrap();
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
        let prepared = PreparedReservation::new(&sandbox).unwrap();
        store.reserve_sandbox(&prepared, None, 2, 2).unwrap();
        store
            .db
            .execute(
                "INSERT INTO hosted_enrollment (account_id, host_id, origin)
             VALUES ('external-account', 'host', 'https://example.test')",
                [],
            )
            .unwrap();
        store.db.execute(
            r#"INSERT INTO hosted_sandboxes (runtime_account_id, account_id, host_id, sandbox_id, expires_at_ms, summary)
             VALUES (?1, 'external-account', 'host', ?2, 1, '{"target":{"generation":3}}')"#,
            params![store.account_id, sandbox.id],
        ).unwrap();
        store
            .db
            .execute_batch(
                "CREATE TRIGGER reject_retirement BEFORE INSERT ON backup_retirements
             BEGIN SELECT RAISE(ABORT, 'test outbox failure'); END;",
            )
            .unwrap();
        assert!(matches!(
            store.mark_sandbox_deleted(sandbox.id),
            Err(StoreError::Sqlite(_))
        ));
        let deleted: bool = store
            .db
            .query_row(
                "SELECT deleted FROM sandboxes WHERE account_id=?1 AND id=?2",
                params![store.account_id, sandbox.id],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!deleted);
        store
            .db
            .execute_batch("DROP TRIGGER reject_retirement")
            .unwrap();

        store.mark_sandbox_deleted(sandbox.id).unwrap();
        let pending = store.due_backup_retirements(1).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].account_id, "external-account");
        assert_eq!(pending[0].sandbox_id, sandbox.id);
        assert_eq!(pending[0].generation, 3);
        assert_eq!(pending[0].expired_at_ms, None);
    }

    #[test]
    fn hosted_drain_blocks_new_reservations_but_allows_idempotent_replays() {
        let mut store = Store::in_memory("hosted-drain").unwrap();
        let profiles = pp_profile::built_in_profiles().unwrap();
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
            created_at_ms: store.wall_clock_ms().unwrap(),
        };
        let prepared = PreparedReservation::new(&sandbox).unwrap();
        store
            .reserve_sandbox(&prepared, Some("first"), 2, 2)
            .unwrap();
        store
            .db
            .execute(
                "INSERT INTO hosted_enrollment (account_id, host_id, origin, draining)
             VALUES ('account','host','https://example.test',1)",
                [],
            )
            .unwrap();
        let retry = PreparedReservation::new(&Sandbox {
            id: Uuid::new_v4(),
            ..sandbox.clone()
        })
        .unwrap();
        assert!(matches!(
            store.reserve_sandbox(&retry, Some("first"), 2, 2),
            Ok(Reservation::Existing(ExistingReservation::Pending(id))) if id == sandbox.id
        ));
        assert!(matches!(
            store.reserve_sandbox(&retry, Some("new"), 2, 2),
            Err(StoreError::HostedDraining)
        ));
    }

    #[test]
    fn fenced_batch_commits_ready_and_rejects_later_reservations() {
        let mut store = Store::in_memory("fenced-batch").unwrap();
        let profiles = pp_profile::built_in_profiles().unwrap();
        let node = Node {
            id: "node".into(),
            protocol_version: pp_api::NODE_PROTOCOL_VERSION.into(),
            state: NodeState::Ready,
        };
        let ready = Sandbox {
            id: Uuid::new_v4(),
            profile_id: "agent".into(),
            template_id: "agent".into(),
            node_id: node.id.clone(),
            state: SandboxState::Running,
            labels: Default::default(),
            created_at_ms: 1,
        };
        store.register_catalog(&profiles, &node).unwrap();
        let prepared = PreparedReservation::new(&ready).unwrap();
        store
            .reserve_sandbox(&prepared, Some("ready"), 2, 2)
            .unwrap();
        let now_ms = store.wall_clock_ms().unwrap();
        let token = Uuid::new_v4().as_bytes().to_vec();
        store
            .acquire_teardown_fence("fleet-op-batch", 120_000, now_ms, &token)
            .unwrap();
        store.begin_teardown_destroy(&token, now_ms).unwrap();
        let blocked = Sandbox {
            id: Uuid::new_v4(),
            ..ready.clone()
        };
        let blocked_prepared = PreparedReservation::new(&blocked).unwrap();
        let results = store
            .write_reservations([
                ReservationWrite::Ready(ready.id),
                ReservationWrite::Reserve {
                    request: &blocked_prepared,
                    key: Some("blocked"),
                    max_per_node: 2,
                    max_sandboxes: 2,
                },
            ])
            .unwrap()
            .results;
        assert!(matches!(
            results.as_slice(),
            [
                Ok(ReservationWriteResult::Ready),
                Err(StoreError::TeardownFence(_)),
            ]
        ));
        assert!(store.sandbox(ready.id).unwrap().is_some());
        assert!(store.sandbox(blocked.id).unwrap().is_none());
    }

    #[test]
    fn reclamation_fences_replay_across_restarts_and_keys_are_account_scoped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.sqlite3");
        let profiles = pp_profile::built_in_profiles().unwrap();
        let node = Node {
            id: "node".into(),
            protocol_version: pp_api::NODE_PROTOCOL_VERSION.into(),
            state: NodeState::Ready,
        };
        let sandbox = Sandbox {
            id: Uuid::new_v4(),
            profile_id: "agent".into(),
            template_id: "agent".into(),
            node_id: node.id.clone(),
            state: SandboxState::Running,
            labels: Default::default(),
            created_at_ms: IDEMPOTENCY_TTL_MS,
        };
        let prepared = PreparedReservation::new(&sandbox).unwrap();
        let mut original = Store::open(&path, "original").unwrap();
        original.register_catalog(&profiles, &node).unwrap();
        original
            .reserve_sandbox(&prepared, Some("shared-key"), 1, 2)
            .unwrap();
        original
            .write_reservations([ReservationWrite::Ready(sandbox.id)])
            .unwrap();
        assert!(!original.begin_reclaim_unpublished(sandbox.id, 0).unwrap());
        assert!(
            matches!(original.idempotent_reservation(&prepared, "shared-key").unwrap(),
                Some(ExistingReservation::Replay(replay)) if replay.id == sandbox.id
            )
        );
        assert!(
            original
                .begin_reclaim_unpublished(sandbox.id, i64::MAX)
                .unwrap()
        );
        drop(original);

        // The other account can use the same key without seeing this claim.
        let mut other = Store::open(&path, "other").unwrap();
        other.register_catalog(&profiles, &node).unwrap();
        assert!(
            other
                .idempotent_reservation(&prepared, "shared-key")
                .unwrap()
                .is_none()
        );
        let retry = PreparedReservation::new(&Sandbox {
            id: Uuid::new_v4(),
            ..sandbox.clone()
        })
        .unwrap();
        assert!(matches!(
            other
                .reserve_sandbox(&retry, Some("shared-key"), 1, 2)
                .unwrap(),
            Reservation::New
        ));
        drop(other);

        let original = Store::open(&path, "original").unwrap();
        assert!(original.sandbox(sandbox.id).unwrap().is_none());
        assert!(matches!(
            original.publish_sandbox(sandbox.id),
            Err(StoreError::SandboxMissing(_))
        ));
        assert!(
            matches!(original.idempotent_reservation(&prepared, "shared-key").unwrap(),
                Some(ExistingReservation::Pending(id)) if id == sandbox.id
            )
        );
        assert_eq!(
            original.reservation_result(sandbox.id).unwrap(),
            Some((sandbox.clone(), false))
        );
        assert_eq!(
            original.unpublished_sandboxes(&node.id, 0).unwrap(),
            vec![sandbox.clone()]
        );
        original.cancel_unpublished(sandbox.id).unwrap();
        assert!(
            original
                .idempotent_reservation(&prepared, "shared-key")
                .unwrap()
                .is_none()
        );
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
        assert!(matches!(reserve(&original).unwrap(), Reservation::New));
        assert!(matches!(
            store
                .write_reservations([ReservationWrite::Ready(original.id)])
                .unwrap()
                .results
                .as_slice(),
            [Ok(ReservationWriteResult::Ready)]
        ));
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
            Reservation::New
        ));
    }
}
