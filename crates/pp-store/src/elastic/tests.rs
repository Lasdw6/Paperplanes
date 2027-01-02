use super::*;
use pp_api::hosted::{Attempt, CreateOutcome, RejectionReason, SandboxState, Target};
use std::path::Path;

const HOUR: u64 = 3_600_000;
const NONCE: &str = "nonce-from-the-caller-1";

struct Server {
    store: Store,
    witness: ElasticWitness,
    operations: u32,
}

fn open_store(path: &Path) -> Store {
    let mut store = Store::open(path, "local").unwrap();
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
    store
}

fn witness() -> ElasticWitness {
    ElasticWitness {
        boot_id: Uuid::new_v4(),
        runtime_instance: Uuid::new_v4(),
        node_instance: Some(Uuid::new_v4()),
    }
}

fn target(id: Uuid) -> Target {
    Target {
        account_id: "account".into(),
        host_id: "host".into(),
        sandbox_id: id,
        generation: 1,
    }
}

fn attempt(id: Uuid) -> Attempt {
    Attempt {
        account_id: "account".into(),
        host_id: "host".into(),
        attempt_key: id.to_string(),
        operation_id: id.to_string(),
    }
}

fn prepared(id: Uuid) -> PreparedReservation {
    PreparedReservation::new(&Sandbox {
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

fn record(id: Uuid, expires_at_ms: u64) -> HostedRecord {
    HostedRecord {
        sandbox: pp_api::hosted::Sandbox {
            target: target(id),
            state: SandboxState::Running,
            revision: 1,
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
        expires_at_ms,
        boot_id: None,
    }
}

fn found(reasons: &[(BlockReason, u32)]) -> Blockers {
    let mut blockers = Blockers::default();
    for (reason, count) in reasons {
        blockers.add(*reason, *count);
    }
    blockers
}

impl Server {
    /// A server that has passed its checks and serves customers.
    fn opened(path: &Path) -> Self {
        let mut server = Self::new(path);
        server.open(&[]).unwrap();
        server
    }

    fn new(path: &Path) -> Self {
        let mut store = open_store(path);
        store.enable_elastic("account", "host", None).unwrap();
        Self {
            store,
            witness: witness(),
            operations: 0,
        }
    }

    fn state(&self) -> State {
        self.store.elastic_state().unwrap().unwrap()
    }

    fn now(&self) -> u64 {
        clock(&self.store.db).unwrap()
    }

    fn census(&self, node: &[(BlockReason, u32)]) -> ElasticCensus {
        ElasticCensus {
            witness: self.witness,
            blockers: found(node),
            backups: true,
        }
    }

    fn operation(&mut self) -> String {
        self.operations += 1;
        format!("operation-{}", self.operations)
    }

    fn result(outcome: Outcome) -> Result<State, (Refusal, Vec<BlockReason>)> {
        match outcome {
            Outcome::Applied { state, .. } => Ok(state),
            Outcome::Refused {
                reason, blockers, ..
            } => Err((
                reason,
                blockers.iter().map(|blocker| blocker.reason).collect(),
            )),
        }
    }

    fn open(&mut self, node: &[(BlockReason, u32)]) -> Result<State, (Refusal, Vec<BlockReason>)> {
        let (operation, epoch, census) = (self.operation(), self.state().epoch, self.census(node));
        let order = ElasticOrder {
            operation_id: &operation,
            fingerprint: b"open",
        };
        Self::result(
            self.store
                .open_elastic(order, epoch, &census, || true)
                .unwrap(),
        )
    }

    fn close(&mut self) -> Result<State, (Refusal, Vec<BlockReason>)> {
        let (operation, epoch) = (self.operation(), self.state().epoch);
        let order = ElasticOrder {
            operation_id: &operation,
            fingerprint: b"close",
        };
        Self::result(self.store.close_elastic(order, epoch).unwrap())
    }

    fn receipt(&mut self, node: &[(BlockReason, u32)]) -> ElasticReceipt {
        let (epoch, expires, census) = (self.state().epoch, self.now() + 60_000, self.census(node));
        self.store
            .issue_elastic_receipt(epoch, NONCE, expires, &census)
            .unwrap()
            .unwrap()
    }

    fn reasons(&mut self, node: &[(BlockReason, u32)]) -> Vec<(BlockReason, u32)> {
        self.receipt(node)
            .blockers
            .to_vec()
            .iter()
            .map(|blocker| (blocker.reason, blocker.count))
            .collect()
    }

    fn retire(
        &mut self,
        sequence: u64,
        node: &[(BlockReason, u32)],
    ) -> Result<State, (Refusal, Vec<BlockReason>)> {
        let locked = self.census(node);
        self.retire_with(sequence, node, || Some(locked))
    }

    /// `lock` is what the node answers when it is asked to stop taking work.
    fn retire_with(
        &mut self,
        sequence: u64,
        node: &[(BlockReason, u32)],
        lock: impl FnOnce() -> Option<ElasticCensus>,
    ) -> Result<State, (Refusal, Vec<BlockReason>)> {
        let (operation, epoch, census) = (self.operation(), self.state().epoch, self.census(node));
        let receipt = ReceiptRef {
            nonce: NONCE.into(),
            sequence,
        };
        let order = ElasticOrder {
            operation_id: &operation,
            fingerprint: b"retire",
        };
        Self::result(
            self.store
                .retire_elastic(order, epoch, &receipt, &census, lock)
                .unwrap(),
        )
    }

    fn admit(&mut self, id: Uuid) -> Result<HostedAdmission, StoreError> {
        self.store.admit_hosted(
            &attempt(id),
            b"create",
            &prepared(id),
            HostedLimits {
                max_per_node: 100,
                max_sandboxes: 100,
                disk_mib: 1,
                max_disk_mib: 100,
            },
            || Ok(None),
        )
    }

    fn ready(&mut self) -> Uuid {
        let id = Uuid::new_v4();
        assert!(matches!(self.admit(id).unwrap(), HostedAdmission::Launch));
        let expires = self.now() + HOUR;
        self.store
            .publish_hosted(&attempt(id), &record(id, expires))
            .unwrap();
        id
    }

    fn sql(&self, sql: &str, id: Uuid) {
        assert_eq!(self.store.db.execute(sql, [id]).unwrap(), 1, "{sql}");
    }

    fn drain_backup_markers(&self) {
        self.store
            .db
            .execute("DELETE FROM backup_retirements", [])
            .unwrap();
    }
}

fn catalog(store: &Store) -> Vec<String> {
    store
        .db
        .prepare("SELECT type || name || coalesce(sql, '') FROM sqlite_schema ORDER BY 1")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[test]
fn without_the_switch_nothing_changes() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = open_store(&directory.path().join("state.sqlite3"));
    assert!(
        catalog(&store)
            .iter()
            .all(|entry| !entry.contains("elastic"))
    );
    assert!(store.elastic_state().unwrap().is_none());
    assert_eq!(store.elastic_lease_deadline().unwrap(), None);
    assert!(!refuses(&store.db, true).unwrap() && !refuses(&store.db, false).unwrap());
    let order = ElasticOrder {
        operation_id: "close",
        fingerprint: b"close",
    };
    assert!(matches!(
        store.close_elastic(order, 1).unwrap(),
        Outcome::Refused {
            reason: Refusal::NotReady,
            ..
        }
    ));
    store
        .reserve_sandbox(&prepared(Uuid::new_v4()), None, 10, 10)
        .unwrap();
}

#[test]
fn switching_on_keeps_the_schema_version_and_does_not_interrupt_a_used_server() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = open_store(&directory.path().join("used.sqlite3"));
    let id = Uuid::new_v4();
    store.reserve_sandbox(&prepared(id), None, 10, 10).unwrap();
    store.enable_elastic("account", "host", None).unwrap();
    let state = store.elastic_state().unwrap().unwrap();
    assert_eq!((state.admission, state.epoch), (Admission::Open, 1));
    let version: u32 = store
        .db
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, SCHEMA_VERSION);
    let installed = catalog(&store);
    store.enable_elastic("account", "host", None).unwrap();
    assert_eq!(catalog(&store), installed);
}

#[test]
fn customers_wait_until_the_checks_have_passed_and_cleaned_up() {
    let directory = tempfile::tempdir().unwrap();
    let mut server = Server::new(&directory.path().join("state.sqlite3"));
    assert_eq!(server.state().admission, Admission::Verifying);
    assert!(matches!(
        server.admit(Uuid::new_v4()).unwrap(),
        HostedAdmission::Outcome(CreateOutcome::Rejected {
            reason: RejectionReason::Draining,
            ..
        })
    ));

    let check = Uuid::new_v4();
    server
        .store
        .reserve_sandbox(&prepared(check), None, 10, 10)
        .unwrap();
    assert_eq!(
        server.open(&[]),
        Err((Refusal::NotEmpty, vec![BlockReason::UnfinishedCreate]))
    );
    server.store.cancel_reservation(check).unwrap();
    assert_eq!(
        server.open(&[(BlockReason::LocalDisk, 1)]),
        Err((Refusal::NotEmpty, vec![BlockReason::LocalDisk]))
    );
    let node = server.witness.node_instance.take();
    assert_eq!(server.open(&[]), Err((Refusal::NotReady, vec![])));
    server.witness.node_instance = node;

    let state = server.open(&[]).unwrap();
    assert_eq!((state.admission, state.epoch), (Admission::Open, 2));
    server.ready();
    assert_eq!(server.open(&[]), Err((Refusal::WrongState, vec![])));
}

#[test]
fn a_teardown_fence_or_a_passed_deadline_prevents_opening() {
    let directory = tempfile::tempdir().unwrap();
    let mut server = Server::new(&directory.path().join("state.sqlite3"));
    let past = server.now() - 1;
    server
        .store
        .enable_elastic("account", "host", Some(past))
        .unwrap();
    assert_eq!(server.open(&[]), Err((Refusal::NotReady, vec![])));
    let future = server.now() + HOUR;
    server
        .store
        .enable_elastic("account", "host", Some(future))
        .unwrap();
    server
        .store
        .db
        .execute(
            "UPDATE admission_control SET teardown_fence_token = randomblob(16),
                 teardown_fence_operation_id = 'fence', teardown_fence_expires_at_ms = ?1",
            [future as i64],
        )
        .unwrap();
    assert_eq!(server.open(&[]), Err((Refusal::NotReady, vec![])));
    server
        .store
        .db
        .execute(
            "UPDATE admission_control SET teardown_fence_token = NULL,
                 teardown_fence_operation_id = NULL, teardown_fence_expires_at_ms = NULL",
            [],
        )
        .unwrap();
    server.open(&[]).unwrap();
}

#[test]
fn closing_survives_a_restart_and_keeps_existing_sandboxes_working() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("state.sqlite3");
    let mut server = Server::opened(&path);
    let existing = server.ready();
    let creating = Uuid::new_v4();
    assert!(matches!(
        server.admit(creating).unwrap(),
        HostedAdmission::Launch
    ));
    let closed = server.close().unwrap();
    assert_eq!((closed.admission, closed.epoch), (Admission::Closed, 3));
    drop(server);

    let mut store = open_store(&path);
    store.enable_elastic("account", "host", None).unwrap();
    let mut server = Server {
        store,
        witness: witness(),
        operations: 100,
    };
    assert_eq!(server.state(), closed);
    assert!(matches!(
        server.admit(Uuid::new_v4()).unwrap(),
        HostedAdmission::Outcome(CreateOutcome::Rejected {
            reason: RejectionReason::Draining,
            ..
        })
    ));
    assert!(matches!(
        server
            .store
            .reserve_sandbox(&prepared(Uuid::new_v4()), None, 10, 10),
        Err(StoreError::HostedDraining)
    ));

    // A create accepted before closing may finish, and leases may still change.
    let expires = server.now() + HOUR;
    server
        .store
        .publish_hosted(&attempt(creating), &record(creating, expires))
        .unwrap();
    server
        .store
        .stage_hosted_lease(&HostedLeaseChange {
            sandbox: record(existing, expires).sandbox,
            expires_at_ms: expires + HOUR,
            mutation_id: "extend".into(),
            fingerprint: [0; 32],
        })
        .unwrap();

    let reopened = server.open(&[(BlockReason::Awake, 2)]).unwrap();
    assert_eq!((reopened.admission, reopened.epoch), (Admission::Open, 4));
    server.ready();
}

#[test]
fn the_hosted_drain_cannot_reopen_a_closed_server() {
    let directory = tempfile::tempdir().unwrap();
    let mut server = Server::opened(&directory.path().join("state.sqlite3"));
    server.close().unwrap();
    server
        .store
        .db
        .execute("UPDATE hosted_enrollment SET draining = 0", [])
        .unwrap();
    assert!(matches!(
        server.admit(Uuid::new_v4()).unwrap(),
        HostedAdmission::Outcome(CreateOutcome::Rejected {
            reason: RejectionReason::Draining,
            ..
        })
    ));
}

#[test]
fn an_older_runtime_cannot_admit_to_a_closed_server_or_pass_its_deadline() {
    let directory = tempfile::tempdir().unwrap();
    let mut server = Server::opened(&directory.path().join("state.sqlite3"));
    let existing = server.ready();
    let deadline = server.now() + 2 * HOUR;
    server
        .store
        .enable_elastic("account", "host", Some(deadline))
        .unwrap();
    let extend = |expires_at_ms| HostedLeaseChange {
        sandbox: record(existing, 1).sandbox,
        expires_at_ms,
        mutation_id: "extend".into(),
        fingerprint: [0; 32],
    };
    assert!(
        server
            .store
            .stage_hosted_lease(&extend(deadline + 1))
            .unwrap_err()
            .to_string()
            .contains("elastic_lease_deadline")
    );
    server.store.stage_hosted_lease(&extend(deadline)).unwrap();

    let late = Uuid::new_v4();
    server.admit(late).unwrap();
    assert!(
        server
            .store
            .publish_hosted(&attempt(late), &record(late, deadline + 1))
            .unwrap_err()
            .to_string()
            .contains("elastic_lease_deadline")
    );

    server.close().unwrap();
    // The statements an older runtime runs, which has no check of its own.
    let insert = |table: &str| {
        let id = Uuid::new_v4();
        let sql = match table {
            "sandboxes" => {
                "INSERT INTO sandboxes (account_id, id, profile_id, template_id, node_id, state,
                     labels, created_at_ms)
                 VALUES ('local', ?1, 'agent', 'agent', 'node', 'running', '{}', 1)"
            }
            _ => {
                "INSERT INTO hosted_attempts (account_id, host_id, attempt_key, operation_id,
                     fingerprint, runtime_account_id, sandbox_id, disk_mib, outcome)
                 VALUES ('account', 'host', 'old', 'old', x'00', 'local', ?1, 1, '{}')"
            }
        };
        server.store.db.execute(sql, [id]).unwrap_err().to_string()
    };
    assert!(insert("sandboxes").contains("elastic_closed"));
    assert!(insert("hosted_attempts").contains("elastic_closed"));
}

