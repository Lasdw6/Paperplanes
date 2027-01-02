use super::*;
use pp_api::elastic::{self, BlockReason, Blockers};
use std::path::PathBuf;

const STATUS: &str = "/hosted/v1/elastic";
const OPEN: &str = "/hosted/v1/elastic/open";
const CLOSE: &str = "/hosted/v1/elastic/close";
const RETIRE: &str = "/hosted/v1/elastic/retire";
const INVENTORY: &str = "/hosted/v1/elastic/inventory";
const NONCE: &str = "nonce-from-the-caller-1";

/// What the node says about its own storage. `None` is a node that cannot answer.
struct Node {
    census: Mutex<Option<Blockers>>,
    instance: Mutex<Uuid>,
    /// Work that starts after the first inventory of a retire order.
    late: Mutex<Blockers>,
    unlocks: std::sync::atomic::AtomicU32,
}

struct Server {
    routers: HostedRouters,
    signer: Arc<jws::SessionSigner>,
    jwk: wire::PublicJwk,
    trust: (wire::PublicJwk, Vec<u8>),
    node: Arc<Node>,
    directory: tempfile::TempDir,
    listener: tokio::task::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.listener.abort();
    }
}

async fn node_reply(node: Arc<Node>, request: Value) -> Json<Value> {
    let reply = match request["message"]["operation"].as_str().unwrap() {
        "describe" => NodeReply::Capabilities(pp_vmm::FakeVmm::default().capabilities()),
        "placement_boot" => NodeReply::PlacementBoot(
            node.census
                .lock()
                .unwrap()
                .as_ref()
                .and_then(|_| crate::machine_boot_id()),
        ),
        "inventory" => NodeReply::Inventory {
            machines: Vec::new(),
            sleeping: Default::default(),
            away: Default::default(),
            wake_reserve_slots: None,
            untracked_jails: Vec::new(),
            sandbox_record_issues: Vec::new(),
            unused_pool_vms: Vec::new(),
            reattached_paused: Vec::new(),
            warm_pools: Default::default(),
            backup: None,
        },
        "sleep_supported" => NodeReply::SleepSupported(false),
        "start_placement" => NodeReply::HostedReady {
            ready_at_ms: now_ms().unwrap(),
        },
        "hosted_lease_status" => NodeReply::LeaseStatus(pp_vmm::LeaseStatus::Live),
        "placement_given_up" => NodeReply::PlacementGivenUp(None),
        "cancel_idle_sleep" | "delete" | "delete_placement" => NodeReply::Ok,
        "retirement_unlock" => {
            node.unlocks.fetch_add(1, Ordering::SeqCst);
            NodeReply::Ok
        }
        operation @ ("retirement_census" | "retirement_lock") => {
            match node.census.lock().unwrap().clone() {
                Some(mut blockers) => {
                    if operation == "retirement_lock" {
                        blockers.merge(&node.late.lock().unwrap());
                    }
                    NodeReply::RetirementCensus {
                        boot_id: crate::machine_boot_id().unwrap(),
                        instance: *node.instance.lock().unwrap(),
                        backups: false,
                        blockers,
                    }
                }
                None => NodeReply::Error("unknown operation".into()),
            }
        }
        _ => NodeReply::Error("fixture has no reply for operation".into()),
    };
    Json(json!({"node_protocol_version": pp_api::NODE_PROTOCOL_VERSION, "message": reply}))
}

