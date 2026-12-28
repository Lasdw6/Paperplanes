use super::*;

pub struct HostedTypeState {
    pub type_id: String,
    pub revision: String,
    pub version: u64,
    pub active: bool,
    pub baseline: bool,
    pub internet_closed_version: u64,
}

pub struct HostedTypeVersion {
    pub type_id: String,
    pub revision: String,
    pub catalog_id: String,
    pub spec: String,
    pub internet_authorized_version: u64,
}

pub struct HostedTypeAdmission<'a> {
    pub type_id: &'a str,
    pub revision: &'a str,
    // Baseline creates still count legacy standalone agent reservations and
    // retain the existing sleep policy. Versioned creates never sleep in v1.
    pub versioned: bool,
    pub parked: &'a [Uuid],
    pub restore_from: Option<(Uuid, &'a str)>,
}

pub struct HostedTypeUpdate<'a> {
    pub account: &'a str,
    pub current: Option<&'a HostedTypeState>,
    pub retained: Option<&'a HostedTypeVersion>,
    // The last stored revision (or enrolled Agent) can still be stopped
    // if none of the retained revisions can be evicted.
    pub stop_fallback: Option<(&'a str, bool)>,
    pub profile: Option<&'a Profile>,
    pub now_ms: u64,
    pub enrolled_agent: bool,
}

pub struct HostedTypeUpdateResult {
    pub applied: bool,
    pub retained_skipped: bool,
    pub removed_profiles: Vec<String>,
}

impl Store {
    pub fn hosted_type(
        &self,
        account: &str,
        type_id: &str,
    ) -> Result<Option<HostedTypeState>, StoreError> {
        Ok(self
            .db
            .query_row(
                "SELECT type_id, revision, version, active, baseline, internet_closed_version
             FROM hosted_types WHERE account_id = ?1 AND type_id = ?2",
                params![account, type_id],
                state,
            )
            .optional()?)
    }

    pub fn hosted_type_version(
        &self,
        account: &str,
        type_id: &str,
        revision: &str,
    ) -> Result<Option<HostedTypeVersion>, StoreError> {
        Ok(self
            .db
            .query_row(
                "SELECT type_id, revision, catalog_id, spec, internet_authorized_version
             FROM hosted_type_versions WHERE account_id = ?1 AND type_id = ?2 AND revision = ?3",
                params![account, type_id, revision],
                version,
            )
            .optional()?)
    }

    pub fn hosted_types(&self, account: &str) -> Result<Vec<HostedTypeState>, StoreError> {
        let mut query = self.db.prepare_cached(
            "SELECT type_id, revision, version, active, baseline, internet_closed_version
             FROM hosted_types WHERE account_id = ?1 ORDER BY type_id",
        )?;
        Ok(query
            .query_map([account], state)?
            .collect::<Result<_, _>>()?)
    }

    pub fn hosted_type_versions(
        &self,
        account: &str,
    ) -> Result<Vec<HostedTypeVersion>, StoreError> {
        let mut query = self.db.prepare_cached(
            "SELECT type_id, revision, catalog_id, spec, internet_authorized_version
             FROM hosted_type_versions WHERE account_id = ?1 ORDER BY type_id, revision",
        )?;
        Ok(query
            .query_map([account], version)?
            .collect::<Result<_, _>>()?)
    }

    pub fn hosted_type_profile_ids(&self) -> Result<Vec<String>, StoreError> {
        self.list(
            "SELECT catalog_id FROM hosted_type_profiles WHERE account_id = ?1",
            |row| row.get(0),
        )
    }

    pub fn hosted_sandbox_type(&self, id: Uuid) -> Result<Option<(String, String)>, StoreError> {
        self.find(
            "SELECT type_id, revision FROM hosted_sandbox_types WHERE account_id = ?1 AND sandbox_id = ?2",
            id, |row| Ok((row.get(0)?, row.get(1)?)),
        )
    }