#[test]
fn a_deadline_is_kept_across_restarts_and_limits_unleased_sandboxes() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("state.sqlite3");
    let mut server = Server::opened(&path);
    server
        .store
        .reserve_sandbox(&prepared(Uuid::new_v4()), None, 10, 10)
        .unwrap();
    server
        .store
        .enable_elastic("account", "host", Some(4_000_000_000_000))
        .unwrap();
    assert!(matches!(
        server
            .store
            .reserve_sandbox(&prepared(Uuid::new_v4()), None, 10, 10),
        Err(StoreError::HostedDraining)
    ));
    server.ready();
    server
        .store
        .enable_elastic("account", "host", None)
        .unwrap();
    assert_eq!(
        server.state().lease_deadline.as_deref(),
        Some("2096-10-02T07:06:40Z")
    );
}

#[test]
fn a_repeated_order_returns_the_first_answer_and_a_changed_one_conflicts() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("state.sqlite3");
    let mut server = Server::opened(&path);
    let order = |fingerprint| ElasticOrder {
        operation_id: "close-1",
        fingerprint,
    };
    // A refused order changes nothing, so its ID stays free.
    assert!(matches!(
        server.store.close_elastic(order(b"old"), 1).unwrap(),
        Outcome::Refused {
            reason: Refusal::EpochChanged,
            ..
        }
    ));
    let first = server.store.close_elastic(order(b"close"), 2).unwrap();
    assert!(matches!(first, Outcome::Applied { .. }));
    server.open(&[]).unwrap();
    drop(server);

    let mut store = open_store(&path);
    store.enable_elastic("account", "host", None).unwrap();
    assert_eq!(store.close_elastic(order(b"close"), 2).unwrap(), first);
    assert_eq!(store.elastic_replay(&order(b"close")).unwrap(), Some(first));
    assert_eq!(
        store.elastic_state().unwrap().unwrap().admission,
        Admission::Open
    );
    assert!(matches!(
        store.close_elastic(order(b"changed"), 2).unwrap(),
        Outcome::Refused {
            reason: Refusal::OperationConflict,
            ..
        }
    ));
}