impl Server {
    async fn start(switch: ElasticSwitch) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let node = Arc::new(Node {
            census: Mutex::new(Some(Blockers::default())),
            instance: Mutex::new(Uuid::new_v4()),
            late: Mutex::default(),
            unlocks: Default::default(),
        });
        let socket = tokio::net::UnixListener::bind(directory.path().join("node")).unwrap();
        let listener = tokio::spawn({
            let node = Arc::clone(&node);
            async move {
                let app = Router::new().route(
                    "/node",
                    post(move |Json(request): Json<Value>| node_reply(Arc::clone(&node), request)),
                );
                axum::serve(socket, app).await.unwrap();
            }
        });
        let (_, signer, jwk) = new_key();
        let trust = (new_key().2, new_key().0);
        let routers = Self::routers(directory.path().into(), &jwk, &trust, switch).await;
        Self {
            routers,
            signer: Arc::new(signer),
            jwk,
            trust,
            node,
            directory,
            listener,
        }
    }

    /// Opens the same database in a new runtime process.
    async fn restart(&mut self, switch: ElasticSwitch) {
        self.routers = HostedRouters {
            standalone: Router::new(),
            management: Router::new(),
            data: Router::new(),
        };
        self.routers =
            Self::routers(self.directory.path().into(), &self.jwk, &self.trust, switch).await;
    }

    async fn routers(
        directory: PathBuf,
        jwk: &wire::PublicJwk,
        (root, session): &(wire::PublicJwk, Vec<u8>),
        switch: ElasticSwitch,
    ) -> HostedRouters {
        let (jwk, mut trust) = (jwk.clone(), trust(root.clone()));
        trust.session_key_pkcs8 = session.clone();
        tokio::task::spawn_blocking(move || {
            let set = wire::SignerSetClaims {
                account_id: "fixture".into(),
                root_id: "root-1".into(),
                version: 1,
                signers: vec![wire::Signer {
                    kid: "key".into(),
                    public_jwk: jwk,
                }],
            };
            let path = directory.join("state.sqlite3");
            let started = Instant::now();
            // The previous runtime's background tasks release the lock.
            let mut store = loop {
                match Store::open(&path, "local") {
                    Ok(store) => break store,
                    Err(_) if started.elapsed() < Duration::from_secs(10) => {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Err(error) => panic!("{error}"),
                }
            };
            store
                .pin_hosted_enrollment("fixture", "destination", ORIGIN)
                .unwrap();
            let fingerprint = runtime::hosted::fingerprint(&(
                &set.root_id,
                &trust.bootstrap_issuer,
                jws::digest(jws::point(&trust.root).unwrap()),
            ))
            .unwrap();
            store
                .pin_hosted_data("fixture", "destination", &fingerprint)
                .unwrap();
            store
                .install_hosted_signers("destination", &set, b"fixture", "fixture")
                .unwrap();
            let socket = directory.join("node");
            let uid = std::fs::metadata(&socket).unwrap().uid();
            hosted_routers_with_elastic(
                store,
                RuntimeToken::new("standalone").unwrap(),
                &pp_profile::built_in_profiles().unwrap(),
                Some(NodeClient::new(socket, uid, "fixture".into()).unwrap()),
                NonZeroU32::new(64).unwrap(),
                HostedOptions {
                    enrollment: serde_json::from_value(json!({
                        "account_id": "fixture", "host_id": "destination",
                        "data_origin": ORIGIN, "trust_root_id": "root-1",
                        "profiles": {"agent": {"revision": "rev-1",
                            "lease": {"default_seconds": 120, "maximum_seconds": 300}}}
                    }))
                    .unwrap(),
                    management: HostedManagementCredentials {
                        lifecycle: RuntimeToken::new("lifecycle").unwrap(),
                        customer_delete: RuntimeToken::new("delete").unwrap(),
                    },
                    data: HostedDataCredentials {
                        trust_admin: RuntimeToken::new("signers").unwrap(),
                        local_operator: RuntimeToken::new("operator").unwrap(),
                    },
                    trust,
                },
                switch,
            )
            .unwrap()
        })
        .await
        .unwrap()
    }

    fn app(&self) -> &Router {
        &self.routers.management
    }

    async fn order(&self, path: &str, order: Value) -> (StatusCode, Value) {
        signed(
            self.app(),
            &self.signer,
            path,
            &header(kind(path)),
            &order_claims(order),
        )
        .await
    }

    async fn set(&self, path: &str, operation: &str, epoch: u64) -> Value {
        let (status, body) = self
            .order(path, json!({"operation_id": operation, "epoch": epoch}))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    async fn retire(&self, operation: &str, receipt: &elastic::Receipt) -> Value {
        let (status, body) = self
            .order(
                RETIRE,
                json!({"operation_id": operation, "epoch": receipt.epoch,
                    "receipt": {"nonce": receipt.nonce, "sequence": receipt.sequence}}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    async fn status(&self) -> elastic::Status {
        let (status, bytes) = get_path(self.app(), STATUS, "lifecycle").await;
        assert_eq!(status, StatusCode::OK);
        serde_json::from_slice(&bytes).unwrap()
    }

    async fn inventory(&self, changes: Value) -> (StatusCode, Value) {
        let mut body = json!({"account_id": "fixture", "host_id": "destination",
            "boot_id": crate::machine_boot_id().unwrap(), "epoch": 0, "nonce": NONCE,
            "budget": budget()});
        for (key, value) in changes.as_object().unwrap() {
            body[key] = value.clone();
        }
        post_json(self.app(), INVENTORY, "lifecycle", body).await
    }

    /// Verifies the signed receipt the way a caller has to.
    async fn receipt(&self, epoch: u64) -> elastic::Receipt {
        let status = self.status().await;
        let (code, body) = self.inventory(json!({"epoch": epoch})).await;
        assert_eq!(code, StatusCode::OK, "{body}");
        let signed = jws::Jws::parse(body["receipt"].as_str().unwrap()).unwrap();
        let head: Value = signed.header().unwrap();
        assert_eq!(
            head,
            json!({"alg": "ES256", "typ": elastic::INVENTORY, "kid": status.receipt_key.kid})
        );
        let key = jws::point(&status.receipt_key.public_jwk).unwrap();
        let receipt: elastic::Receipt = signed.verify(&key).unwrap();
        assert_eq!(receipt.iss, status.receipt_issuer);
        assert_eq!(receipt.aud, elastic::RECEIPT_AUDIENCE);
        assert_eq!(receipt.exp - receipt.iat, elastic::RECEIPT_SECONDS);
        assert_eq!(
            (&receipt.account_id, &receipt.host_id, receipt.boot_id),
            (&status.account_id, &status.host_id, status.boot_id)
        );
        assert_eq!(receipt.runtime_instance, status.runtime_instance);
        assert_eq!((receipt.epoch, receipt.nonce.as_str()), (epoch, NONCE));
        assert_eq!(
            receipt.result == elastic::ReceiptResult::Empty,
            receipt.blockers.is_empty()
        );
        receipt
    }

    async fn place(&self, target: &wire::Target) -> (StatusCode, Value) {
        signed(
            self.app(),
            &self.signer,
            PLACE,
            &header(wire_placement::PLACE),
            &place(target),
        )
        .await
    }

    async fn create(&self) -> Value {
        let operation = Uuid::new_v4();
        let (status, body) = post_json(
            self.app(),
            "/hosted/v1/sandboxes",
            "lifecycle",
            json!({"attempt": {"account_id": "fixture", "host_id": "destination",
                    "attempt_key": operation, "operation_id": operation},
                "budget": budget(), "profile_id": "agent", "profile_revision": "rev-1",
                "metadata": {}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }
}

fn budget() -> Value {
    json!({"deadline_ms": now_ms().unwrap() + 10_000, "remaining_ms": 10_000})
}

fn kind(path: &str) -> &'static str {
    match path {
        OPEN => elastic::OPEN,
        CLOSE => elastic::CLOSE,
        _ => elastic::RETIRE,
    }
}

fn order_claims(order: Value) -> Value {
    let now = now_ms().unwrap() / 1000;
    json!({"iss": "https://paperplanes.sh", "aud": elastic::ORDER_AUDIENCE, "iat": now,
        "exp": now + 240, "account_id": "fixture", "host_id": "destination",
        "boot_id": crate::machine_boot_id().unwrap(), "order": order})
}

async fn send(app: &Router, method: &str, path: &str, bearer: &str) -> (StatusCode, Vec<u8>) {
    let response = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method(method)
                .uri(path)
                .header("authorization", format!("Bearer {bearer}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 65536)
        .await
        .unwrap();
    (status, bytes.to_vec())
}

async fn get_path(app: &Router, path: &str, bearer: &str) -> (StatusCode, Vec<u8>) {
    send(app, "GET", path, bearer).await
}

fn on() -> ElasticSwitch {
    ElasticSwitch {
        enabled: true,
        lease_deadline_ms: None,
    }
}

fn refusal(body: &Value) -> &str {
    assert_eq!(body["result"], "refused", "{body}");
    body["reason"].as_str().unwrap()
}

#[test]
fn signed_contract_examples_verify() {
    let fixtures: Value = serde_json::from_str(include_str!(
        "../../../../../../../contracts/runtime-api/hosted-elastic-v1/fixtures.json"
    ))
    .unwrap();
    for case in fixtures["signed"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let jwk: wire::PublicJwk =
            serde_json::from_value(fixtures["public_keys"][case["key"].as_str().unwrap()].clone())
                .unwrap();
        let signed = jws::Jws::parse(case["token"].as_str().unwrap()).unwrap();
        let head: wire::BootstrapHeader = signed.header().unwrap();
        assert_eq!(head.typ, case["typ"].as_str().unwrap(), "{name}");
        let key = jws::point(&jwk).unwrap();
        let verified = match head.typ.as_str() {
            elastic::OPEN | elastic::CLOSE => signed
                .verify::<elastic::Claims<elastic::SetAdmission>>(&key)
                .is_some(),
            elastic::RETIRE => signed
                .verify::<elastic::Claims<elastic::Retire>>(&key)
                .is_some(),
            _ => signed.verify::<elastic::Receipt>(&key).is_some(),
        };
        assert!(verified, "{name}");
        let other = jws::point(&new_key().2).unwrap();
        assert!(signed.verify::<Value>(&other).is_none(), "{name}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_the_switch_the_routes_do_not_exist() {
    let server = Server::start(ElasticSwitch::default()).await;
    let app = server.app();
    let unknown = send(app, "POST", "/hosted/v1/no-such-path", "lifecycle").await;
    assert_eq!(unknown.0, StatusCode::NOT_FOUND);
    for path in [STATUS, OPEN, CLOSE, RETIRE, INVENTORY] {
        for method in ["GET", "POST", "PUT"] {
            assert_eq!(
                send(app, method, path, "lifecycle").await,
                unknown,
                "{method} {path}"
            );
        }
    }
    let (_, bytes) = get_path(app, "/hosted/v1/features", "lifecycle").await;
    assert_eq!(
        String::from_utf8(bytes).unwrap(),
        format!(
            r#"{{"capabilities":["backup_self_test","sandbox_sleep_wake","sandbox_types","sandbox_on_wake","sandbox_cannot_sleep","hosted.placement.v1"],"boot_id":"{}","sandbox_types":{{"restore_source_revision":true}}}}"#,
            crate::machine_boot_id().unwrap()
        )
    );
    assert_eq!(server.place(&target(2)).await.1["state"], "ready");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn elastic_http_rejects_each_untrusted_order_field() {
    let server = Server::start(on()).await;
    let app = server.app();
    assert_eq!(
        features(app).await["capabilities"],
        json!([
            "backup_self_test",
            "sandbox_sleep_wake",
            "sandbox_types",
            "sandbox_on_wake",
            "sandbox_cannot_sleep",
            "hosted.placement.v1",
            "hosted.elastic.v1"
        ])
    );
    for bearer in ["delete", "standalone", "wrong"] {
        assert_eq!(
            get_path(app, STATUS, bearer).await.0,
            StatusCode::FORBIDDEN,
            "{bearer}"
        );
        for path in [CLOSE, INVENTORY] {
            assert_eq!(
                post_json(app, path, bearer, json!({})).await.0,
                StatusCode::FORBIDDEN,
                "{bearer} {path}"
            );
        }
    }
    let order = order_claims(json!({"operation_id": "close-1", "epoch": 1}));
    for (field, value) in [
        ("alg", "none"),
        ("typ", elastic::OPEN),
        ("kid", "!bad"),
        ("kid", "unknown"),
    ] {
        let mut changed = header(elastic::CLOSE);
        changed[field] = json!(value);
        assert_eq!(
            signed(app, &server.signer, CLOSE, &changed, &order).await.0,
            StatusCode::FORBIDDEN,
            "header {field}={value}"
        );
    }
    let now = now_ms().unwrap() / 1000;
    for (path, value) in [
        ("/iss", json!("https://foreign.example")),
        ("/aud", json!(wire_placement::AUDIENCE)),
        ("/account_id", json!("other-tenant")),
        ("/host_id", json!("other-host")),
        ("/exp", json!(now + 400)),
        ("/exp", json!(now)),
        ("/iat", json!(now + 90)),
        ("/order/extra", json!(true)),
        ("/extra", json!(true)),
    ] {
        let mut changed = order.clone();
        let (parent, field) = path.rsplit_once('/').unwrap();
        changed.pointer_mut(parent).unwrap()[field] = value;
        assert_eq!(
            signed(
                app,
                &server.signer,
                CLOSE,
                &header(elastic::CLOSE),
                &changed
            )
            .await
            .0,
            StatusCode::FORBIDDEN,
            "claims {path}"
        );
    }
    let mut rebooted = order.clone();
    rebooted["boot_id"] = json!(Uuid::new_v4());
    assert_eq!(
        signed(
            app,
            &server.signer,
            CLOSE,
            &header(elastic::CLOSE),
            &rebooted
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    let mut nameless = order.clone();
    nameless["order"]["operation_id"] = json!("not an id");
    assert_eq!(
        signed(
            app,
            &server.signer,
            CLOSE,
            &header(elastic::CLOSE),
            &nameless
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        signed(app, &new_key().1, CLOSE, &header(elastic::CLOSE), &order)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    for (changes, expected) in [
        (json!({"nonce": "short"}), StatusCode::BAD_REQUEST),
        (json!({"account_id": "other"}), StatusCode::FORBIDDEN),
        (json!({"boot_id": Uuid::new_v4()}), StatusCode::CONFLICT),
        (json!({"epoch": 9}), StatusCode::CONFLICT),
    ] {
        assert_eq!(
            server.inventory(changes.clone()).await.0,
            expected,
            "{changes}"
        );
    }
    let state = server.status().await.state;
    assert_eq!(
        (state.admission, state.epoch),
        (elastic::Admission::Verifying, 1)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_opens_closes_empties_and_retires() {
    let mut server = Server::start(on()).await;
    let sandbox = target(2);
    assert_eq!(server.create().await["reason"], "draining");
    assert_eq!(server.place(&sandbox).await.1["reason"], "draining");
    let opened = server.set(OPEN, "open-1", 1).await;
    assert_eq!(
        opened,
        json!({"result": "applied", "operation_id": "open-1",
            "state": {"admission": "open", "epoch": 2, "lease_deadline": null}})
    );
    let sandbox = wire::Target {
        sandbox_id: Uuid::new_v4(),
        ..sandbox
    };
    assert_eq!(server.place(&sandbox).await.1["state"], "ready");

    assert_eq!(server.set(CLOSE, "close-1", 2).await["state"]["epoch"], 3);
    assert_eq!(server.create().await["reason"], "draining");
    assert_eq!(server.place(&target(2)).await.1["reason"], "draining");
    let blocked = server.receipt(3).await;
    let reasons: Vec<_> = blocked.blockers.iter().map(|b| b.reason).collect();
    assert_eq!(
        reasons,
        [BlockReason::LeaseActive, BlockReason::Unclassified]
    );
    let text = serde_json::to_string(&blocked).unwrap();
    assert!(!text.contains(&sandbox.sandbox_id.to_string()));
    assert_eq!(
        refusal(&server.retire("retire-0", &blocked).await),
        "receipt_stale"
    );

    assert_eq!(
        delete_target(server.app(), &sandbox, "delete-1").await.0,
        StatusCode::OK
    );
    let before_restart = server.receipt(3).await;
    assert!(before_restart.blockers.is_empty());

    // A new runtime process keeps the state and refuses the old receipt.
    server.restart(on()).await;
    assert_eq!(server.set(CLOSE, "close-1", 2).await["state"]["epoch"], 3);
    assert_eq!(server.create().await["reason"], "draining");
    assert_eq!(
        refusal(&server.retire("retire-1", &before_restart).await),
        "receipt_stale"
    );

    // So does a new node process.
    let old_node = server.receipt(3).await;
    assert!(old_node.sequence > before_restart.sequence);
    *server.node.instance.lock().unwrap() = Uuid::new_v4();
    assert_eq!(
        refusal(&server.retire("retire-1", &old_node).await),
        "receipt_stale"
    );

    // Work that starts between the inventory and the commit is not missed.
    let receipt = server.receipt(3).await;
    server
        .node
        .late
        .lock()
        .unwrap()
        .add(BlockReason::BackupUnfinished, 1);
    let late = server.retire("retire-1", &receipt).await;
    assert_eq!(refusal(&late), "not_empty");
    assert_eq!(
        late["blockers"],
        json!([{"reason": "backup_unfinished", "count": 1}])
    );
    assert_eq!(server.status().await.state.epoch, 3);
    *server.node.late.lock().unwrap() = Blockers::default();
    assert_eq!(server.node.unlocks.load(Ordering::SeqCst), 1);

    let retired = server.retire("retire-1", &receipt).await;
    assert_eq!(retired["state"]["admission"], "retiring");
    assert_eq!(server.retire("retire-1", &receipt).await, retired);
    server.restart(on()).await;
    assert_eq!(server.retire("retire-1", &receipt).await, retired);
    assert_eq!(refusal(&server.set(OPEN, "open-2", 3).await), "retiring");
    assert_eq!(server.create().await["reason"], "draining");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_that_cannot_answer_is_never_empty() {
    let server = Server::start(on()).await;
    *server.node.census.lock().unwrap() = None;
    assert_eq!(refusal(&server.set(OPEN, "open-1", 1).await), "not_ready");
    server.set(CLOSE, "close-1", 1).await;
    let receipt = server.receipt(2).await;
    assert_eq!(receipt.node_instance, None);
    let reasons: Vec<_> = receipt.blockers.iter().map(|b| b.reason).collect();
    assert_eq!(reasons, [BlockReason::InventoryUnavailable]);

    let mut quarantined = Blockers::default();
    quarantined.add(BlockReason::Quarantined, 1);
    *server.node.census.lock().unwrap() = Some(quarantined);
    assert_eq!(
        server.receipt(2).await.blockers[0].reason,
        BlockReason::Quarantined
    );
    *server.node.census.lock().unwrap() = Some(Blockers::default());
    assert!(server.receipt(2).await.blockers.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_create_placement_or_extension_passes_the_lease_deadline() {
    let mut server = Server::start(on()).await;
    server.set(OPEN, "open-1", 1).await;
    let sandbox = target(2);
    let ready = server.place(&sandbox).await.1;
    assert_eq!(ready["state"], "ready");

    let deadline = now_ms().unwrap() + 60_000;
    server
        .restart(ElasticSwitch {
            enabled: true,
            lease_deadline_ms: Some(deadline),
        })
        .await;
    let status = server.status().await;
    assert_eq!(
        runtime::hosted::parse_ms(status.state.lease_deadline.as_deref().unwrap()),
        Some(deadline)
    );
    assert_eq!(server.create().await["reason"], "invalid_lease");
    assert_eq!(server.place(&target(2)).await.1["reason"], "invalid_lease");
    let extend = async |expires_at_ms: u64, mutation: &str| {
        let response = server
            .app()
            .clone()
            .oneshot(
                axum::http::Request::patch("/hosted/v1/sandboxes")
                    .header("authorization", "Bearer lifecycle")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"target": sandbox, "budget": budget(), "mutation_id": mutation,
                            "expected_revision": ready["sandbox"]["revision"],
                            "expires_at": from_ms(expires_at_ms).unwrap()})
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(response.into_body(), 65536)
            .await
            .unwrap();
        serde_json::from_slice::<Value>(&bytes).unwrap()
    };
    let refused = extend(deadline + 1000, "extend-1").await;
    assert_eq!(refused["reason"], "invalid_lease", "{refused}");
}
