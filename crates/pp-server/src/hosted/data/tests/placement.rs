mod elastic;

use super::*;
use crate::node::NodeReply;
use pp_api::placement as wire_placement;
use pp_vmm::Vmm as _;
use std::os::unix::fs::MetadataExt;
use std::sync::{
    Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

const PLACE: &str = "/hosted/v1/placements";
pub(super) const SUPERSEDE: &str = "/hosted/v1/placements/supersede";
pub(super) const CONFIRM: &str = "/hosted/v1/placements/confirm";

#[derive(Default)]
struct NodeFixture {
    probes: AtomicBool,
    starts: AtomicUsize,
    restore_busy: AtomicBool,
    deletes: AtomicUsize,
    supersedes: AtomicUsize,
    stop_busy: AtomicBool,
    awake: AtomicBool,
    given_up: Mutex<Option<pp_vmm::GivenUp>>,
    lose_reply: AtomicBool,
    stop_delay_ms: AtomicUsize,
    server: Mutex<Option<tokio::task::AbortHandle>>,
    power: Mutex<Option<(Uuid, pp_api::power::SleepState)>>,
    restore_stopped: AtomicUsize,
    start_runs: AtomicBool,
    lease_ended: AtomicBool,
    withdrawals: AtomicUsize,
    withdrawn: tokio::sync::Notify,
    backup_fails: AtomicBool,
    backup_delay_ms: AtomicUsize,
    captures: AtomicUsize,
    backup: Mutex<Option<pp_api::StateSnapshot>>,
    creates: AtomicUsize,
    created: tokio::sync::Notify,
}

impl NodeFixture {
    /// The copy here sleeps, unless the test says that it is awake.
    fn power(&self, id: Uuid) -> NodeReply {
        use pp_api::power::SleepState::{Asleep, Awake};
        if self.starts.load(Ordering::SeqCst) == 0 {
            return NodeReply::VmMissing(id);
        }
        let awake = self.awake.load(Ordering::SeqCst);
        NodeReply::Power(pp_api::power::SandboxPower {
            generation: 1,
            boot: 1,
            power: if awake { Awake } else { Asleep },
            wake_reason: None,
            snapshot_bytes: 0,
            pause_ms: 0,
            parked_at_ms: (!awake).then_some(1_000),
            waiting_for_boot_confirmation: false,
            on_wake: None,
            cannot_sleep: None,
        })
    }

    fn backup(&self, request: &Value) -> NodeReply {
        use crate::backup::Reply;
        let mut backup = self.backup.lock().unwrap();
        if request["operation"] == "capture" {
            if self.backup_fails.load(Ordering::SeqCst) {
                return NodeReply::Backup(Reply::Error(pp_api::BackupError::Capture));
            }
            *backup = Some(pp_api::StateSnapshot {
                id: Uuid::new_v4(),
                status: pp_api::BackupStatus::Complete,
                source: serde_json::from_value(request["sandbox"].clone()).unwrap(),
                captured_at_ms: 2_000,
                checked_at_ms: None,
                uploaded_bytes: None,
                restore_bytes: None,
                generation: None,
                error: None,
            });
        }
        NodeReply::Backup(match backup.clone() {
            Some(backup) => Reply::Snapshot(backup),
            None => Reply::Error(pp_api::BackupError::Missing),
        })
    }
}

async fn placement_fixture() -> (
    HostedRouters,
    jws::SessionSigner,
    Arc<NodeFixture>,
    tempfile::TempDir,
) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("node");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let uid = std::fs::metadata(&path).unwrap().uid();
    let node = Arc::new(NodeFixture::default());
    let server = tokio::spawn({
        let node = Arc::clone(&node);
        async move {
            let app = Router::new().route("/node", post(move |Json(request): Json<Value>| {
                let node = Arc::clone(&node);
                async move {
                    let reply = match request["message"]["operation"].as_str().unwrap() {
                        "describe" => NodeReply::Capabilities(pp_vmm::FakeVmm::default().capabilities()),
                        "placement_boot" => NodeReply::PlacementBoot(
                            node.probes.load(Ordering::SeqCst).then(|| crate::machine_boot_id().unwrap())
                        ),
                        "inventory" => NodeReply::Inventory {
                            machines: Vec::new(),
                            sleeping: node.power.lock().unwrap().iter().copied().collect(), away: Default::default(), wake_reserve_slots: None,
                            untracked_jails: Vec::new(), sandbox_record_issues: Vec::new(), unused_pool_vms: Vec::new(), reattached_paused: Vec::new(),
                            warm_pools: Default::default(), backup: None,
                        },
                        "sleep_supported" => NodeReply::SleepSupported(false),
                        "cancel_idle_sleep" => NodeReply::Ok,
                        "start_placement" => {
                            node.starts.fetch_add(1, Ordering::SeqCst);
                            if node.start_runs.load(Ordering::SeqCst) {
                                node.withdrawn.notified().await;
                                NodeReply::PlacementStopped {
                                    retained: false,
                                    reason: Some("order_withdrawn".into()),
                                }
                            } else if node.restore_busy.load(Ordering::SeqCst) {
                                NodeReply::SleepBusy
                            } else {
                                match node.restore_stopped.load(Ordering::SeqCst) {
                                    1 => NodeReply::PlacementStopped {
                                        retained: true,
                                        reason: Some("snapshot_damaged".into()),
                                    },
                                    2 => NodeReply::PlacementStopped { retained: false, reason: None },
                                    _ => NodeReply::HostedReady { ready_at_ms: now_ms().unwrap() },
                                }
                            }
                        }
                        "hosted_create" => {
                            node.creates.fetch_add(1, Ordering::SeqCst);
                            node.created.notified().await;
                            NodeReply::HostedReady { ready_at_ms: now_ms().unwrap() }
                        }
                        "withdraw_start" => {
                            node.withdrawals.fetch_add(1, Ordering::SeqCst);
                            node.withdrawn.notify_one();
                            NodeReply::Ok
                        }
                        "hosted_lease_status" => NodeReply::LeaseStatus(
                            if node.lease_ended.load(Ordering::SeqCst) {
                                pp_vmm::LeaseStatus::Retired { lease: None, expired: true }
                            } else if node.starts.load(Ordering::SeqCst) == 0 {
                                pp_vmm::LeaseStatus::Missing
                            } else {
                                pp_vmm::LeaseStatus::Live
                            },
                        ),
                        "power" => node.power(
                            serde_json::from_value(request["message"]["id"].clone()).unwrap(),
                        ),
                        "backup" => {
                            let request = &request["message"]["request"];
                            if request["operation"] == "capture" {
                                node.captures.fetch_add(1, Ordering::SeqCst);
                                let delay = node.backup_delay_ms.load(Ordering::SeqCst);
                                tokio::time::sleep(Duration::from_millis(delay as u64)).await;
                            }
                            node.backup(request)
                        }
                        "supersede_placement" => {
                            node.supersedes.fetch_add(1, Ordering::SeqCst);
                            let delay = node.stop_delay_ms.load(Ordering::SeqCst);
                            if delay != 0 { tokio::time::sleep(Duration::from_millis(delay as u64)).await; }
                            if node.stop_busy.load(Ordering::SeqCst) {
                                NodeReply::SleepBusy
                            } else if node.awake.load(Ordering::SeqCst) {
                                NodeReply::PlacementAwake
                            } else {
                                *node.given_up.lock().unwrap() = Some(pp_vmm::GivenUp {
                                    released: serde_json::from_value(
                                        request["message"]["release"].clone(),
                                    )
                                    .unwrap(),
                                });
                                if node.lose_reply.swap(false, Ordering::SeqCst) {
                                    NodeReply::Error("the answer was lost".into())
                                } else {
                                NodeReply::PlacementRetired { stopped_current: true, release: None }
                                }
                            }
                        }
                        "placement_given_up" => {
                            NodeReply::PlacementGivenUp(node.given_up.lock().unwrap().clone())
                        }
                        "placement_final_snapshot" => NodeReply::PlacementFinalSnapshot(
                            match &*node.backup.lock().unwrap() {
                                Some(backup) => pp_api::placement::FinalSnapshot::Known {
                                    snapshot_id: backup.id,
                                    generation: 2,
                                    disk: None,
                                },
                                None => pp_api::placement::FinalSnapshot::None,
                            },
                        ),
                        "delete_placement" | "delete" => {
                            node.deletes.fetch_add(1, Ordering::SeqCst);
                            // The node forgets a deleted copy soon.
                            *node.given_up.lock().unwrap() = None;
                            NodeReply::Ok
                        }
                        _ => NodeReply::Error("fixture has no reply for operation".into()),
                    };
                    Json(json!({"node_protocol_version": pp_api::NODE_PROTOCOL_VERSION, "message": reply}))
                }
            }));
            axum::serve(listener, app).await.unwrap();
        }
    });
    *node.server.lock().unwrap() = Some(server.abort_handle());
    let (_, signer, jwk) = new_key();
    let hosted = tokio::task::spawn_blocking(move || {
        let set = wire::SignerSetClaims {
            account_id: "fixture".into(), root_id: "root-1".into(), version: 1,
            signers: ["key", "next", "!bad"].into_iter().map(|kid| wire::Signer {
                kid: kid.into(), public_jwk: jwk.clone(),
            }).collect(),
        };
        let root = new_key().2;
        let mut store = Store::in_memory("local").unwrap();
        store.pin_hosted_enrollment("fixture", "destination", ORIGIN).unwrap();
        let trust = trust(root);
        let fingerprint = runtime::hosted::fingerprint(&(
            &set.root_id, &trust.bootstrap_issuer, jws::digest(jws::point(&trust.root).unwrap()),
        )).unwrap();
        store.pin_hosted_data("fixture", "destination", &fingerprint).unwrap();
        store.install_hosted_signers("destination", &set, b"fixture", "fixture").unwrap();
        hosted_routers(
            store, RuntimeToken::new("standalone").unwrap(),
            &pp_profile::built_in_profiles().unwrap(), Some(NodeClient::new(path, uid, "fixture".into()).unwrap()),
            NonZeroU32::new(64).unwrap(), HostedOptions {
                enrollment: serde_json::from_value(json!({
                    "account_id":"fixture", "host_id":"destination", "data_origin":ORIGIN, "trust_root_id":"root-1",
                    "profiles":{"agent":{"revision":"rev-1","lease":{"default_seconds":120,"maximum_seconds":300}}}
                })).unwrap(),
                management: HostedManagementCredentials {
                    lifecycle: RuntimeToken::new("lifecycle").unwrap(),
                    customer_delete: RuntimeToken::new("delete").unwrap(),
                },
                data: HostedDataCredentials {
                    trust_admin: RuntimeToken::new("signers").unwrap(),
                    local_operator: RuntimeToken::new("operator").unwrap(),
                },
                trust,
            }
        ).unwrap()
    }).await.unwrap();
    (hosted, signer, node, directory)
}