#[test]
fn an_open_server_is_never_empty() {
    let directory = tempfile::tempdir().unwrap();
    let mut server = Server::new(&directory.path().join("state.sqlite3"));
    let open = vec![(BlockReason::AdmissionOpen, 1)];
    assert_eq!(server.reasons(&[]), open);
    server.open(&[]).unwrap();
    assert_eq!(server.reasons(&[]), open);
    server.close().unwrap();
    assert_eq!(server.reasons(&[]), []);
}

#[test]
fn every_catalog_record_that_could_hold_something_blocks() {
    use BlockReason::*;
    let directory = tempfile::tempdir().unwrap();
    let mut server = Server::opened(&directory.path().join("state.sqlite3"));
    let pending = Uuid::new_v4();
    server.admit(pending).unwrap();
    let id = server.ready();
    let local = Uuid::new_v4();
    server
        .store
        .reserve_sandbox(&prepared(local), None, 10, 10)
        .unwrap();
    server
        .store
        .write_reservations([ReservationWrite::Ready(local)])
        .unwrap();
    server.close().unwrap();

    let awake = [(Awake, 2)];
    assert_eq!(
        server.reasons(&awake),
        [
            (Awake, 2),
            (UnfinishedCreate, 1),
            (Unpublished, 1),
            (LeaseActive, 1)
        ]
    );
    // The catalog expects two sandboxes and the node reports one.
    assert!(
        server
            .reasons(&[(Sleeping, 1)])
            .contains(&(Unclassified, 1))
    );
    server
        .store
        .fail_hosted(pending, "failed", "2026-12-28T00:00:00Z".into())
        .unwrap();
    server
        .store
        .begin_reclaim_unpublished(local, i64::MAX)
        .unwrap();
    assert_eq!(
        server.reasons(&awake),
        [
            (Awake, 2),
            (Deleting, 1),
            (Unpublished, 1),
            (LeaseActive, 1)
        ]
    );
    server.store.cancel_unpublished(local).unwrap();
    let awake = [(Awake, 1)];
    assert_eq!(server.reasons(&awake), [(Awake, 1), (LeaseActive, 1)]);

    server.sql(
        "UPDATE hosted_sandboxes SET grant = '{}' WHERE sandbox_id = ?1",
        id,
    );
    assert_eq!(
        server.reasons(&awake),
        [(Awake, 1), (LeaseActive, 1), (AccessActive, 1)]
    );
    server
        .store
        .stage_hosted_lease(&HostedLeaseChange {
            sandbox: record(id, 1).sandbox,
            expires_at_ms: 2,
            mutation_id: "extend".into(),
            fingerprint: [0; 32],
        })
        .unwrap();
    assert!(server.reasons(&awake).contains(&(LeaseActive, 2)));
    server
        .store
        .db
        .execute("DELETE FROM hosted_lease_changes", [])
        .unwrap();

    server.sql(
        "UPDATE sandboxes SET labels = '{\"ppr.ignore\":\"\"}' WHERE id = ?1",
        id,
    );
    assert!(server.reasons(&awake).contains(&(Protected, 1)));
    server.sql("UPDATE sandboxes SET labels = '{}' WHERE id = ?1", id);

    server.sql(
        "UPDATE hosted_sandboxes SET summary = json_set(summary, '$.state', 'moving')
         WHERE sandbox_id = ?1",
        id,
    );
    assert!(server.reasons(&awake).contains(&(Unclassified, 1)));
}

