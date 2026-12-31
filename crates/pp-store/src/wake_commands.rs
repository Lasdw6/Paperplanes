//! The `on_wake` command of each profile and sandbox, and the sandboxes that sleep
//! without their memory.
//!
//! The tables appear with their first row. An upgrade that is rolled back can
//! then keep its database, because a runtime without them sees the same schema.

use super::{StoreError, TypeSleep};
use pp_api::Sandbox;
use pp_profile::OnWake;
use rusqlite::{Connection, OptionalExtension, params};
use uuid::Uuid;

const TABLES: &str = "
    CREATE TABLE IF NOT EXISTS profile_wake_commands (
        account_id TEXT NOT NULL,
        profile_id TEXT NOT NULL,
        command TEXT NOT NULL,
        PRIMARY KEY (account_id, profile_id)
    ) STRICT;
    CREATE TABLE IF NOT EXISTS sandbox_wake_commands (
        account_id TEXT NOT NULL,
        sandbox_id BLOB NOT NULL,
        command TEXT NOT NULL,
        from_create INTEGER NOT NULL CHECK (from_create IN (0, 1)),
        PRIMARY KEY (account_id, sandbox_id),
        FOREIGN KEY (account_id, sandbox_id) REFERENCES sandboxes(account_id, id) ON DELETE CASCADE
    ) STRICT;";

const DISK_SLEEPERS: &str = "
    CREATE TABLE IF NOT EXISTS sandbox_disk_sleepers (
        account_id TEXT NOT NULL,
        sandbox_id BLOB NOT NULL,
        PRIMARY KEY (account_id, sandbox_id),
        FOREIGN KEY (account_id, sandbox_id) REFERENCES sandboxes(account_id, id) ON DELETE CASCADE
    ) STRICT;";

pub(super) fn exists(db: &Connection, table: &str) -> Result<bool, StoreError> {
    Ok(db
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = ?1)",
        )?
        .query_row([table], |row| row.get(0))?)
}

fn installed(db: &Connection) -> Result<bool, StoreError> {
    exists(db, "sandbox_wake_commands")
}

/// Gives a new sandbox the settings of its type instead of its profile's.
pub(super) fn assign_type(
    db: &Connection,
    account_id: &str,
    id: Uuid,
    sleep: &TypeSleep,
) -> Result<(), StoreError> {
    if let Some(policy) = sleep.policy {
        db.execute(
            "INSERT INTO sandbox_sleep_policies (account_id, sandbox_id, policy) VALUES (?1, ?2, ?3)",
            params![account_id, id, serde_json::to_string(&policy)?],
        )?;
        if !sleep.keep_memory {
            db.execute_batch(DISK_SLEEPERS)?;
            db.execute(
                "INSERT INTO sandbox_disk_sleepers (account_id, sandbox_id) VALUES (?1, ?2)",
                params![account_id, id],
            )?;
        }
    }
    if let Some(command) = &sleep.on_wake {
        insert_command(db, account_id, id, command, false)?;
    }
    Ok(())
}

pub(super) fn keeps_memory(
    db: &Connection,
    account_id: &str,
    id: Uuid,
) -> Result<bool, StoreError> {
    if !exists(db, "sandbox_disk_sleepers")? {
        return Ok(true);
    }
    Ok(db
        .prepare_cached(
            "SELECT NOT EXISTS(SELECT 1 FROM sandbox_disk_sleepers
             WHERE account_id = ?1 AND sandbox_id = ?2)",
        )?
        .query_row(params![account_id, id], |row| row.get(0))?)
}

fn insert_command(
    db: &Connection,
    account_id: &str,
    id: Uuid,
    command: &OnWake,
    from_create: bool,
) -> Result<(), StoreError> {
    db.execute_batch(TABLES)?;
    db.execute(
        "INSERT INTO sandbox_wake_commands (account_id, sandbox_id, command, from_create)
         VALUES (?1, ?2, ?3, ?4)",
        params![account_id, id, serde_json::to_string(command)?, from_create],
    )?;
    Ok(())
}

