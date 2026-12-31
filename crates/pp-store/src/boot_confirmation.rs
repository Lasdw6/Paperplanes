//! Whether this server's control plane confirms after a reboot that a hosted
//! sandbox still belongs here.
//!
//! Only a signed placement order can start the same sandbox on another server. A
//! control plane that never sent one here cannot confirm anything either, so its
//! sandboxes must not wait for it. The first valid order changes that for good.
//!
//! It is a row in `hosted_mutations`, which holds other lasting facts about the
//! server too. It must not add a table: if an upgrade fails, the updater keeps the
//! live database only while its tables are the ones it saved. An older runtime ignores
//! the row and always waits for the confirmation.

use super::{Store, StoreError};
use rusqlite::params;

const PURPOSE: &str = "boot-confirmation";

impl Store {
    /// Durable when this returns. Nothing takes it back.
    pub fn require_boot_confirmation(&self, account: &str, host: &str) -> Result<(), StoreError> {
        self.db.execute(
            "INSERT INTO hosted_mutations
                 (account_id, host_id, purpose, resource_id, mutation_id, fingerprint, outcome)
             VALUES (?1, ?2, ?3, ?2, 'required', X'', 'true') ON CONFLICT DO NOTHING",
            params![account, host, PURPOSE],
        )?;
        Ok(())
    }

    pub fn boot_confirmation_required(
        &self,
        account: &str,
        host: &str,
    ) -> Result<bool, StoreError> {
        let saved = self
            .db
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM hosted_mutations
                 WHERE account_id=?1 AND host_id=?2 AND purpose=?3)",
            )?
            .query_row(params![account, host, PURPOSE], |row| row.get(0))?;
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
    use uuid::Uuid;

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
    fn a_failed_upgrade_can_keep_the_database_of_an_armed_server() {
        let directory = tempfile::tempdir().unwrap();
        let store = enrolled(&directory.path().join("store.db"));
        let tables = || -> Vec<String> {
            let mut all = store
                .db
                .prepare("SELECT coalesce(sql, name) FROM sqlite_schema ORDER BY name")
                .unwrap();
            let rows = all.query_map([], |row| row.get(0)).unwrap();
            rows.map(Result::unwrap).collect()
        };
        let before = tables();
        store.require_boot_confirmation("account", "host").unwrap();
        assert!(store.boot_confirmation_required("account", "host").unwrap());
        assert_eq!(tables(), before);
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