#[test]
fn a_kept_disk_blocks_after_its_lease_until_it_is_released() {
    use BlockReason::*;
    let directory = tempfile::tempdir().unwrap();
    let mut server = Server::opened(&directory.path().join("state.sqlite3"));
    let (expired, stopped) = (server.ready(), server.ready());
    server.close().unwrap();
    server.sql(
        "UPDATE hosted_sandboxes SET expiry_pending = 1 WHERE sandbox_id = ?1",
        expired,
    );
    assert!(server.reasons(&[(Awake, 2)]).contains(&(Deleting, 1)));
    server.store.finish_hosted_expiry(expired).unwrap();
    server.store.mark_sandbox_dead(stopped).unwrap();
    assert_eq!(
        server.reasons(&[]),
        [(Stopped, 2), (LocalDisk, 2), (ExpiredDisk, 1)]
    );
    server
        .store
        .set_hosted_disk(&target(stopped), HostedDisk::Released)
        .unwrap();
    assert_eq!(
        server.reasons(&[]),
        [(Stopped, 1), (LocalDisk, 1), (ExpiredDisk, 1)]
    );
    server
        .store
        .set_hosted_disk(&target(expired), HostedDisk::Released)
        .unwrap();
    assert_eq!(server.reasons(&[]), [(BackupUnfinished, 1)]);
    server.drain_backup_markers();
    assert_eq!(server.reasons(&[]), []);
}