    /// Call while holding the runtime's store mutex. The caller validates the
    /// transition against the same current row before entering this transaction.
    pub fn update_hosted_type(
        &mut self,
        update: HostedTypeUpdate<'_>,
    ) -> Result<HostedTypeUpdateResult, StoreError> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut removed_profiles = Vec::new();
        let mut applied = false;
        if let Some(current) = update.current {
            let full: bool = tx.query_row(
                "SELECT (SELECT count(*) FROM hosted_types
                   WHERE account_id = ?1 AND active = 1 AND type_id <> ?2)
                   + (?3 AND ?2 <> 'agent' AND NOT EXISTS (SELECT 1 FROM hosted_types
                       WHERE account_id = ?1 AND type_id = 'agent')) >= 50",
                params![update.account, current.type_id, update.enrolled_agent],
                |row| row.get(0),
            )?;
            if current.active && full {
                return Err(StoreError::TooManyHostedTypes);
            }
            applied |= tx.execute(
                "INSERT INTO hosted_types
                    (account_id, type_id, version, revision, active, baseline, internet_closed_version)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT (account_id, type_id) DO UPDATE SET
                    version = excluded.version, revision = excluded.revision,
                    active = excluded.active, baseline = excluded.baseline,
                    internet_closed_version = excluded.internet_closed_version
                 WHERE hosted_types.version <> excluded.version",
                params![update.account, current.type_id, integer(current.version)?, current.revision,
                        current.active, current.baseline, integer(current.internet_closed_version)?],
            )? != 0;
        }
        if let Some(retained) = update.retained {
            let existing = tx.execute(
                "UPDATE hosted_type_versions SET internet_authorized_version = ?4
                 WHERE account_id = ?1 AND type_id = ?2 AND revision = ?3
                   AND internet_authorized_version < ?4",
                params![
                    update.account,
                    retained.type_id,
                    retained.revision,
                    integer(retained.internet_authorized_version)?
                ],
            )? != 0;
            applied |= existing;
            let known: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM hosted_type_versions
                 WHERE account_id = ?1 AND type_id = ?2 AND revision = ?3)",
                params![update.account, retained.type_id, retained.revision],
                |row| row.get(0),
            )?;
            if !known {
                let full: bool = tx.query_row(
                    "SELECT count(*) >= 200 FROM hosted_type_versions WHERE account_id = ?1",
                    [update.account],
                    |row| row.get(0),
                )?;
                if full {
                    let old: Option<(String, String, String)> = tx.query_row(
                        "SELECT v.type_id, v.revision, v.catalog_id FROM hosted_type_versions v
                         WHERE v.account_id = ?1
                           AND NOT EXISTS (SELECT 1 FROM hosted_types t WHERE t.account_id = v.account_id
                               AND t.type_id = v.type_id AND t.revision = v.revision AND t.baseline = 0)
                           AND NOT EXISTS (SELECT 1 FROM hosted_sandbox_types b JOIN sandboxes s
                               ON s.account_id = b.account_id AND s.id = b.sandbox_id
                               WHERE b.account_id = ?2 AND b.type_id = v.type_id AND b.revision = v.revision
                               AND ((s.deleted = 0 AND s.dead = 0)
                                   OR EXISTS (SELECT 1 FROM hosted_attempts a
                                       WHERE a.runtime_account_id = b.account_id
                                         AND a.sandbox_id = b.sandbox_id AND a.disk_mib > 0)))
                         ORDER BY v.created_at_ms, v.type_id, v.revision LIMIT 1",
                        params![update.account, self.account_id],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    ).optional()?;
                    let Some((type_id, revision, catalog_id)) = old else {
                        let (Some(current), Some((revision, baseline))) = (
                            update.current.filter(|current| !current.active),
                            update.stop_fallback,
                        ) else {
                            return Err(StoreError::TooManyHostedTypes);
                        };
                        tx.execute(
                            "UPDATE hosted_types SET revision = ?3, baseline = ?4
                             WHERE account_id = ?1 AND type_id = ?2",
                            params![update.account, current.type_id, revision, baseline],
                        )?;
                        tx.commit()?;
                        return Ok(HostedTypeUpdateResult {
                            applied,
                            retained_skipped: true,
                            removed_profiles,
                        });
                    };
                    tx.execute(
                        "DELETE FROM hosted_type_versions WHERE account_id = ?1 AND type_id = ?2 AND revision = ?3",
                        params![update.account, type_id, revision],
                    )?;
                    let removed = tx.execute(
                        "DELETE FROM profiles WHERE account_id = ?1 AND id = ?2
                           AND EXISTS (SELECT 1 FROM hosted_type_profiles
                               WHERE account_id = ?1 AND catalog_id = ?2)
                           AND NOT EXISTS (SELECT 1 FROM sandboxes WHERE account_id = ?1 AND profile_id = ?2)
                           AND NOT EXISTS (SELECT 1 FROM hosted_type_versions WHERE account_id = ?3 AND catalog_id = ?2)",
                        params![self.account_id, catalog_id, update.account],
                    )?;
                    if removed != 0 {
                        tx.execute(
                            "DELETE FROM templates WHERE account_id = ?1 AND id = ?2",
                            params![self.account_id, catalog_id],
                        )?;
                        removed_profiles.push(catalog_id);
                    }
                }
                if let Some(profile) = update.profile {
                    let registered: bool = tx.query_row(
                        "SELECT EXISTS(SELECT 1 FROM hosted_type_profiles WHERE account_id = ?1 AND catalog_id = ?2)",
                        params![self.account_id, profile.id], |row| row.get(0),
                    )?;
                    if !registered {
                        register_profile(&tx, &self.account_id, profile)?;
                        tx.execute(
                            "INSERT INTO hosted_type_profiles (account_id, catalog_id) VALUES (?1, ?2)",
                            params![self.account_id, profile.id],
                        )?;
                    }
                }
                tx.execute(
                    "INSERT INTO hosted_type_versions
                        (account_id, type_id, revision, catalog_id, spec, created_at_ms, internet_authorized_version)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![update.account, retained.type_id, retained.revision, retained.catalog_id,
                        retained.spec, i64::try_from(update.now_ms).map_err(|_| StoreError::Timestamp)?,
                        integer(retained.internet_authorized_version)?],
                )?;
                applied = true;
            }
        }
        tx.commit()?;
        Ok(HostedTypeUpdateResult {
            applied,
            retained_skipped: false,
            removed_profiles,
        })
    }
}

fn state(row: &Row<'_>) -> rusqlite::Result<HostedTypeState> {
    Ok(HostedTypeState {
        type_id: row.get(0)?,
        revision: row.get(1)?,
        version: row.get::<_, i64>(2)? as u64,
        active: row.get(3)?,
        baseline: row.get(4)?,
        internet_closed_version: row.get::<_, i64>(5)? as u64,
    })
}

fn version(row: &Row<'_>) -> rusqlite::Result<HostedTypeVersion> {
    Ok(HostedTypeVersion {
        type_id: row.get(0)?,
        revision: row.get(1)?,
        catalog_id: row.get(2)?,
        spec: row.get(3)?,
        internet_authorized_version: row.get::<_, i64>(4)? as u64,
    })
}

fn integer(value: u64) -> Result<i64, StoreError> {
    value.try_into().map_err(|_| StoreError::Timestamp)
}