fn target(generation: u64) -> wire::Target {
    wire::Target {
        account_id: "fixture".into(),
        host_id: "destination".into(),
        sandbox_id: Uuid::new_v4(),
        generation,
    }
}

fn claims(target: &wire::Target, body: Value) -> Value {
    let now = now_ms().unwrap() / 1000;
    json!({"iss":"https://paperplanes.sh","aud":wire_placement::AUDIENCE,
        "iat":now,"exp":now+240,"boot_id": crate::machine_boot_id().unwrap(),
        "target":target,"order":body})
}

fn place(target: &wire::Target) -> Value {
    let now = now_ms().unwrap();
    claims(
        target,
        json!({
            "operation_id": format!("place-{}-{}", target.sandbox_id, target.generation), "profile_id":"agent", "profile_revision":"rev-1",
            "source":{"kind":"snapshot","snapshot_id":Uuid::new_v4(),"generation":target.generation-1},
            "predecessor":{"account_id":target.account_id, "host_id":"source", "sandbox_id":target.sandbox_id,
                "generation":target.generation-1},
            "fence":{"kind":"runtime_released","evidence_id":"evidence"},
            "revision_floor":3,"lease_expires_at":from_ms(now+120_000).unwrap(),
            "lease_maximum_at":from_ms(now+240_000).unwrap(),"metadata":{}
        }),
    )
}

pub(super) fn header(kind: &str) -> Value {
    json!({"alg":"ES256","typ":kind,"kid":"key"})
}

fn fallback(target: &wire::Target, generation: u64, snapshot: Uuid) -> Value {
    let mut wire = place(target);
    let order = &mut wire["order"];
    let fence = &order["fence"];
    let earlier = |generation, host: &str| wire::Target {
        generation,
        host_id: host.into(),
        ..target.clone()
    };
    let hops: Vec<_> = (generation + 1..target.generation)
        .map(|hop| {
            json!({"target":earlier(hop, "source"),
            "started_from":{"kind":"snapshot","snapshot_id":snapshot},"fence":fence})
        })
        .collect();
    order["fallback"] = json!({
        "latest_confirmed_snapshot_id":snapshot,
        "snapshot_release":{"target":earlier(generation, "snapshot-host"),"fence":fence},
        "superseded":hops
    });
    order["source"] = json!({"kind":"snapshot","snapshot_id":snapshot,"generation":generation});
    wire
}