#[test]
fn a_deleted_sandbox_stops_blocking_and_markers_only_count_with_backups() {
    let directory = tempfile::tempdir().unwrap();
    let mut server = Server::opened(&directory.path().join("state.sqlite3"));
    let id = server.ready();
    server.close().unwrap();
    server.store.mark_sandbox_deleted(id).unwrap();
    assert_eq!(server.reasons(&[]), [(BlockReason::BackupUnfinished, 1)]);
    let mut census = server.census(&[]);
    census.backups = false;
    let receipt = server
        .store
        .issue_elastic_receipt(3, NONCE, u64::MAX, &census)
        .unwrap()
        .unwrap();
    assert!(receipt.blockers.is_empty());
}

#[test]
fn a_move_is_finished_as_soon_as_it_is_recorded() {
    let directory = tempfile::tempdir().unwrap();
    let mut server = Server::opened(&directory.path().join("state.sqlite3"));
    let id = server.ready();
    let away = Target {
        host_id: "other".into(),
        generation: 2,
        ..target(id)
    };
    server
        .store
        .supersede_placement(&target(id), &away, None)
        .unwrap();
    server.store.mark_sandbox_deleted(id).unwrap();
    server.drain_backup_markers();
    server.close().unwrap();
    assert_eq!(server.reasons(&[]), []);
    // An unconfirmed record would still block.
    server
        .store
        .db
        .execute(
            "UPDATE hosted_placement_orders SET retirement_confirmed=0",
            [],
        )
        .unwrap();
    assert_eq!(server.reasons(&[]), [(BlockReason::UnfinishedMove, 1)]);
}