pub(super) fn set_profile(
    db: &Connection,
    account_id: &str,
    profile_id: &str,
    command: Option<&OnWake>,
) -> Result<(), StoreError> {
    if let Some(command) = command {
        db.execute_batch(TABLES)?;
        db.execute(
            "INSERT INTO profile_wake_commands (account_id, profile_id, command)
             VALUES (?1, ?2, ?3)
             ON CONFLICT (account_id, profile_id) DO UPDATE SET command = excluded.command",
            params![account_id, profile_id, serde_json::to_string(command)?],
        )?;
    } else if installed(db)? {
        db.execute(
            "DELETE FROM profile_wake_commands WHERE account_id = ?1 AND profile_id = ?2",
            params![account_id, profile_id],
        )?;
    }
    Ok(())
}

/// Gives a new sandbox the command from its create request, or its profile's.
pub(super) fn assign(
    db: &Connection,
    account_id: &str,
    sandbox: &Sandbox,
    command: Option<&OnWake>,
) -> Result<(), StoreError> {
    if let Some(command) = command {
        insert_command(db, account_id, sandbox.id, command, true)?;
    } else if installed(db)? {
        db.execute(
            "INSERT INTO sandbox_wake_commands (account_id, sandbox_id, command, from_create)
             SELECT account_id, ?2, command, 0 FROM profile_wake_commands
             WHERE account_id = ?1 AND profile_id = ?3",
            params![account_id, sandbox.id, sandbox.profile_id],
        )?;
    }
    Ok(())
}