pub(super) async fn post_json(
    app: &Router,
    path: &str,
    bearer: &str,
    body: Value,
) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(
            axum::http::Request::post(path)
                .header("authorization", format!("Bearer {bearer}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 65536)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

pub(super) async fn signed(
    app: &Router,
    signer: &jws::SessionSigner,
    path: &str,
    header: &Value,
    claims: &Value,
) -> (StatusCode, Value) {
    let order = signer.sign(header, claims).unwrap();
    post_json(
        app,
        path,
        "lifecycle",
        json!({"signed_order":order,
            "budget":{"deadline_ms":now_ms().unwrap()+10_000,"remaining_ms":10_000}
        }),
    )
    .await
}

async fn features(app: &Router) -> Value {
    features_at(app, "/hosted/v1/features").await
}

async fn waits_for_confirmation(app: &Router) -> bool {
    // Released Pilots refuse fields they do not know, so they never see this one.
    assert!(features(app).await.get("placement").is_none());
    let reply = features_at(app, "/hosted/v1/features?placement=1").await;
    assert_eq!(reply["placement"]["boot_id"], reply["boot_id"]);
    reply["placement"]["waits_for_confirmation"]
        .as_bool()
        .unwrap()
}

async fn features_at(app: &Router, path: &str) -> Value {
    let response = app
        .clone()
        .oneshot(
            axum::http::Request::get(path)
                .header("authorization", "Bearer lifecycle")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 65536)
            .await
            .unwrap(),
    )
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn placement_http_rejects_each_untrusted_order_field() {
    let (routers, signer, node, _directory) = placement_fixture().await;
    let app = &routers.management;
    node.probes.store(true, Ordering::SeqCst);
    let target = target(2);
    let order = place(&target);
    for (field, value) in [
        ("alg", "none"),
        ("typ", wire_placement::CONFIRM),
        ("kid", "!bad"),
        ("kid", "unknown"),
    ] {
        let mut modified = header(wire_placement::PLACE);
        modified[field] = json!(value);
        assert_eq!(
            signed(app, &signer, PLACE, &modified, &order).await.0,
            StatusCode::FORBIDDEN,
            "header {field}={value}"
        );
    }
    let now = now_ms().unwrap() / 1000;
    for (path, value) in [
        ("/iss", json!("https://foreign.example")),
        ("/aud", json!("different-service")),
        ("/target/host_id", json!("other-host")),
        ("/target/account_id", json!("other-tenant")),
        ("/target/generation", json!(0)),
        ("/target/generation", json!(9_007_199_254_740_992u64)),
        ("/target/sandbox_id", json!(Uuid::nil())),
        ("/exp", json!(now)),
        ("/exp", json!(now + 301)),
        ("/iat", json!(now + 90)),
    ] {
        let mut modified = order.clone();
        if path == "/exp" && value == json!(now) {
            modified["iat"] = json!(now - 60);
        }
        *modified.pointer_mut(path).unwrap() = value;
        assert_eq!(
            signed(
                app,
                &signer,
                PLACE,
                &header(wire_placement::PLACE),
                &modified
            )
            .await
            .0,
            StatusCode::FORBIDDEN,
            "claims {path}={}",
            modified.pointer(path).unwrap()
        );
    }
    let forged = new_key().1;
    assert_eq!(
        signed(app, &forged, PLACE, &header(wire_placement::PLACE), &order)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    // Only an accepted signature for this server and account counts as an order.
    assert!(!waits_for_confirmation(app).await);
    let mut successor = target.clone();
    successor.generation += 1;
    let mut command = claims(&target, json!({"successor":successor}));
    command["boot_id"] = json!(Uuid::new_v4());
    assert_eq!(
        signed(
            app,
            &signer,
            SUPERSEDE,
            &header(wire_placement::SUPERSEDE),
            &command
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    // It counts even if it came for an earlier boot and changed nothing here.
    assert!(waits_for_confirmation(app).await);
    assert_eq!(node.starts.load(Ordering::SeqCst), 0);
    assert_eq!(
        signed(app, &signer, PLACE, &header(wire_placement::PLACE), &order)
            .await
            .1["state"],
        "ready"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn placement_http_requires_source_proof_and_replays_the_exact_attempt() {
    let (routers, signer, node, _directory) = placement_fixture().await;
    let app = &routers.management;
    assert!(features(app).await.get("boot_id").is_none());
    node.probes.store(true, Ordering::SeqCst);
    assert_eq!(
        features(app).await["boot_id"],
        json!(crate::machine_boot_id().unwrap())
    );
    let target = target(4);
    let order = place(&target);
    for (path, value) in [
        ("/order/predecessor/account_id", json!("other-tenant")),
        ("/order/predecessor/host_id", json!(&target.host_id)),
        ("/order/predecessor/sandbox_id", json!(Uuid::new_v4())),
        ("/order/predecessor/generation", json!(2)),
        ("/order/source/generation", json!(2)),
        ("/order/fence", json!({"kind":"local_retained_disk"})),
    ] {
        let mut modified = order.clone();
        *modified.pointer_mut(path).unwrap() = value;
        assert_eq!(
            signed(
                app,
                &signer,
                PLACE,
                &header(wire_placement::PLACE),
                &modified
            )
            .await
            .0,
            StatusCode::BAD_REQUEST,
            "source {path}"
        );
    }
    let fallback = fallback(&target, 1, Uuid::new_v4());
    for (path, value) in [
        (
            "/order/fallback/latest_confirmed_snapshot_id",
            json!(Uuid::new_v4()),
        ),
        ("/order/fallback/superseded", json!([])),
        (
            "/order/fallback/superseded/0/started_from/snapshot_id",
            json!(Uuid::nil()),
        ),
        ("/order/fallback/superseded/1/target/generation", json!(2)),
        (
            "/order/fallback/superseded/0/target/account_id",
            json!("other-tenant"),
        ),
        (
            "/order/fallback/superseded/0/target/sandbox_id",
            json!(Uuid::new_v4()),
        ),
        ("/order/fallback/superseded/0/target/generation", json!(3)),
        (
            "/order/fallback/snapshot_release/target/generation",
            json!(2),
        ),
        (
            "/order/fallback/snapshot_release/target/account_id",
            json!("other-tenant"),
        ),
        (
            "/order/fallback/snapshot_release/target/sandbox_id",
            json!(Uuid::new_v4()),
        ),
        (
            "/order/fallback/snapshot_release/fence",
            json!({"kind":"local_retained_disk"}),
        ),
        (
            "/order/fallback/superseded/0/fence",
            json!({"kind":"local_retained_disk"}),
        ),
    ] {
        let mut modified = fallback.clone();
        *modified.pointer_mut(path).unwrap() = value;
        assert_eq!(
            signed(
                app,
                &signer,
                PLACE,
                &header(wire_placement::PLACE),
                &modified
            )
            .await
            .0,
            StatusCode::BAD_REQUEST,
            "fallback {path}"
        );
    }
    let mut missing_release = fallback.clone();
    missing_release["order"]["fallback"]
        .as_object_mut()
        .unwrap()
        .remove("snapshot_release");
    assert_eq!(
        signed(
            app,
            &signer,
            PLACE,
            &header(wire_placement::PLACE),
            &missing_release
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    let mut reversed = fallback.clone();
    reversed["order"]["fallback"]["superseded"]
        .as_array_mut()
        .unwrap()
        .swap(0, 1);
    assert_eq!(
        signed(
            app,
            &signer,
            PLACE,
            &header(wire_placement::PLACE),
            &reversed
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    let (status, ready) = signed(
        app,
        &signer,
        PLACE,
        &header(wire_placement::PLACE),
        &fallback,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ready["state"], "ready");
    assert_eq!(
        signed(
            app,
            &signer,
            PLACE,
            &header(wire_placement::PLACE),
            &fallback
        )
        .await
        .1,
        ready
    );
    assert_eq!(node.starts.load(Ordering::SeqCst), 1);
    let mut conflicting = fallback;
    conflicting["order"]["metadata"]["label"] = json!("changed");
    assert_eq!(
        signed(
            app,
            &signer,
            PLACE,
            &header(wire_placement::PLACE),
            &conflicting
        )
        .await
        .1["reason"],
        "idempotency_conflict"
    );
    assert_eq!(
        signed(
            app,
            &signer,
            CONFIRM,
            &header(wire_placement::CONFIRM),
            &claims(&target, json!({}))
        )
        .await
        .0,
        StatusCode::OK
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn placement_http_delete_and_unseen_supersede_fence_late_orders() {
    let (routers, signer, node, _directory) = placement_fixture().await;
    let app = &routers.management;
    node.probes.store(true, Ordering::SeqCst);
    let deleted = target(2);
    let (status, body) = post_json(
        app,
        "/hosted/v1/sandboxes/delete",
        "delete",
        json!({
            "target":deleted,"operation_id":"delete-delayed","originating_key_id":"key",
            "budget":{"deadline_ms":now_ms().unwrap()+10_000,"remaining_ms":10_000}
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["state"], "absent");
    assert_eq!(
        signed(
            app,
            &signer,
            PLACE,
            &header(wire_placement::PLACE),
            &place(&deleted)
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    let later = wire::Target {
        generation: 3,
        ..deleted
    };
    assert_eq!(
        signed(
            app,
            &signer,
            PLACE,
            &header(wire_placement::PLACE),
            &place(&later)
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    let old = target(2);
    let successor = wire::Target {
        generation: 3,
        host_id: "other-host".into(),
        ..old.clone()
    };
    let supersede = claims(&old, json!({"successor":successor}));
    for (field, value) in [
        ("account_id", json!("other-tenant")),
        ("sandbox_id", json!(Uuid::new_v4())),
        ("generation", json!(4)),
    ] {
        let mut modified = supersede.clone();
        modified["order"]["successor"][field] = value;
        assert_eq!(
            signed(
                app,
                &signer,
                SUPERSEDE,
                &header(wire_placement::SUPERSEDE),
                &modified
            )
            .await
            .0,
            StatusCode::BAD_REQUEST,
            "successor {field}"
        );
    }
    for _ in 0..2 {
        assert_eq!(
            signed(
                app,
                &signer,
                SUPERSEDE,
                &header(wire_placement::SUPERSEDE),
                &supersede
            )
            .await
            .0,
            StatusCode::OK
        );
    }
    assert_eq!(
        signed(
            app,
            &signer,
            PLACE,
            &header(wire_placement::PLACE),
            &place(&old)
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    assert_eq!(node.starts.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn placement_http_delete_cancels_a_pending_restore_and_replays_absence() {
    let (routers, signer, node, _directory) = placement_fixture().await;
    let app = &routers.management;
    node.probes.store(true, Ordering::SeqCst);
    node.restore_busy.store(true, Ordering::SeqCst);
    let target = target(2);
    let order = place(&target);
    assert_eq!(
        signed(app, &signer, PLACE, &header(wire_placement::PLACE), &order)
            .await
            .1["state"],
        "pending"
    );
    let request = json!({
        "target": target, "operation_id": "delete-while-restoring", "originating_key_id": "key",
        "budget": {"deadline_ms": now_ms().unwrap()+10_000, "remaining_ms": 10_000}
    });
    let (status, receipt) = post_json(
        app,
        "/hosted/v1/sandboxes/delete",
        "delete",
        request.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(receipt["state"], "absent");
    assert_eq!(
        post_json(app, "/hosted/v1/sandboxes/delete", "delete", request).await,
        (status, receipt)
    );
    node.restore_busy.store(false, Ordering::SeqCst);
    assert_eq!(
        signed(app, &signer, PLACE, &header(wire_placement::PLACE), &order)
            .await
            .0,
        StatusCode::CONFLICT
    );
    assert_eq!(node.starts.load(Ordering::SeqCst), 1);
    assert_eq!(node.deletes.load(Ordering::SeqCst), 1);
}

/// The answer of a start can get lost, and the sandbox can end before anyone asks again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_keeps_its_answer_after_the_sandbox_ended() {
    for deleted in [false, true] {
        let (routers, signer, node, _directory) = placement_fixture().await;
        let app = &routers.management;
        node.probes.store(true, Ordering::SeqCst);
        let target = target(2);
        let mut order = place(&target);
        order["order"]["lease_expires_at"] = json!(from_ms(now_ms().unwrap() + 3_000).unwrap());
        let (_, started) =
            signed(app, &signer, PLACE, &header(wire_placement::PLACE), &order).await;
        assert_eq!(started["state"], "ready", "{started}");
        assert_eq!(started["sandbox"]["state"], "running");

        node.lease_ended.store(true, Ordering::SeqCst);
        let get = || async {
            post_json(
                app,
                "/hosted/v1/sandboxes/get",
                "lifecycle",
                json!({"target": target}),
            )
            .await
        };
        let ended = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let (status, current) = get().await;
                assert_eq!(status, StatusCode::OK, "{current}");
                if current["state"] == "expired" {
                    break current;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();
        assert!(ended["revision"].as_u64() > started["sandbox"]["revision"].as_u64());

        if deleted {
            let (_, receipt) = delete_target(app, &target, "delete-after-the-end").await;
            assert_eq!(receipt["state"], "absent", "{receipt}");
            assert_eq!(get().await.0, StatusCode::NOT_FOUND);
        }
        for fence in [false, true] {
            let (status, answer) = post_json(
                app,
                "/hosted/v1/create-status",
                "lifecycle",
                json!({"attempt": started["attempt"], "fence_if_missing": fence}),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{answer}");
            assert_eq!(answer["state"], "ready", "{answer}");
            assert_eq!(answer["attempt"], started["attempt"]);
            assert_eq!(answer["sandbox"]["target"], started["sandbox"]["target"]);
            if deleted {
                assert_eq!(answer["sandbox"]["state"], "deleted", "{answer}");
                assert!(answer["sandbox"]["revision"].as_u64() > ended["revision"].as_u64());
            } else {
                // `get` gives the current state of a copy that is still there.
                assert_eq!(answer, started);
            }
        }
        assert_eq!(node.starts.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn superseding_an_unseen_generation_requires_the_node_to_stop_the_older_copy() {
    let (routers, signer, node, _directory) = placement_fixture().await;
    let app = &routers.management;
    node.probes.store(true, Ordering::SeqCst);
    let running = target(2);
    let reply = signed(
        app,
        &signer,
        PLACE,
        &header(wire_placement::PLACE),
        &place(&running),
    )
    .await;
    assert_eq!(reply.1["state"], "ready", "{reply:?}");
    let unseen = wire::Target {
        generation: 3,
        ..running.clone()
    };
    let successor = wire::Target {
        generation: 4,
        host_id: "elsewhere".into(),
        ..running.clone()
    };
    let command = claims(&unseen, json!({"successor":successor}));
    node.stop_busy.store(true, Ordering::SeqCst);
    let reply = signed(
        app,
        &signer,
        SUPERSEDE,
        &header(wire_placement::SUPERSEDE),
        &command,
    )
    .await;
    assert_eq!(reply.0, StatusCode::SERVICE_UNAVAILABLE, "{reply:?}");
    assert_eq!(node.supersedes.load(Ordering::SeqCst), 1);
    let reply = signed(
        app,
        &signer,
        CONFIRM,
        &header(wire_placement::CONFIRM),
        &claims(&running, json!({})),
    )
    .await;
    // Nothing is given up before the node has answered.
    assert_eq!(reply.0, StatusCode::OK, "{reply:?}");
    node.stop_busy.store(false, Ordering::SeqCst);
    let reply = signed(
        app,
        &signer,
        SUPERSEDE,
        &header(wire_placement::SUPERSEDE),
        &command,
    )
    .await;
    assert_eq!(reply.0, StatusCode::OK, "{reply:?}");
    assert_eq!(node.supersedes.load(Ordering::SeqCst), 2);
    // A retry can refresh the snapshot result without repeating the stop.
    node.stop_busy.store(true, Ordering::SeqCst);
    let replay = signed(
        app,
        &signer,
        SUPERSEDE,
        &header(wire_placement::SUPERSEDE),
        &command,
    )
    .await;
    assert_eq!(replay.0, StatusCode::OK, "{replay:?}");
    assert_eq!(node.supersedes.load(Ordering::SeqCst), 2);
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LocalPlacement {
    Running,
    KeptDisk,
    FailedBeforeDisk,
    NeverSeen,
    Deleted,
    Sleeping,
    FallingAsleep,
    Waking,
    CreatePending,
    BackupRunning,
    CommandRunning,
    Superseded,
}

#[derive(Clone, Copy, Debug)]
enum PlacementAction {
    Place,
    Confirm,
    Supersede,
    Delete,
}

async fn delete_target(
    app: &Router,
    target: &wire::Target,
    operation_id: &str,
) -> (StatusCode, Value) {
    post_json(
        app,
        "/hosted/v1/sandboxes/delete",
        "delete",
        json!({
            "target":target, "operation_id":operation_id, "originating_key_id":"key",
            "budget":{"deadline_ms":now_ms().unwrap()+10_000,"remaining_ms":10_000}
        }),
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn placement_http_local_transition_matrix() {
    use LocalPlacement::*;
    use PlacementAction::*;
    let ok = StatusCode::OK;
    let conflict = StatusCode::CONFLICT;
    let missing = StatusCode::NOT_FOUND;
    let cases = [
        (Running, [conflict, ok, ok, ok]),
        (KeptDisk, [ok, ok, ok, ok]),
        (FailedBeforeDisk, [ok, missing, ok, ok]),
        (NeverSeen, [ok, missing, ok, ok]),
        (Deleted, [conflict, conflict, conflict, ok]),
        (Sleeping, [conflict, ok, ok, ok]),
        (FallingAsleep, [conflict, ok, ok, ok]),
        (Waking, [conflict, ok, ok, ok]),
        (CreatePending, [conflict, missing, ok, ok]),
        (BackupRunning, [conflict, ok, ok, ok]),
        (
            CommandRunning,
            [conflict, ok, StatusCode::SERVICE_UNAVAILABLE, ok],
        ),
        (Superseded, [conflict, conflict, ok, ok]),
    ];
    for (initial, expected) in cases {
        for (action, expected_status) in [Place, Confirm, Supersede, Delete]
            .into_iter()
            .zip(expected)
        {
            let (routers, signer, node, _directory) = placement_fixture().await;
            let app = &routers.management;
            node.probes.store(true, Ordering::SeqCst);
            let original = target(2);
            let first = place(&original);
            let mode = match initial {
                KeptDisk => 1,
                FailedBeforeDisk => 2,
                _ => 0,
            };
            let next = wire::Target {
                generation: 3,
                ..original.clone()
            };
            if initial == CreatePending {
                node.restore_busy.store(true, Ordering::SeqCst);
            }
            if initial != NeverSeen {
                node.restore_stopped.store(mode, Ordering::SeqCst);
                let seeded =
                    signed(app, &signer, PLACE, &header(wire_placement::PLACE), &first).await;
                assert_eq!(seeded.0, ok, "{initial:?} seed: {seeded:?}");
                match initial {
                    KeptDisk => {
                        assert_eq!(seeded.1["state"], "failed");
                        assert_eq!(seeded.1["reason"], "snapshot_damaged");
                        assert_eq!(seeded.1["message"], "The backup is damaged.");
                        assert!(seeded.1.get("released_at").is_none());
                    }
                    FailedBeforeDisk => {
                        assert_eq!(seeded.1["state"], "failed");
                        assert!(seeded.1.get("released_at").is_some());
                    }
                    CreatePending => assert_eq!(seeded.1["state"], "pending"),
                    _ => assert_eq!(seeded.1["state"], "ready"),
                }
                node.restore_stopped.store(0, Ordering::SeqCst);
                if initial == Deleted {
                    let deleted = delete_target(app, &original, "seed-delete").await;
                    assert_eq!(
                        (deleted.0, &deleted.1["state"]),
                        (ok, &json!("absent")),
                        "{deleted:?}"
                    );
                }
            }
            let power = match initial {
                Sleeping => Some(pp_api::power::SleepState::Asleep),
                FallingAsleep => Some(pp_api::power::SleepState::Sleeping),
                Waking => Some(pp_api::power::SleepState::Waking),
                _ => None,
            };
            *node.power.lock().unwrap() = power.map(|state| (original.sandbox_id, state));
            if initial == CommandRunning {
                node.stop_busy.store(true, Ordering::SeqCst);
            }
            let successor = if initial == Superseded {
                wire::Target {
                    host_id: "elsewhere".into(),
                    ..next.clone()
                }
            } else {
                next.clone()
            };
            if initial == Superseded {
                let seeded = signed(
                    app,
                    &signer,
                    SUPERSEDE,
                    &header(wire_placement::SUPERSEDE),
                    &claims(&original, json!({"successor":successor})),
                )
                .await;
                assert_eq!(seeded.0, ok, "{seeded:?}");
            }
            let response = match action {
                Place => {
                    if initial != NeverSeen {
                        let replay =
                            signed(app, &signer, PLACE, &header(wire_placement::PLACE), &first)
                                .await;
                        match initial {
                            Deleted | Superseded => assert_eq!(replay.0, conflict, "{replay:?}"),
                            CreatePending => assert_eq!(replay.1["state"], "pending", "{replay:?}"),
                            FailedBeforeDisk | KeptDisk => {
                                assert_eq!(replay.1["state"], "failed", "{replay:?}")
                            }
                            _ => assert_eq!(replay.1["state"], "ready", "{replay:?}"),
                        }
                    }
                    let order = match initial {
                        Running | KeptDisk | Sleeping | FallingAsleep | Waking | BackupRunning
                        | CommandRunning | Superseded => {
                            let mut order = place(&next);
                            order["order"]["predecessor"] = json!(original);
                            order["order"]["source"] = json!({"kind":"retained_disk"});
                            order["order"]["revision_floor"] =
                                json!(first["order"]["revision_floor"].as_u64().unwrap() + 1);

                            order["order"]["fence"] = json!({"kind":"local_retained_disk"});
                            order["order"]["lease_expires_at"] =
                                first["order"]["lease_expires_at"].clone();
                            order["order"]["lease_maximum_at"] =
                                first["order"]["lease_maximum_at"].clone();
                            order
                        }
                        FailedBeforeDisk => {
                            let mut order = fallback(&next, 1, Uuid::new_v4());
                            order["order"]["predecessor"] = json!(original);
                            order["order"]["fallback"]["superseded"][0]["target"] = json!(original);
                            order["order"]["fallback"]["superseded"][0]["started_from"] = json!({"kind":"snapshot","snapshot_id":first["order"]["source"]["snapshot_id"]});
                            order
                        }
                        NeverSeen => first,
                        Deleted | CreatePending => place(&next),
                    };
                    signed(app, &signer, PLACE, &header(wire_placement::PLACE), &order).await
                }
                Confirm => {
                    signed(
                        app,
                        &signer,
                        CONFIRM,
                        &header(wire_placement::CONFIRM),
                        &claims(&original, json!({})),
                    )
                    .await
                }
                Supersede => {
                    signed(
                        app,
                        &signer,
                        SUPERSEDE,
                        &header(wire_placement::SUPERSEDE),
                        &claims(&original, json!({"successor":successor})),
                    )
                    .await
                }
                Delete => delete_target(app, &original, "matrix-delete").await,
            };
            assert_eq!(
                response.0, expected_status,
                "{initial:?} × {action:?}: {response:?}"
            );
            if expected_status == ok {
                match action {
                    Place => assert_eq!(response.1["state"], "ready", "{initial:?}: {response:?}"),
                    Confirm | Supersede => assert_eq!(response.1["target"], json!(original)),
                    Delete => {
                        assert_eq!(response.1["state"], "absent", "{initial:?}: {response:?}")
                    }
                }
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn placement_http_accepts_a_fenced_lost_retained_disk_generation() {
    let (routers, signer, node, _directory) = placement_fixture().await;
    node.probes.store(true, Ordering::SeqCst);
    let destination = target(3);
    let mut order = fallback(&destination, 1, Uuid::new_v4());
    order["order"]["fallback"]["superseded"][0]["started_from"] = json!({"kind":"retained_disk"});
    let response = signed(
        &routers.management,
        &signer,
        PLACE,
        &header(wire_placement::PLACE),
        &order,
    )
    .await;
    assert_eq!(response.1["state"], "ready", "{response:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_snapshot_orders_check_the_local_predecessor_host() {
    let (routers, signer, node, _dir) = placement_fixture().await;
    node.probes.store(true, Ordering::SeqCst);
    let old = target(2);
    node.restore_stopped.store(2, Ordering::SeqCst);
    let first = signed(
        &routers.management,
        &signer,
        PLACE,
        &header(wire_placement::PLACE),
        &place(&old),
    )
    .await;
    assert_eq!(first.1["state"], "failed");
    node.restore_stopped.store(0, Ordering::SeqCst);
    let next = wire::Target {
        generation: 3,
        ..old
    };
    let result = signed(
        &routers.management,
        &signer,
        PLACE,
        &header(wire_placement::PLACE),
        &place(&next),
    )
    .await;
    assert_eq!(result.0, StatusCode::CONFLICT, "{result:?}");
    assert_eq!(node.starts.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleting_an_old_copy_leaves_the_pending_placement_retryable() {
    let (routers, signer, node, _dir) = placement_fixture().await;
    node.probes.store(true, Ordering::SeqCst);
    node.restore_busy.store(true, Ordering::SeqCst);
    let pending = target(3);
    let request = place(&pending);
    let result = signed(
        &routers.management,
        &signer,
        PLACE,
        &header(wire_placement::PLACE),
        &request,
    )
    .await;
    assert_eq!(result.1["state"], "pending", "{result:?}");
    let old = wire::Target {
        generation: 2,
        ..pending
    };
    let deleted = delete_target(&routers.management, &old, "remove-old-copy").await;
    assert_eq!(deleted.1["state"], "absent", "{deleted:?}");
    assert_eq!(node.deletes.load(Ordering::SeqCst), 0);
    node.restore_busy.store(false, Ordering::SeqCst);
    let result = signed(
        &routers.management,
        &signer,
        PLACE,
        &header(wire_placement::PLACE),
        &request,
    )
    .await;
    assert_eq!(result.1["state"], "ready", "{result:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleting_a_superseded_restore_still_removes_its_disk() {
    let (routers, signer, node, _dir) = placement_fixture().await;
    let app = &routers.management;
    node.probes.store(true, Ordering::SeqCst);
    node.restore_busy.store(true, Ordering::SeqCst);
    let old = target(2);
    let order = place(&old);
    let place_again =
        || async { signed(app, &signer, PLACE, &header(wire_placement::PLACE), &order).await };
    assert_eq!(place_again().await.1["state"], "pending");
    let successor = wire::Target {
        generation: 3,
        host_id: "elsewhere".into(),
        ..old.clone()
    };
    for _ in 0..2 {
        let reply = signed(
            app,
            &signer,
            SUPERSEDE,
            &header(wire_placement::SUPERSEDE),
            &claims(&old, json!({"successor":successor})),
        )
        .await;
        assert_eq!(reply.0, StatusCode::OK, "{reply:?}");
    }
    node.restore_busy.store(false, Ordering::SeqCst);
    assert_eq!(place_again().await.0, StatusCode::CONFLICT);
    assert_eq!(node.starts.load(Ordering::SeqCst), 1);
    for _ in 0..2 {
        let deleted = delete_target(app, &old, "remove-superseded").await;
        assert_eq!(deleted.1["state"], "absent", "{deleted:?}");
    }
    assert_eq!(node.deletes.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn supersede_refuses_unconfirmed_retirement_before_a_successful_retry() {
    for problem in ["refused", "timeout", "down"] {
        let (routers, signer, node, _dir) = placement_fixture().await;
        let app = &routers.management;
        node.probes.store(true, Ordering::SeqCst);
        let old = target(2);
        let successor = wire::Target {
            generation: 3,
            host_id: "elsewhere".into(),
            ..old.clone()
        };
        assert_eq!(
            signed(
                app,
                &signer,
                PLACE,
                &header(wire_placement::PLACE),
                &place(&old)
            )
            .await
            .1["state"],
            "ready"
        );
        match problem {
            "refused" => node.stop_busy.store(true, Ordering::SeqCst),
            "timeout" => node.stop_delay_ms.store(800, Ordering::SeqCst),
            "down" => node.server.lock().unwrap().as_ref().unwrap().abort(),
            _ => unreachable!(),
        }
        let command = claims(&old, json!({"successor":successor}));
        let order = signer
            .sign(&header(wire_placement::SUPERSEDE), &command)
            .unwrap();
        let result = post_json(
            app,
            SUPERSEDE,
            "lifecycle",
            json!({
                "signed_order":order,
                "budget":{"deadline_ms":now_ms().unwrap()+250,"remaining_ms":250}
            }),
        )
        .await;
        assert_eq!(
            result.0,
            StatusCode::SERVICE_UNAVAILABLE,
            "{problem}: {result:?}"
        );
        if problem != "down" {
            node.stop_busy.store(false, Ordering::SeqCst);
            node.stop_delay_ms.store(0, Ordering::SeqCst);
            assert_eq!(
                signed(
                    app,
                    &signer,
                    SUPERSEDE,
                    &header(wire_placement::SUPERSEDE),
                    &command
                )
                .await
                .0,
                StatusCode::OK
            );
        }
    }
}

/// A placed sandbox, and the order that gives it up.
async fn release_fixture() -> (
    wire::Target,
    HostedRouters,
    Arc<NodeFixture>,
    tempfile::TempDir,
    impl AsyncFn(Option<Uuid>) -> (StatusCode, Value),
    impl AsyncFn() -> (StatusCode, Value),
) {
    let (routers, signer, node, directory) = placement_fixture().await;
    node.probes.store(true, Ordering::SeqCst);
    let held = target(2);
    let reply = signed(
        &routers.management,
        &signer,
        PLACE,
        &header(wire_placement::PLACE),
        &place(&held),
    )
    .await;
    assert_eq!(reply.1["state"], "ready", "{reply:?}");
    let successor = wire::Target {
        generation: 3,
        host_id: "elsewhere".into(),
        ..held.clone()
    };
    let signer = Arc::new(signer);
    let app = routers.management.clone();
    let order = move |path: &'static str, kind: &'static str, claims: Value| {
        let (app, signer) = (app.clone(), Arc::clone(&signer));
        async move { signed(&app, &signer, path, &header(kind), &claims).await }
    };
    let (this, order) = (held.clone(), Arc::new(order));
    let release = {
        let order = Arc::clone(&order);
        async move |accept_disk_gap: Option<Uuid>| {
            let mut body = json!({"successor":successor});
            if let Some(state) = accept_disk_gap {
                body["accept_disk_gap"] = json!(state);
            }
            let claims = claims(&this, body);
            order(SUPERSEDE, wire_placement::SUPERSEDE, claims).await
        }
    };
    let this = held.clone();
    let confirm = async move || {
        let claims = claims(&this, json!({}));
        order(CONFIRM, wire_placement::CONFIRM, claims).await
    };
    (held, routers, node, directory, release, confirm)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_release_with_a_lost_answer_outlives_the_delete_of_the_copy() {
    for state in ["ready", "pending", "unseen"] {
        let (routers, signer, node, _directory) = placement_fixture().await;
        let app = &routers.management;
        node.probes.store(true, Ordering::SeqCst);
        let held = target(2);
        if state != "unseen" {
            let busy = state == "pending";
            node.restore_busy.store(busy, Ordering::SeqCst);
            let kind = header(wire_placement::PLACE);
            let placed = signed(app, &signer, PLACE, &kind, &place(&held)).await;
            assert_eq!(placed.1["state"], state, "{placed:?}");
        }
        let release = |host: &str| {
            let successor = wire::Target {
                generation: 3,
                host_id: host.into(),
                ..held.clone()
            };
            let order = claims(&held, json!({"successor":successor}));
            let (signer, kind) = (&signer, header(wire_placement::SUPERSEDE));
            async move { signed(app, signer, SUPERSEDE, &kind, &order).await }
        };
        node.lose_reply.store(true, Ordering::SeqCst);
        let lost = release("elsewhere").await;
        assert_eq!(lost.0, StatusCode::SERVICE_UNAVAILABLE, "{lost:?}");
        let deleted = delete_target(app, &held, "remove").await;
        assert_eq!(deleted.1["state"], "absent", "{state}: {deleted:?}");
        // The same order is still answered, and no other one.
        let settled = release("elsewhere").await;
        assert_eq!(settled.0, StatusCode::OK, "{state}: {settled:?}");
        assert_eq!(release("elsewhere").await, settled);
        let other = release("third").await;
        assert_eq!(other.0, StatusCode::CONFLICT, "{state}: {other:?}");
    }
    // A copy that was deleted first is not released.
    let (held, routers, _node, _directory, release, _confirm) = release_fixture().await;
    let deleted = delete_target(&routers.management, &held, "remove").await;
    assert_eq!(deleted.1["state"], "absent", "{deleted:?}");
    let late = release(None).await;
    assert_eq!(late.0, StatusCode::CONFLICT, "{late:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_release_of_an_awake_sandbox_is_refused_and_records_nothing() {
    let (_held, _routers, node, _directory, release, confirm) = release_fixture().await;
    node.awake.store(true, Ordering::SeqCst);
    for _ in 0..2 {
        let refused = release(None).await;
        assert_eq!(refused.0, StatusCode::CONFLICT, "{refused:?}");
        assert_eq!(refused.1["code"], "sandbox_awake", "{refused:?}");
        // It still belongs here.
        let kept = confirm().await;
        assert_eq!(kept.0, StatusCode::OK, "{kept:?}");
    }
    node.awake.store(false, Ordering::SeqCst);
    let released = release(None).await;
    assert_eq!(released.0, StatusCode::OK, "{released:?}");
    assert_eq!(node.supersedes.load(Ordering::SeqCst), 3);
    // Once accepted, the answer stays the same, and the node is not asked again.
    node.awake.store(true, Ordering::SeqCst);
    assert_eq!(release(None).await, released);
    assert_eq!(node.supersedes.load(Ordering::SeqCst), 3);
    assert_eq!(confirm().await.0, StatusCode::CONFLICT);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_release_with_a_lost_answer_is_settled_by_the_same_order() {
    let (_held, _routers, node, _directory, release, confirm) = release_fixture().await;
    node.lose_reply.store(true, Ordering::SeqCst);
    let lost = release(None).await;
    assert_eq!(lost.0, StatusCode::SERVICE_UNAVAILABLE, "{lost:?}");
    // Only the node knows that it is gone.
    let confirmed = confirm().await;
    assert_eq!(confirmed.0, StatusCode::CONFLICT, "{confirmed:?}");
    let settled = release(None).await;
    assert_eq!(settled.0, StatusCode::OK, "{settled:?}");
    assert_eq!(release(None).await, settled);
    assert_eq!(node.supersedes.load(Ordering::SeqCst), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_release_that_would_lose_changes_is_refused_until_the_owner_accepts_it() {
    let (held, _routers, node, _directory, release, confirm) = release_fixture().await;
    let source = json!({
        "id": held.sandbox_id, "profile_id": "agent", "template_id": "agent", "node_id": "node",
        "state": "running", "labels": {}, "created_at_ms": 1,
    });
    *node.backup.lock().unwrap() = Some(pp_api::StateSnapshot {
        id: Uuid::new_v4(),
        status: pp_api::BackupStatus::Complete,
        source: serde_json::from_value(source).unwrap(),
        captured_at_ms: 1_000,
        checked_at_ms: None,
        uploaded_bytes: None,
        restore_bytes: None,
        generation: None,
        error: None,
    });
    node.backup_fails.store(true, Ordering::SeqCst);
    let mut seen = None;
    // No answer, and one to another question.
    for answer in [None, Some(Uuid::new_v4())] {
        let refused = release(answer).await;
        assert_eq!(refused.0, StatusCode::CONFLICT, "{refused:?}");
        assert_eq!(refused.1["code"], "sandbox_not_backed_up", "{refused:?}");
        let state: Uuid = serde_json::from_value(refused.1["disk_state"].clone()).unwrap();
        assert_eq!(*seen.get_or_insert(state), state);
        assert_eq!(refused.1["reason"], "backup_failed", "{refused:?}");
        assert_eq!(refused.1["captured_at"], "1970-01-01T00:00:01Z");
        assert_eq!(confirm().await.0, StatusCode::OK);
    }
    assert_eq!(node.supersedes.load(Ordering::SeqCst), 0);
    let accepted = release(seen).await;
    assert_eq!(accepted.0, StatusCode::OK, "{accepted:?}");
    assert_eq!(
        accepted.1["final_snapshot"]["disk"],
        json!({"covered":false,"captured_at":"1970-01-01T00:00:01Z","reason":"not_backed_up"})
    );
    assert_eq!(release(None).await, accepted);

    let (_held, _routers, node, _directory, release, _confirm) = release_fixture().await;
    let released = release(None).await;
    assert_eq!(released.0, StatusCode::OK, "{released:?}");
    let backup = node.backup.lock().unwrap().clone().unwrap();
    assert_eq!(
        released.1["final_snapshot"],
        json!({"state":"known","snapshot_id":backup.id,"generation":2,"disk":{"covered":true}})
    );
}

async fn revoke(app: &Router, sequence: u64, kind: &str, subject: &str) -> StatusCode {
    let body = json!({
        "account_id":"fixture", "host_id":"destination", "sequence":sequence,
        "kind":kind, "subject_id":subject,
    });
    let path = "/hosted/v1/revocations";
    // Less than the release or the start that runs meanwhile.
    tokio::time::timeout(
        Duration::from_secs(2),
        post_json(app, path, "lifecycle", body),
    )
    .await
    .expect("a revocation does not wait for an order")
    .0
}

async fn until(counter: &AtomicUsize, count: usize) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while counter.load(Ordering::SeqCst) < count {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the node gets the request");
}

fn signed_by(kid: &str, kind: &str) -> Value {
    let mut header = header(kind);
    header["kid"] = json!(kid);
    header
}

/// Pilot sends a revocation while a create still runs, so the create has to look again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_create_ends_if_its_access_is_revoked_before_the_sandbox_is_ready() {
    let (routers, _signer, node, _dir) = placement_fixture().await;
    let app = &routers.management;
    let device = |index: u8| URL_SAFE_NO_PAD.encode([index; 32]);
    for (index, (kind, subject, ends)) in [
        ("account_key", "another-customer".into(), false),
        ("binding", device(9), false),
        ("grant", "grant-2".into(), true),
        ("binding", device(3), true),
        ("account_key", "customer".into(), true),
    ]
    .into_iter()
    .enumerate()
    {
        let (name, deletes) = (
            format!("create-{index}"),
            node.deletes.load(Ordering::SeqCst),
        );
        let body = json!({
            "attempt":{"account_id":"fixture","host_id":"destination","attempt_key":name,
                "operation_id":name},
            "profile_id":"agent","profile_revision":"rev-1","metadata":{},
            "budget":{"deadline_ms":now_ms().unwrap() + 30_000,"remaining_ms":30_000},
            "binding":{"grant_id":format!("grant-{index}"),"originating_key_id":"customer",
                "client_key_thumbprint":device(index as u8),
                "operations":["exec"]},
        });
        let create = post_json(app, "/hosted/v1/sandboxes", "lifecycle", body);
        let revocation = async {
            until(&node.creates, index + 1).await;
            let sequence = index as u64 + 1;
            assert_eq!(revoke(app, sequence, kind, &subject).await, StatusCode::OK);
            node.created.notify_one();
        };
        let ((status, created), ()) = tokio::join!(create, revocation);
        assert_eq!(status, StatusCode::OK, "{created}");
        let ended = node.deletes.load(Ordering::SeqCst) - deletes;
        if ends {
            assert_eq!(created["reason"], "policy_denied", "{kind}: {created}");
            assert_eq!(created["state"], "failed");
            assert_eq!(ended, 1);
        } else {
            assert_eq!(created["state"], "ready", "{kind}: {created}");
            assert_eq!(ended, 0);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_customer_key_is_revoked_while_a_release_runs() {
    let (routers, signer, node, _dir) = placement_fixture().await;
    let app = &routers.management;
    node.probes.store(true, Ordering::SeqCst);
    let old = target(2);
    let place_header = header(wire_placement::PLACE);
    let placed = signed(app, &signer, PLACE, &place_header, &place(&old)).await;
    assert_eq!(placed.1["state"], "ready");
    node.stop_delay_ms.store(4_000, Ordering::SeqCst);
    let successor = wire::Target {
        generation: 3,
        host_id: "elsewhere".into(),
        ..old.clone()
    };
    let order = claims(&old, json!({"successor":successor}));
    let order_header = header(wire_placement::SUPERSEDE);
    let release = signed(app, &signer, SUPERSEDE, &order_header, &order);
    let revocation = async {
        until(&node.supersedes, 1).await;
        assert_eq!(
            revoke(app, 1, "account_key", "customer").await,
            StatusCode::OK
        );
        // The release has taken effect by now, so it also ends if its signer goes.
        assert_eq!(revoke(app, 2, "signer", "key").await, StatusCode::OK);
    };
    let (released, ()) = tokio::join!(release, revocation);
    assert_eq!(released.0, StatusCode::OK, "{released:?}");
    assert_eq!(node.withdrawals.load(Ordering::SeqCst), 0);
}

/// The last backup can take minutes, and the sandbox is still here until it is done.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_signer_revoked_during_the_last_backup_gives_nothing_up() {
    let (routers, signer, node, _dir) = placement_fixture().await;
    let app = &routers.management;
    node.probes.store(true, Ordering::SeqCst);
    let held = target(2);
    let place_header = header(wire_placement::PLACE);
    let placed = signed(app, &signer, PLACE, &place_header, &place(&held)).await;
    assert_eq!(placed.1["state"], "ready", "{placed:?}");
    node.backup_delay_ms.store(2_000, Ordering::SeqCst);
    let successor = wire::Target {
        generation: 3,
        host_id: "elsewhere".into(),
        ..held.clone()
    };
    let order = claims(&held, json!({"successor":successor}));
    let old = header(wire_placement::SUPERSEDE);
    let release = signed(app, &signer, SUPERSEDE, &old, &order);
    let revocation = async {
        until(&node.captures, 1).await;
        assert_eq!(revoke(app, 1, "signer", "key").await, StatusCode::OK);
    };
    let (refused, ()) = tokio::join!(release, revocation);
    assert_eq!(refused.0, StatusCode::FORBIDDEN, "{refused:?}");
    assert_eq!(node.supersedes.load(Ordering::SeqCst), 0);
    // It still belongs here, and another signer can give it up.
    let confirm = signed_by("next", wire_placement::CONFIRM);
    let kept = signed(app, &signer, CONFIRM, &confirm, &claims(&held, json!({}))).await;
    assert_eq!(kept.0, StatusCode::OK, "{kept:?}");
    let new = signed_by("next", wire_placement::SUPERSEDE);
    let released = signed(app, &signer, SUPERSEDE, &new, &order).await;
    assert_eq!(released.0, StatusCode::OK, "{released:?}");
    assert_eq!(node.supersedes.load(Ordering::SeqCst), 1);
}

/// The server gave it up, and only the answer is missing. The old key cannot fetch it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_release_with_a_lost_answer_needs_a_valid_signer_to_end() {
    let (routers, signer, node, _dir) = placement_fixture().await;
    let app = &routers.management;
    node.probes.store(true, Ordering::SeqCst);
    let held = target(2);
    let place_header = header(wire_placement::PLACE);
    let placed = signed(app, &signer, PLACE, &place_header, &place(&held)).await;
    assert_eq!(placed.1["state"], "ready", "{placed:?}");
    let successor = wire::Target {
        generation: 3,
        host_id: "elsewhere".into(),
        ..held.clone()
    };
    let order = claims(&held, json!({"successor":successor}));
    let old = header(wire_placement::SUPERSEDE);
    node.lose_reply.store(true, Ordering::SeqCst);
    let lost = signed(app, &signer, SUPERSEDE, &old, &order).await;
    assert_eq!(lost.0, StatusCode::SERVICE_UNAVAILABLE, "{lost:?}");
    assert_eq!(revoke(app, 1, "signer", "key").await, StatusCode::OK);
    for _ in 0..2 {
        let refused = signed(app, &signer, SUPERSEDE, &old, &order).await;
        assert_eq!(refused.0, StatusCode::FORBIDDEN, "{refused:?}");
    }
    assert_eq!(node.supersedes.load(Ordering::SeqCst), 1);
    // It does not come back either, whoever asks.
    let confirm = signed_by("next", wire_placement::CONFIRM);
    let confirmed = signed(app, &signer, CONFIRM, &confirm, &claims(&held, json!({}))).await;
    assert_eq!(confirmed.0, StatusCode::CONFLICT, "{confirmed:?}");
    let new = signed_by("next", wire_placement::SUPERSEDE);
    let released = signed(app, &signer, SUPERSEDE, &new, &order).await;
    assert_eq!(released.0, StatusCode::OK, "{released:?}");
    assert_eq!(
        signed(app, &signer, SUPERSEDE, &new, &order).await,
        released
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_revoked_signer_finishes_neither_its_start_nor_its_release() {
    let (routers, signer, node, _dir) = placement_fixture().await;
    let app = &routers.management;
    node.probes.store(true, Ordering::SeqCst);
    node.start_runs.store(true, Ordering::SeqCst);
    let started = target(2);
    let successor = wire::Target {
        generation: 3,
        host_id: "elsewhere".into(),
        ..started.clone()
    };
    let order = claims(&started, json!({"successor":successor}));
    let (start, old, new) = (
        place(&started),
        header(wire_placement::SUPERSEDE),
        signed_by("next", wire_placement::SUPERSEDE),
    );
    let place_header = header(wire_placement::PLACE);
    let start = signed(app, &signer, PLACE, &place_header, &start);
    let release = async {
        until(&node.starts, 1).await;
        // It waits for the start, which has the sandbox.
        signed(app, &signer, SUPERSEDE, &old, &order).await
    };
    let revocation = async {
        until(&node.starts, 1).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        // A customer's key does not stop the start.
        assert_eq!(
            revoke(app, 1, "account_key", "customer").await,
            StatusCode::OK
        );
        assert_eq!(node.withdrawals.load(Ordering::SeqCst), 0);
        assert_eq!(revoke(app, 2, "signer", "key").await, StatusCode::OK);
        assert_eq!(node.withdrawals.load(Ordering::SeqCst), 1);
    };
    let (start, release, ()) = tokio::join!(start, release, revocation);
    assert_eq!(start.1["state"], "failed", "{start:?}");
    assert_eq!(start.1["reason"], "order_withdrawn");
    assert!(start.1["released_at"].is_string());
    assert_eq!(release.0, StatusCode::FORBIDDEN, "{release:?}");
    assert_eq!(node.supersedes.load(Ordering::SeqCst), 0);
    // Nothing of the refused order is left, so another signer can send it.
    let released = signed(app, &signer, SUPERSEDE, &new, &order).await;
    assert_eq!(released.0, StatusCode::OK, "{released:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_revoked_signer_stops_its_own_start_only() {
    let (routers, signer, node, _dir) = placement_fixture().await;
    let app = &routers.management;
    node.probes.store(true, Ordering::SeqCst);
    node.start_runs.store(true, Ordering::SeqCst);
    let order = place(&target(2));
    let (valid, revoked) = (
        signed_by("next", wire_placement::PLACE),
        header(wire_placement::PLACE),
    );
    let first = signed(app, &signer, PLACE, &valid, &order);
    let second = async {
        until(&node.starts, 1).await;
        // It waits for the first one, which has the sandbox.
        signed(app, &signer, PLACE, &revoked, &order).await
    };
    let revocation = async {
        until(&node.starts, 1).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(revoke(app, 1, "signer", "key").await, StatusCode::OK);
        assert_eq!(node.withdrawals.load(Ordering::SeqCst), 0);
        assert_eq!(revoke(app, 2, "signer", "next").await, StatusCode::OK);
        assert_eq!(node.withdrawals.load(Ordering::SeqCst), 1);
    };
    let (first, _, ()) = tokio::join!(first, second, revocation);
    assert_eq!(first.1["reason"], "order_withdrawn", "{first:?}");
    assert_eq!(node.starts.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_start_without_an_answer_can_still_be_withdrawn() {
    let (routers, signer, node, _dir) = placement_fixture().await;
    let app = &routers.management;
    node.probes.store(true, Ordering::SeqCst);
    node.restore_busy.store(true, Ordering::SeqCst);
    let order = place(&target(2));
    let place_header = header(wire_placement::PLACE);
    let start = signed(app, &signer, PLACE, &place_header, &order).await;
    assert_eq!(start.1["state"], "pending", "{start:?}");
    assert_eq!(revoke(app, 1, "signer", "key").await, StatusCode::OK);
    assert_eq!(node.withdrawals.load(Ordering::SeqCst), 1);
}