#[test]
fn everything_the_node_reports_blocks_and_a_silent_node_is_never_empty() {
    use BlockReason::*;
    let directory = tempfile::tempdir().unwrap();
    let mut server = Server::opened(&directory.path().join("state.sqlite3"));
    server.close().unwrap();
    for reason in [
        Awake,
        Sleeping,
        Stopped,
        Quarantined,
        UnfinishedCreate,
        Deleting,
        LocalDisk,
        BackupUnfinished,
        AccessActive,
        Unclassified,
        InventoryUnavailable,
    ] {
        assert_eq!(server.reasons(&[(reason, 1)]), [(reason, 1)]);
        let sequence = server.receipt(&[(reason, 1)]).sequence;
        assert_eq!(
            server.retire(sequence, &[]),
            Err((Refusal::ReceiptStale, vec![]))
        );
    }
    server.witness.node_instance = None;
    assert_eq!(server.reasons(&[]), [(InventoryUnavailable, 1)]);
}

#[test]
fn retirement_needs_the_newest_receipt_and_is_permanent() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("state.sqlite3");
    let mut server = Server::opened(&path);
    assert_eq!(server.retire(1, &[]), Err((Refusal::WrongState, vec![])));
    server.close().unwrap();
    let stale = Err((Refusal::ReceiptStale, vec![]));
    assert_eq!(server.retire(1, &[]), stale);
    let first = server.receipt(&[]).sequence;
    let second = server.receipt(&[]).sequence;
    assert!(second > first);
    assert_eq!(server.retire(first, &[]), stale);
    // The check is repeated, so something found since the receipt still blocks.
    assert_eq!(
        server.retire(second, &[(BlockReason::LocalDisk, 1)]),
        Err((Refusal::NotEmpty, vec![BlockReason::LocalDisk]))
    );
    let retired = server.retire(second, &[]).unwrap();
    assert_eq!((retired.admission, retired.epoch), (Admission::Retiring, 3));
    assert!(server.receipt(&[]).blockers.is_empty());

    drop(server);
    let mut store = open_store(&path);
    store.enable_elastic("account", "host", None).unwrap();
    let mut server = Server {
        store,
        witness: witness(),
        operations: 100,
    };
    assert_eq!(server.state(), retired);
    let retiring = Err((Refusal::Retiring, vec![]));
    assert_eq!(server.open(&[]), retiring);
    assert_eq!(server.close(), retiring);
    assert!(matches!(
        server.admit(Uuid::new_v4()).unwrap(),
        HostedAdmission::Outcome(CreateOutcome::Rejected { .. })
    ));
}