/// The command, and whether it came with the create request.
pub(super) fn sandbox(
    db: &Connection,
    account_id: &str,
    id: Uuid,
) -> Result<Option<(OnWake, bool)>, StoreError> {
    if !installed(db)? {
        return Ok(None);
    }
    let row: Option<(String, bool)> = db
        .prepare_cached(
            "SELECT command, from_create FROM sandbox_wake_commands
             WHERE account_id = ?1 AND sandbox_id = ?2",
        )?
        .query_row(params![account_id, id], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .optional()?;
    row.map(|(command, from_create)| Ok((serde_json::from_str(&command)?, from_create)))
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ExistingReservation, PreparedReservation, Reservation, Store};
    use pp_api::{Node, NodeState, SandboxState};
    use pp_profile::SleepPolicy;

    fn command(program: &str) -> OnWake {
        OnWake {
            argv: vec![program.into()],
            timeout_ms: 1_000,
            wait_ms: 0,
        }
    }

    fn node() -> Node {
        Node {
            id: "node".into(),
            protocol_version: pp_api::NODE_PROTOCOL_VERSION.into(),
            state: NodeState::Ready,
        }
    }

    fn sandbox() -> Sandbox {
        Sandbox {
            id: Uuid::new_v4(),
            profile_id: "agent".into(),
            template_id: "agent".into(),
            node_id: "node".into(),
            state: SandboxState::Running,
            labels: Default::default(),
            created_at_ms: 2 * crate::IDEMPOTENCY_TTL_MS,
        }
    }

    fn agent(on_wake: Option<OnWake>) -> pp_profile::Profile {
        let mut profile = pp_profile::built_in_profiles().unwrap().remove(0);
        assert_eq!(profile.id, "agent");
        profile.on_wake = on_wake;
        profile
    }

    fn reserve(
        store: &mut Store,
        on_wake: Option<OnWake>,
        key: Option<&str>,
    ) -> (Uuid, Reservation) {
        let sandbox = sandbox();
        let request = PreparedReservation::new(&sandbox)
            .unwrap()
            .with_on_wake(on_wake);
        let result = store.reserve_sandbox(&request, key, 10, 10).unwrap();
        (sandbox.id, result)
    }

    #[test]
    fn a_database_without_commands_keeps_its_schema() {
        let mut store = Store::in_memory("plain").unwrap();
        store.register_catalog(&[agent(None)], &node()).unwrap();
        let (id, _) = reserve(&mut store, None, None);
        assert_eq!(store.sandbox_on_wake(id).unwrap(), None);
        assert!(!installed(&store.db).unwrap());
        reserve(&mut store, Some(command("/bin/a")), None);
        assert!(installed(&store.db).unwrap());
        assert_eq!(store.sandbox_on_wake(id).unwrap(), None);
    }

    #[test]
    fn a_sandbox_keeps_the_command_it_was_created_with() {
        let mut store = Store::in_memory("commands").unwrap();
        store
            .register_catalog(&[agent(Some(command("/bin/old")))], &node())
            .unwrap();
        let (inherited, _) = reserve(&mut store, None, None);
        let (own, _) = reserve(&mut store, Some(command("/bin/own")), None);
        // Changing the command does not need a new profile ID.
        store
            .register_catalog(&[agent(Some(command("/bin/new")))], &node())
            .unwrap();
        let (later, _) = reserve(&mut store, None, None);
        for (id, program) in [
            (inherited, "/bin/old"),
            (own, "/bin/own"),
            (later, "/bin/new"),
        ] {
            assert_eq!(store.sandbox_on_wake(id).unwrap(), Some(command(program)));
        }
        store.register_catalog(&[agent(None)], &node()).unwrap();
        let (none, _) = reserve(&mut store, None, None);
        assert_eq!(store.sandbox_on_wake(none).unwrap(), None);
    }

    #[test]
    fn a_repeated_create_must_ask_for_the_same_command() {
        let mut store = Store::in_memory("retry").unwrap();
        store
            .register_catalog(&[agent(Some(command("/bin/a")))], &node())
            .unwrap();
        let own = Some(command("/bin/a"));
        for (key, first, other) in [("own", own.clone(), None), ("profile", None, own)] {
            let (id, result) = reserve(&mut store, first.clone(), Some(key));
            assert!(matches!(result, Reservation::New));
            store
                .register_catalog(&[agent(Some(command("/bin/changed")))], &node())
                .unwrap();
            assert!(matches!(
                reserve(&mut store, first, Some(key)).1,
                Reservation::Existing(ExistingReservation::Pending(same)) if same == id
            ));
            assert!(matches!(
                reserve(&mut store, other, Some(key)).1,
                Reservation::Existing(ExistingReservation::KeyConflict)
            ));
        }
    }

    #[test]
    fn a_type_replaces_what_the_profile_says_about_sleep() {
        let policy = |idle: u32| SleepPolicy {
            enabled: true,
            idle_seconds: idle.try_into().unwrap(),
            allow_background: false,
            allow_connections: false,
            max_sleep_seconds: 600.try_into().unwrap(),
        };
        let mut profile = agent(Some(command("/bin/profile")));
        profile.sleep = Some(policy(60));
        let mut store = Store::in_memory("types").unwrap();
        store.register_catalog(&[profile], &node()).unwrap();
        let mut create = |sleep: Option<TypeSleep>| {
            let sandbox = sandbox();
            let request = PreparedReservation::new(&sandbox)
                .unwrap()
                .with_type_sleep(sleep);
            store.reserve_sandbox(&request, None, 10, 10).unwrap();
            let id = sandbox.id;
            (
                store.sandbox_sleep_policy(id).unwrap(),
                store.sandbox_keeps_memory(id).unwrap(),
                store.sandbox_on_wake(id).unwrap(),
                exists(&store.db, "sandbox_disk_sleepers").unwrap(),
            )
        };
        assert_eq!(
            create(None),
            (Some(policy(60)), true, Some(command("/bin/profile")), false)
        );
        assert_eq!(
            create(Some(TypeSleep::default())),
            (None, true, None, false)
        );
        let mut sleep = TypeSleep {
            policy: Some(policy(300)),
            keep_memory: true,
            on_wake: None,
        };
        assert_eq!(
            create(Some(sleep.clone())),
            (Some(policy(300)), true, None, false)
        );
        sleep.keep_memory = false;
        sleep.on_wake = Some(command("/bin/type"));
        assert_eq!(
            create(Some(sleep)),
            (Some(policy(300)), false, Some(command("/bin/type")), true)
        );
        assert!(create(None).1);
    }
}
