//! Whether this server's control plane confirms after a reboot that a hosted
//! sandbox still belongs here.
//!
//! Only a signed placement order can start the same sandbox on another server. A
//! control plane that never sent one here cannot confirm anything either, so its
//! sandboxes must not wait for it. The first valid order changes that for good.
//!
//! The table appears with that first order. An upgrade that is rolled back can then
//! keep its database, because a runtime without the table sees the same schema and
//! always waits for the confirmation.

use super::{Store, StoreError};
use rusqlite::{OptionalExtension, params};
use uuid::Uuid;

const TABLE: &str = "
    CREATE TABLE IF NOT EXISTS hosted_boot_confirmations (
        account_id TEXT NOT NULL,
        host_id TEXT NOT NULL,
        PRIMARY KEY (account_id, host_id),
        FOREIGN KEY (account_id, host_id) REFERENCES hosted_enrollment(account_id, host_id)
    ) STRICT;";

const IDENTITY: &str = "
    CREATE TABLE IF NOT EXISTS hosted_database (
        one INTEGER PRIMARY KEY CHECK (one = 1),
        id TEXT NOT NULL
    ) STRICT;";

impl Store {
    /// Gives this database a random name. A control plane then notices a new one. A
    /// copy of the disk has the same name.
    pub(super) fn name_hosted_database(&self) -> Result<(), StoreError> {
        let tx = self.db.unchecked_transaction()?;
        tx.execute_batch(IDENTITY)?;
        tx.execute(
            "INSERT INTO hosted_database (one, id) VALUES (1, ?1) ON CONFLICT DO NOTHING",
            params![Uuid::new_v4().to_string()],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn hosted_database_id(&self) -> Result<Option<Uuid>, StoreError> {
        if !super::wake_commands::exists(&self.db, "hosted_database")? {
            return Ok(None);
        }
        let id: Option<String> = self
            .db
            .query_row("SELECT id FROM hosted_database", [], |row| row.get(0))
            .optional()?;
        Ok(id.and_then(|id| id.parse().ok()))
    }

    /// Durable when this returns. Nothing takes it back.
    pub fn require_boot_confirmation(&self, account: &str, host: &str) -> Result<(), StoreError> {
        let tx = self.db.unchecked_transaction()?;
        tx.execute_batch(TABLE)?;
        tx.execute(
            "INSERT INTO hosted_boot_confirmations (account_id, host_id) VALUES (?1, ?2)
             ON CONFLICT DO NOTHING",
            params![account, host],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn boot_confirmation_required(
        &self,
        account: &str,
        host: &str,
    ) -> Result<bool, StoreError> {
        let saved = super::wake_commands::exists(&self.db, "hosted_boot_confirmations")?
            && self
                .db
                .prepare_cached(
                    "SELECT EXISTS(SELECT 1 FROM hosted_boot_confirmations
                     WHERE account_id=?1 AND host_id=?2)",
                )?
                .query_row(params![account, host], |row| row.get(0))?;
        Ok(saved || self.accepted_placement_order(account, host)?)
    }

    /// Runtimes before 0.1.0-alpha.28 recorded the orders only. A plain delete also
    /// leaves a row, without an attempt or a successor.
    fn accepted_placement_order(&self, account: &str, host: &str) -> Result<bool, StoreError> {
        Ok(self
            .db
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM hosted_placement_orders
                   WHERE account_id=?1 AND host_id=?2
                     AND (attempt_key IS NOT NULL OR successor_host_id IS NOT NULL
                       OR disposition!='deleted'))
                 OR EXISTS(SELECT 1 FROM hosted_sandboxes WHERE account_id=?1 AND host_id=?2
                     AND json_extract(summary,'$.target.generation')>1)",
            )?
            .query_row(params![account, host], |row| row.get(0))?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pp_api::hosted::Target;

    fn enrolled(path: &std::path::Path) -> Store {
        let store = Store::open(path, "local").unwrap();
        store
            .pin_hosted_enrollment("account", "host", "https://host.example")
            .unwrap();
        store
    }

    #[test]
    fn the_first_order_counts_for_good_and_only_for_this_server() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("store.db");
        let store = enrolled(&path);
        assert!(!store.boot_confirmation_required("account", "host").unwrap());
        // Another server's order cannot count here.
        assert!(store.require_boot_confirmation("account", "other").is_err());
        assert!(!store.boot_confirmation_required("account", "host").unwrap());
        store.require_boot_confirmation("account", "host").unwrap();
        store.require_boot_confirmation("account", "host").unwrap();
        assert!(
            !store
                .boot_confirmation_required("account", "other")
                .unwrap()
        );
        drop(store);
        let store = enrolled(&path);
        assert!(store.boot_confirmation_required("account", "host").unwrap());
        assert!(
            store
                .open_reader()
                .unwrap()
                .unwrap()
                .boot_confirmation_required("account", "host")
                .unwrap()
        );
    }

    #[test]
    fn each_database_has_a_name_of_its_own() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("store.db");
        let name = enrolled(&path).hosted_database_id().unwrap().unwrap();
        assert_eq!(enrolled(&path).hosted_database_id().unwrap(), Some(name));
        let other = enrolled(&directory.path().join("other.db"));
        assert_ne!(other.hosted_database_id().unwrap(), Some(name));
    }

    #[test]
    fn orders_accepted_by_an_older_runtime_count_but_plain_deletes_do_not() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = enrolled(&directory.path().join("store.db"));
        let target = |generation| Target {
            account_id: "account".into(),
            host_id: "host".into(),
            sandbox_id: Uuid::new_v4(),
            generation,
        };
        store.delete_placement(&target(1)).unwrap();
        assert!(!store.boot_confirmation_required("account", "host").unwrap());
        let moved = target(1);
        let successor = Target {
            host_id: "elsewhere".into(),
            generation: 2,
            ..moved.clone()
        };
        store.supersede_placement(&moved, &successor, None).unwrap();
        assert!(store.boot_confirmation_required("account", "host").unwrap());
        // It still counts after the customer deletes that sandbox.
        store.delete_placement(&moved).unwrap();
        assert!(store.boot_confirmation_required("account", "host").unwrap());
    }
}