#[test]
fn a_receipt_is_useless_after_a_restart_a_new_epoch_or_its_expiry() {
    let directory = tempfile::tempdir().unwrap();
    let mut server = Server::opened(&directory.path().join("state.sqlite3"));
    server.close().unwrap();
    let stale = Err((Refusal::ReceiptStale, vec![]));

    let original = server.witness;
    for changed in [
        ElasticWitness {
            boot_id: Uuid::new_v4(),
            ..original
        },
        ElasticWitness {
            runtime_instance: Uuid::new_v4(),
            ..original
        },
        ElasticWitness {
            node_instance: Some(Uuid::new_v4()),
            ..original
        },
    ] {
        server.witness = original;
        let sequence = server.receipt(&[]).sequence;
        server.witness = changed;
        assert_eq!(server.retire(sequence, &[]), stale);
    }
    server.witness = original;

    let sequence = server.receipt(&[]).sequence;
    server
        .store
        .enable_elastic("account", "host", None)
        .unwrap();
    assert_eq!(server.retire(sequence, &[]), stale);
    assert!(server.receipt(&[]).sequence > sequence);

    let sequence = server.receipt(&[]).sequence;
    server.open(&[]).unwrap();
    server.close().unwrap();
    assert_eq!(server.retire(sequence, &[]), stale);
    let census = server.census(&[]);
    assert!(
        server
            .store
            .issue_elastic_receipt(3, NONCE, u64::MAX, &census)
            .unwrap()
            .is_none()
    );

    let (epoch, past) = (server.state().epoch, server.now() - 1);
    let receipt = server
        .store
        .issue_elastic_receipt(epoch, NONCE, past, &census)
        .unwrap()
        .unwrap();
    assert_eq!(server.retire(receipt.sequence, &[]), stale);
}

#[test]
fn the_node_has_the_last_word_before_retirement_commits() {
    let directory = tempfile::tempdir().unwrap();
    let mut server = Server::opened(&directory.path().join("state.sqlite3"));
    server.close().unwrap();
    let closed = server.state();
    let sequence = server.receipt(&[]).sequence;

    // Work that started after the first inventory.
    let busy = server.census(&[(BlockReason::BackupUnfinished, 1)]);
    assert_eq!(
        server.retire_with(sequence, &[], || Some(busy)),
        Err((Refusal::NotEmpty, vec![BlockReason::BackupUnfinished]))
    );
    // A node that stopped answering, or that no longer knows the lock.
    let mut silent = server.census(&[(BlockReason::InventoryUnavailable, 1)]);
    silent.witness.node_instance = None;
    assert_eq!(
        server.retire_with(sequence, &[], || Some(silent)),
        Err((Refusal::NotEmpty, vec![BlockReason::InventoryUnavailable]))
    );
    assert_eq!(
        server.retire_with(sequence, &[], || None),
        Err((Refusal::NotReady, vec![]))
    );
    // Another node process answered.
    let mut restarted = server.census(&[]);
    restarted.witness.node_instance = Some(Uuid::new_v4());
    assert_eq!(
        server.retire_with(sequence, &[], || Some(restarted)),
        Err((Refusal::ReceiptStale, vec![]))
    );
    // The runtime dies while the node holds its lock.
    let died = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        server.retire_with(sequence, &[], || panic!("killed"))
    }));
    assert!(died.is_err());
    assert_eq!(server.state(), closed);

    // A node that is in use is never asked to stop.
    let asked = std::cell::Cell::new(false);
    let refused = server.retire_with(sequence, &[(BlockReason::Awake, 1)], || {
        asked.set(true);
        None
    });
    assert_eq!(refused, Err((Refusal::NotEmpty, vec![BlockReason::Awake])));
    assert!(!asked.get());
    assert_eq!(
        server.retire(sequence, &[]).unwrap().admission,
        Admission::Retiring
    );
}

#[test]
fn a_server_stays_closed_when_the_node_keeps_its_lock() {
    let directory = tempfile::tempdir().unwrap();
    let mut server = Server::opened(&directory.path().join("state.sqlite3"));
    server.close().unwrap();
    let closed = server.state();
    let census = server.census(&[]);
    let order = ElasticOrder {
        operation_id: "open-locked",
        fingerprint: b"open",
    };
    let outcome = server
        .store
        .open_elastic(order, closed.epoch, &census, || false)
        .unwrap();
    assert_eq!(Server::result(outcome), Err((Refusal::NotReady, vec![])));
    assert_eq!(server.state(), closed);
}

#[test]
fn an_existing_lease_cannot_be_moved_past_the_deadline() {
    let directory = tempfile::tempdir().unwrap();
    let mut server = Server::opened(&directory.path().join("state.sqlite3"));
    let (id, granted) = (server.ready(), server.ready());
    let deadline = server.now() + 2 * HOUR;
    let set = |server: &mut Server, deadline| {
        server
            .store
            .enable_elastic("account", "host", Some(deadline))
            .unwrap();
    };
    set(&mut server, deadline);
    let save = |server: &mut Server, id: Uuid, name: &str, expires_at_ms, lease: bool| {
        let resource = id.to_string();
        let mutation = HostedMutation {
            account_id: "account",
            host_id: "host",
            purpose: "patch",
            resource: &resource,
            id: name,
            fingerprint: b"patch",
        };
        let outcome = serde_json::json!({});
        let record = record(id, expires_at_ms);
        if lease {
            server
                .store
                .finish_hosted_lease(id, mutation, &outcome, Some(&record))
        } else {
            server
                .store
                .save_hosted_patch(mutation, &outcome, Some(&record))
        }
        .map_err(|error| error.to_string())
    };
    let stage = |server: &Server, id: Uuid, expires_at_ms| {
        server.store.stage_hosted_lease(&HostedLeaseChange {
            sandbox: record(id, 1).sandbox,
            expires_at_ms,
            mutation_id: "extend".into(),
            fingerprint: [0; 32],
        })
    };
    for lease in [true, false] {
        let late = save(
            &mut server,
            id,
            &format!("late-{lease}"),
            deadline + 1,
            lease,
        );
        assert!(late.unwrap_err().contains("elastic_lease_deadline"));
    }
    save(&mut server, id, "in time", deadline, true).unwrap();

    // The node may already run on a lease granted before the deadline moved,
    // so that one still has to be recorded. Nothing later is.
    stage(&server, granted, deadline).unwrap();
    set(&mut server, deadline - HOUR);
    let later = save(&mut server, granted, "later", deadline + 1, true);
    assert!(later.unwrap_err().contains("elastic_lease_deadline"));
    save(&mut server, granted, "granted", deadline, true).unwrap();
    // Neither is a later deadline needed to change or shorten such a record.
    save(&mut server, granted, "same end", deadline, false).unwrap();
    save(&mut server, granted, "shorter", deadline - 1, false).unwrap();
    let longer = save(&mut server, granted, "longer", deadline, false);
    assert!(longer.unwrap_err().contains("elastic_lease_deadline"));
}
