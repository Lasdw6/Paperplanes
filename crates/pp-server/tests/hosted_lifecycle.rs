use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use pp_api::hosted::{self as wire, CreateOutcome, DeleteOutcome, PatchOutcome, RejectionReason};
use pp_server::{HostedLifecycle, HostedManagementCredentials, RuntimeToken, hosted_lifecycle};
use pp_store::{HostedAdmission, HostedLimits, PreparedReservation, Store, StoreError};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    num::NonZeroU32,
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tower::ServiceExt;

const MANAGEMENT: &str = "test-lifecycle";
const DELETE: &str = "test-customer-delete";
const STANDALONE: &str = "test-standalone";

#[tokio::test]
async fn features_require_lifecycle_credentials_and_advertise_only_supported_routes() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("runtime.sqlite");
    let app = open(&db, 2).await;
    let path = "/hosted/v1/features";
    let response = request(&app.management, "GET", path, MANAGEMENT, ()).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 1024).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({"capabilities": ["backup_self_test", "sandbox_types"], "sandbox_types":{"restore_source_revision":true}})
    );
    let denied = request(&app.management, "GET", path, DELETE, ()).await;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    let hidden = request(&app.standalone, "GET", path, STANDALONE, ()).await;
    assert_eq!(hidden.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn backup_self_test_is_local_and_requires_administration_credentials() {
    let path = "/hosted/v1/backup-self-test";
    let dir = tempfile::tempdir().unwrap();
    let app = open(&dir.path().join("runtime.sqlite"), 2).await;
    let node = pp_server::node_router(
        pp_vmm::FakeVmm::default(),
        RuntimeToken::new(MANAGEMENT).unwrap(),
    );
    assert_eq!(
        request(&node, "POST", path, DELETE, ()).await.status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        request(&app.management, "POST", path, DELETE, ())
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    for router in [&node, &app.management] {
        let result: Value = posted(router, path, MANAGEMENT, ()).await;
        assert_eq!(result, json!({"status":"failed","reason":"not_configured"}));
    }
    assert_eq!(
        request(&app.standalone, "POST", path, STANDALONE, ())
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn last_backups_are_listed_and_given_up_only_with_administration_credentials() {
    use axum::{Json, routing::post};
    use std::{
        os::unix::fs::MetadataExt,
        sync::{Arc, Mutex},
    };

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("node.sock");
    let socket = tokio::net::UnixListener::bind(&path).unwrap();
    let uid = std::fs::metadata(&path).unwrap().uid();
    let asked = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen = Arc::clone(&asked);
    let node = Router::new().route(
        "/node",
        post(move |Json(frame): Json<Value>| async move {
            let message = &frame["message"];
            let value = match message["operation"].as_str().unwrap() {
                "backup" => {
                    seen.lock().unwrap().push(message["request"].clone());
                    json!({"result": "backup", "value": {"kind": "final_backups", "value":
                        {"waiting": 1, "given_up": 0, "sandbox_ids": [uuid::Uuid::nil()], "lost_sandbox_ids": []}}})
                }
                "describe" => json!({"result": "capabilities", "value": {
                    "pause": false, "snapshots": false, "vmm_version": "fixture", "cpu_model": "fixture"}}),
                "inventory" => {
                    json!({"result": "inventory", "value": {"machines": [], "untracked_jails": []}})
                }
                _ => json!({"result": "error", "value": "not part of this test"}),
            };
            Json(json!({"node_protocol_version": frame["node_protocol_version"], "message": value}))
        }),
    );
    let server = tokio::spawn(async move { axum::serve(socket, node).await.unwrap() });
    let store = open_store(&dir.path().join("runtime.sqlite")).await;
    let app = open_stop_capture_fixture(&path, uid, store, false)
        .await
        .unwrap();
    asked.lock().unwrap().clear();
    let url = "/hosted/v1/final-backups";
    let host = json!({"account_id": "acme", "host_id": "host-1"});
    let with = |more: Value| {
        let mut body = host.clone();
        let more = more.as_object().unwrap().clone();
        body.as_object_mut().unwrap().extend(more);
        body
    };
    for (body, sent) in [
        (
            host.clone(),
            json!({"operation": "final_backups", "account": "acme"}),
        ),
        (
            with(json!({"give_up": [uuid::Uuid::nil()]})),
            json!({"operation": "final_backups", "account": "acme",
                "give_up": {"sandboxes": [uuid::Uuid::nil()]}}),
        ),
    ] {
        let reply = request(&app, "POST", url, MANAGEMENT, body).await;
        assert_eq!(reply.status(), StatusCode::OK);
        let body = to_bytes(reply.into_body(), 4096).await.unwrap();
        let finals: pp_api::FinalBackups = serde_json::from_slice(&body).unwrap();
        assert_eq!((finals.waiting, finals.sandbox_ids.len()), (1, 1));
        let asked = std::mem::take(&mut *asked.lock().unwrap());
        assert!(asked.contains(&sent), "{asked:?}");
    }
    // Nothing that is refused reaches the node.
    for (token, body, status) in [
        (
            DELETE,
            with(json!({"give_up": [uuid::Uuid::nil()]})),
            StatusCode::FORBIDDEN,
        ),
        (
            MANAGEMENT,
            json!({"account_id": "acme", "host_id": "other", "give_up": [uuid::Uuid::nil()]}),
            StatusCode::FORBIDDEN,
        ),
        (
            MANAGEMENT,
            with(json!({"give_up": "all"})),
            StatusCode::BAD_REQUEST,
        ),
        (
            MANAGEMENT,
            with(json!({"give_up": vec![uuid::Uuid::nil(); 1001]})),
            StatusCode::BAD_REQUEST,
        ),
    ] {
        let reply = request(&app, "POST", url, token, body).await;
        assert_eq!(reply.status(), status);
    }
    let asked = asked.lock().unwrap();
    let gives_up = |request: &Value| request.get("give_up").is_some();
    assert!(!asked.iter().any(gives_up), "{asked:?}");
    server.abort();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn hosted_create_persists_generation_one_and_the_machine_boot() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("runtime.sqlite");
    let app = open(&db, 2).await;
    let ready = ready(
        posted(
            &app.management,
            CREATE_PATH,
            MANAGEMENT,
            unique_create(0, 60),
        )
        .await,
    );
    let mut future = ready.target.clone();
    future.generation += 1;
    let response = request(
        &app.management,
        "POST",
        GET_PATH,
        MANAGEMENT,
        wire::Get { target: future },
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    drop(app);
    let store = open_store(&db).await;
    let record = store.hosted_record(&ready.target).unwrap().unwrap();
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
    assert_eq!(record.boot_id, Some(boot.trim().parse().unwrap()));
    assert_eq!(record.sandbox.target.generation, 1);
}

#[tokio::test]
async fn retirement_events_persist_across_restart_and_back_off_after_failed_delivery() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("runtime.sqlite");
    let app = open(&db, 3).await;
    let deleted = ready(
        posted(
            &app.management,
            CREATE_PATH,
            MANAGEMENT,
            unique_create(0, 60),
        )
        .await,
    );
    let expired = ready(
        posted(
            &app.management,
            CREATE_PATH,
            MANAGEMENT,
            unique_create(1, 60),
        )
        .await,
    );
    let delete = wire::Delete {
        target: deleted.target.clone(),
        operation_id: "retirement-delete".into(),
        originating_key_id: "key-1".into(),
        budget: budget(),
    };
    let outcome: DeleteOutcome = posted(&app.management, DELETE_PATH, DELETE, &delete).await;
    assert!(matches!(outcome, DeleteOutcome::Absent { .. }));
    let repeated: DeleteOutcome = posted(&app.management, DELETE_PATH, DELETE, &delete).await;
    assert_eq!(outcome, repeated);
    drop(app);

    let mut store = open_store(&db).await;
    let events = store.due_backup_retirements(0).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].sandbox_id, deleted.target.sandbox_id);
    assert_eq!(events[0].expired_at_ms, None);
    let deletion = events[0].id;
    store.defer_backup_retirement(deletion, 100).unwrap();
    let expiry = store
        .hosted_record(&expired.target)
        .unwrap()
        .unwrap()
        .expires_at_ms;
    store
        .finish_hosted_expiry(expired.target.sandbox_id)
        .unwrap();
    assert!(store.due_backup_retirements(100).unwrap().is_empty());
    store
        .set_hosted_disk(&expired.target, pp_store::HostedDisk::Released)
        .unwrap();
    drop(store);

    let store = open_store(&db).await;
    let events = store.due_backup_retirements(5099).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].sandbox_id, expired.target.sandbox_id);
    assert_eq!(events[0].expired_at_ms, Some(expiry));
    store.acknowledge_backup_retirement(events[0].id).unwrap();
    let ready = store.due_backup_retirements(5100).unwrap();
    assert_eq!(ready.len(), 1);
    assert_eq!(ready[0].id, deletion);
    store.acknowledge_backup_retirement(deletion).unwrap();
    assert!(store.due_backup_retirements(5100).unwrap().is_empty());
}

#[tokio::test]
async fn hosted_drain_fences_standalone_creates_across_restart() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("runtime.sqlite");
    let app = open(&db, 2).await;
    let set_drain = |draining| wire::SetDrain {
        account_id: "acme".into(),
        host_id: "host-1".into(),
        budget: budget(),
        mutation_id: format!("drain-{draining}"),
        draining,
    };
    assert_eq!(
        request(
            &app.management,
            "PUT",
            "/hosted/v1/drain",
            MANAGEMENT,
            set_drain(true)
        )
        .await
        .status(),
        StatusCode::OK
    );
    drop(app);
    let app = open(&db, 2).await;
    let create = || {
        request(
            &app.standalone,
            "POST",
            "/v0/sandboxes",
            STANDALONE,
            json!({"profile_id": "agent"}),
        )
    };
    assert_eq!(create().await.status(), StatusCode::CONFLICT);
    assert_eq!(
        request(
            &app.management,
            "PUT",
            "/hosted/v1/drain",
            MANAGEMENT,
            set_drain(false)
        )
        .await
        .status(),
        StatusCode::OK
    );
    assert_eq!(create().await.status(), StatusCode::CREATED);
}

async fn open_store(path: &Path) -> Store {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match Store::open(path, "local") {
                Ok(store) => break store,
                Err(StoreError::Locked(_)) => tokio::time::sleep(Duration::from_millis(10)).await,
                Err(error) => panic!("could not open test store: {error}"),
            }
        }
    })
    .await
    .expect("the previous runtime releases its store lock")
}

async fn open(path: &Path, max: u32) -> HostedLifecycle {
    open_with_disk_limit(path, max, 500 * 1024).await
}

async fn open_with_disk_limit(path: &Path, max: u32, disk_limit_mib: u32) -> HostedLifecycle {
    hosted_router(open_store(path).await, max, disk_limit_mib)
}

fn hosted_router(store: Store, max: u32, disk_limit_mib: u32) -> HostedLifecycle {
    hosted_router_with_release(store, max, disk_limit_mib, false)
}

fn hosted_router_with_release(
    store: Store,
    max: u32,
    disk_limit_mib: u32,
    release: bool,
) -> HostedLifecycle {
    let mut enrollment: pp_server::HostedEnrollment = serde_json::from_value(json!({
        "account_id": "acme", "host_id": "host-1", "data_origin": "https://host.example",
        "trust_root_id": "root-1", "retained_disk_limit_mib": disk_limit_mib,
        "profiles": {
            "agent": {"revision": "rev-1", "lease": {"default_seconds": 60, "maximum_seconds": 120}},
            "legacy-cpu": {"revision": "rev-1", "lease": {"default_seconds": 60, "maximum_seconds": 120}}
        }
    })).unwrap();
    enrollment.release_finished_disks = release;
    hosted_lifecycle(
        store,
        RuntimeToken::new(STANDALONE).unwrap(),
        &pp_profile::built_in_profiles().unwrap(),
        None,
        NonZeroU32::new(max).unwrap(),
        enrollment,
        HostedManagementCredentials {
            lifecycle: RuntimeToken::new(MANAGEMENT).unwrap(),
            customer_delete: RuntimeToken::new(DELETE).unwrap(),
        },
    )
    .unwrap()
}

fn fixture() -> wire::Create {
    let samples: Value = serde_json::from_str(include_str!(
        "../../../contracts/runtime-api/hosted-v1/conformance.json"
    ))
    .unwrap();
    let mut input: wire::Create =
        serde_json::from_value(samples["cases"]["lost_reply"][0]["request"]["value"].clone())
            .unwrap();
    input.timeout_seconds = None;
    input.budget = budget();
    input
}

fn budget() -> wire::Budget {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    wire::Budget {
        deadline_ms: now + 30_000,
        remaining_ms: 30_000,
    }
}

async fn request(
    app: &Router,
    method: &str,
    path: &str,
    token: &str,
    body: impl Serialize,
) -> axum::response::Response {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("Authorization", format!("Bearer {token}"))
        .header("Content-Type", "application/json")
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    app.clone().oneshot(request).await.unwrap()
}

// Expiry runs on a timer, so it can be late on a busy machine.
const EXPIRY_WAIT: Duration = Duration::from_secs(20);

async fn expired_sandbox(app: &Router, target: &wire::Target) -> wire::Sandbox {
    tokio::time::timeout(EXPIRY_WAIT, async {
        loop {
            let sandbox: wire::Sandbox = posted(
                app,
                GET_PATH,
                MANAGEMENT,
                wire::Get {
                    target: target.clone(),
                },
            )
            .await;
            if sandbox.state == wire::SandboxState::Expired {
                break sandbox;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the sandbox expires")
}

async fn posted<T: DeserializeOwned>(
    app: &Router,
    path: &str,
    token: &str,
    body: impl Serialize,
) -> T {
    read(request(app, "POST", path, token, body).await).await
}

async fn read<T: DeserializeOwned>(reply: axum::response::Response) -> T {
    let status = reply.status();
    let body = to_bytes(reply.into_body(), 1024 * 1024).await.unwrap();
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    serde_json::from_slice(&body).unwrap()
}

const CREATE_PATH: &str = "/hosted/v1/sandboxes";
const STATUS_PATH: &str = "/hosted/v1/create-status";
const GET_PATH: &str = "/hosted/v1/sandboxes/get";
const DELETE_PATH: &str = "/hosted/v1/sandboxes/delete";

fn ready(outcome: CreateOutcome) -> wire::Sandbox {
    match outcome {
        CreateOutcome::Ready { sandbox, .. } => *sandbox,
        other => panic!("expected ready, got {other:?}"),
    }
}

#[tokio::test]
async fn capacity_requires_lifecycle_credentials_and_measurement_support() {
    let dir = tempfile::tempdir().unwrap();
    let app = open(&dir.path().join("runtime.sqlite"), 2).await;
    for (token, expected) in [
        (MANAGEMENT, StatusCode::SERVICE_UNAVAILABLE),
        (DELETE, StatusCode::FORBIDDEN),
        (STANDALONE, StatusCode::FORBIDDEN),
    ] {
        assert_eq!(
            request(&app.management, "GET", "/hosted/v1/capacity", token, ())
                .await
                .status(),
            expected,
        );
    }
}

#[tokio::test]
async fn capacity_identifies_missing_default_for_multi_profile_enrollment() {
    let routers = hosted_router(Store::in_memory("local").unwrap(), 2, hosted_disk_mib());
    let response = request(
        &routers.management,
        "GET",
        "/hosted/v1/capacity",
        MANAGEMENT,
        (),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap(),
        json!({
            "code": "service_unavailable",
            "message": "host capacity requires an enrolled profile named 'default' when multiple profiles are enrolled"
        }),
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn measured_capacity_survives_hosted_drain_and_teardown_fence() {
    use axum::{Json, routing::post};
    use std::os::unix::fs::MetadataExt;

    let dir = tempfile::tempdir().unwrap();
    let socket_path = dir.path().join("node.sock");
    let db = dir.path().join("runtime.sqlite");
    let socket = tokio::net::UnixListener::bind(&socket_path).unwrap();
    let uid = std::fs::metadata(&socket_path).unwrap().uid();
    let mib = 1_048_576u64;
    let node = Router::new().route("/node", post(move |Json(frame): Json<Value>| async move {
        let response = match frame["message"]["operation"].as_str().unwrap() {
            "describe" => json!({"result": "capabilities", "value": {
                "pause": false, "snapshots": false, "vmm_version": "fixture", "cpu_model": "fixture"
            }}),
            "inventory" => json!({"result": "inventory", "value": {"machines": [], "untracked_jails": []}}),
            "admission_capacity" => {
                assert_eq!(frame["message"]["profile"]["id"], "agent");
                json!({"result": "admission_capacity", "value": {
                    "capacity": {"slots": 7, "cpu_millis": 8000, "memory_bytes": 13_652 * mib, "disk_bytes": 50_000 * mib},
                    "headroom": {"slots": 7, "cpu_millis": 8000, "memory_bytes": 13_652 * mib, "disk_bytes": 48_000 * mib}
                }})
            }
            "image_check" => {
                assert_eq!(frame["message"]["profile"]["id"], "agent");
                json!({"result": "image_check", "value": "checking"})
            }
            _ => panic!("unexpected node operation {frame}"),
        };
        Json(json!({"node_protocol_version": pp_api::NODE_PROTOCOL_VERSION, "message": response}))
    }));
    let server = tokio::spawn(async move {
        axum::serve(socket, node).await.unwrap();
    });
    let open = |store| {
        let socket_path = socket_path.clone();
        tokio::task::spawn_blocking(move || {
            let node = pp_server::NodeClient::new(socket_path, uid, "node-fixture".into()).unwrap();
            hosted_lifecycle(
                store, RuntimeToken::new(STANDALONE).unwrap(), &pp_profile::built_in_profiles().unwrap(),
                Some(node), NonZeroU32::new(6).unwrap(),
                serde_json::from_value(json!({
                    "account_id": "acme", "host_id": "host-1", "data_origin": "https://host.example",
                    "trust_root_id": "root-1", "retained_disk_limit_mib": 40_000,
                    "profiles": {"agent": {"revision": "rev-1", "lease": {"default_seconds": 60, "maximum_seconds": 120}}}
                })).unwrap(),
                HostedManagementCredentials {
                    lifecycle: RuntimeToken::new(MANAGEMENT).unwrap(),
                    customer_delete: RuntimeToken::new(DELETE).unwrap(),
                },
            ).unwrap().management
        })
    };

    async fn capacity(app: &Router) -> Value {
        capacity_at(app, "/hosted/v1/capacity").await
    }

    async fn capacity_at(app: &Router, path: &str) -> Value {
        let response = request(app, "GET", path, MANAGEMENT, ()).await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    let app = open(open_store(&db).await).await.unwrap();
    let totals = json!({"slots": 6, "cpu_millis": 8000, "memory_bytes": 13_652 * mib, "disk_bytes": (40_000 + 9 * 4) * mib});
    assert_eq!(
        capacity(&app).await,
        json!({"capacity": totals, "headroom": totals})
    );
    assert_eq!(
        capacity_at(&app, "/hosted/v1/capacity?power=1&image=1").await,
        json!({"capacity": totals, "headroom": totals, "image": "checking"})
    );
    let response = request(
        &app,
        "PUT",
        "/hosted/v1/drain",
        MANAGEMENT,
        wire::SetDrain {
            account_id: "acme".into(),
            host_id: "host-1".into(),
            budget: budget(),
            mutation_id: "drain".into(),
            draining: true,
        },
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut draining = totals.clone();
    draining["slots"] = json!(0);
    assert_eq!(
        capacity(&app).await,
        json!({"capacity": totals, "headroom": draining})
    );
    let response = request(
        &app,
        "PUT",
        "/hosted/v1/drain",
        MANAGEMENT,
        wire::SetDrain {
            account_id: "acme".into(),
            host_id: "host-1".into(),
            budget: budget(),
            mutation_id: "resume".into(),
            draining: false,
        },
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    drop(app);

    let mut store = open_store(&db).await;
    store
        .acquire_teardown_fence(
            "capacity-test",
            30_000,
            budget().deadline_ms - 30_000,
            b"fixture-token",
        )
        .unwrap();
    let app = open(store).await.unwrap();
    assert_eq!(
        capacity(&app).await,
        json!({"capacity": totals, "headroom": draining})
    );
    server.abort();
}

#[tokio::test]
async fn invalid_vcpus_do_not_create_a_hosted_attempt_or_claim_capacity() {
    let mut store = Store::in_memory("local").unwrap();
    let mut legacy = pp_profile::built_in_profiles().unwrap().remove(0);
    legacy.id = "legacy-cpu".into();
    legacy.resources.vcpu = 33.try_into().unwrap();
    let disk_limit = hosted_disk_mib();
    store
        .register_catalog(
            &[legacy],
            &pp_api::Node {
                id: "local-fake".into(),
                state: pp_api::NodeState::Ready,
                protocol_version: pp_api::NODE_PROTOCOL_VERSION.into(),
            },
        )
        .unwrap();
    let routers = hosted_router(store, 1, disk_limit);
    let app = &routers.management;
    let mut create = fixture();
    let mut override_body = serde_json::to_value(&create).unwrap();
    override_body["vcpu"] = json!(1.5);
    let response = request(app, "POST", CREATE_PATH, MANAGEMENT, override_body).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    create.profile_id = "legacy-cpu".into();
    let response = request(app, "POST", CREATE_PATH, MANAGEMENT, &create).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = to_bytes(response.into_body(), 1024).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({"code": "invalid_request", "message": pp_profile::INVALID_VCPU_MESSAGE})
    );
    let outcome: CreateOutcome = posted(
        app,
        STATUS_PATH,
        MANAGEMENT,
        wire::CreateStatus {
            attempt: create.attempt.clone(),
            fence_if_missing: false,
        },
    )
    .await;
    assert!(matches!(outcome, CreateOutcome::Unknown { .. }));

    create.profile_id = "agent".into();
    let sandbox = ready(posted(app, CREATE_PATH, MANAGEMENT, create).await);
    assert_eq!(sandbox.profile_id, "agent");
}

#[tokio::test]
async fn lost_reply_duplicate_and_restart_keep_one_identity_and_fence_rejections() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("runtime.sqlite");
    let routers = open(&db, 1).await;
    let app = &routers.management;
    let mut create = fixture();
    let replay = create.clone();
    let (lost_reply, retry) = tokio::join!(
        request(app, "POST", CREATE_PATH, MANAGEMENT, &create),
        posted::<CreateOutcome>(app, CREATE_PATH, MANAGEMENT, &replay),
    );
    assert_eq!(lost_reply.status(), StatusCode::OK);
    drop(lost_reply);
    let status = wire::CreateStatus {
        attempt: create.attempt.clone(),
        fence_if_missing: false,
    };
    let original = ready(posted(app, STATUS_PATH, MANAGEMENT, &status).await);
    if let CreateOutcome::Ready { .. } = retry {
        assert_eq!(ready(retry), original);
    } else {
        assert!(matches!(retry, CreateOutcome::Pending { .. }));
    }
    create.budget.remaining_ms = 1;
    assert_eq!(
        ready(posted(app, CREATE_PATH, MANAGEMENT, &create).await),
        original
    );
    create.metadata.insert("pipeline".into(), "changed".into());
    assert!(matches!(
        posted(app, CREATE_PATH, MANAGEMENT, &create).await,
        CreateOutcome::Rejected {
            reason: RejectionReason::IdempotencyConflict,
            ..
        }
    ));
    create.attempt.attempt_key = "capacity".into();
    create.attempt.operation_id = "capacity".into();
    create.budget = budget();
    assert!(matches!(
        posted(app, CREATE_PATH, MANAGEMENT, &create).await,
        CreateOutcome::Rejected {
            reason: RejectionReason::Capacity,
            ..
        }
    ));

    drop(routers);
    let app = open(&db, 1).await.management;
    assert_eq!(
        ready(posted(&app, STATUS_PATH, MANAGEMENT, &status).await).target,
        original.target
    );
    let recovered: wire::Sandbox = posted(
        &app,
        GET_PATH,
        MANAGEMENT,
        wire::Get {
            target: original.target,
        },
    )
    .await;
    assert_eq!(recovered.state, wire::SandboxState::Stopped);
    assert_eq!(recovered.revision, 2);
    assert!(matches!(
        posted(&app, CREATE_PATH, MANAGEMENT, &create).await,
        CreateOutcome::Rejected {
            reason: RejectionReason::Capacity,
            ..
        }
    ));
    create.attempt.attempt_key = "replacement".into();
    assert_ne!(
        ready(posted(&app, CREATE_PATH, MANAGEMENT, create).await).target,
        recovered.target
    );
}

#[tokio::test]
async fn a_missing_attempt_can_be_fenced_and_late_create_cannot_admit_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("runtime.sqlite");
    let app = open(&db, 1).await.management;
    let mut create = fixture();
    let mut status = wire::CreateStatus {
        attempt: create.attempt.clone(),
        fence_if_missing: false,
    };
    assert!(matches!(
        posted(&app, STATUS_PATH, MANAGEMENT, &status).await,
        CreateOutcome::Unknown { .. }
    ));
    status.fence_if_missing = true;
    let fence = posted::<CreateOutcome>(&app, STATUS_PATH, MANAGEMENT, &status).await;
    assert!(matches!(fence, CreateOutcome::FencedNoEffect { .. }));
    drop(app);

    let app = open(&db, 1).await.management;
    status.fence_if_missing = false;
    assert_eq!(
        posted::<CreateOutcome>(&app, STATUS_PATH, MANAGEMENT, status).await,
        fence
    );
    create.budget = budget();
    assert_eq!(
        posted::<CreateOutcome>(&app, CREATE_PATH, MANAGEMENT, &create).await,
        fence
    );
    create.attempt.operation_id = "different-operation".into();
    assert!(matches!(
        posted(&app, CREATE_PATH, MANAGEMENT, &create).await,
        CreateOutcome::Rejected {
            reason: RejectionReason::IdempotencyConflict,
            ..
        }
    ));
    create.attempt.attempt_key = "different-attempt".into();
    let original = ready(posted(&app, CREATE_PATH, MANAGEMENT, &create).await);
    assert_eq!(
        ready(
            posted(
                &app,
                STATUS_PATH,
                MANAGEMENT,
                wire::CreateStatus {
                    attempt: create.attempt,
                    fence_if_missing: true,
                }
            )
            .await
        )
        .target,
        original.target,
    );
}

#[tokio::test]
async fn lease_changes_expiry_and_scoped_deletes_replay_once() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("runtime.sqlite");
    let routers = open(&db, 1).await;
    let app = &routers.management;
    let mut create = fixture();
    create.timeout_seconds = Some(1);
    let original = ready(posted(app, CREATE_PATH, MANAGEMENT, &create).await);
    let target = original.target.clone();
    let ready_at = time::OffsetDateTime::parse(
        &original.lease.ready_at,
        &time::format_description::well_known::Rfc3339,
    )
    .unwrap();
    let expires = time::OffsetDateTime::parse(
        &original.lease.expires_at,
        &time::format_description::well_known::Rfc3339,
    )
    .unwrap();
    assert_eq!(expires - ready_at, time::Duration::seconds(1));
    let mut patch = wire::Patch {
        target: target.clone(),
        budget: budget(),
        mutation_id: "edit".into(),
        expected_revision: 1,
        metadata: Some([("pipeline".into(), "updated".into())].into()),
        expires_at: Some(original.lease.expires_at.clone()),
    };
    let apply = |patch: wire::Patch| async {
        read::<PatchOutcome>(request(app, "PATCH", CREATE_PATH, MANAGEMENT, patch).await).await
    };
    let result = apply(patch.clone()).await;
    assert!(matches!(&result, PatchOutcome::Applied { sandbox, .. } if sandbox.revision == 2));
    assert_eq!(apply(patch.clone()).await, result);
    patch.mutation_id = "new-edit".into();
    assert!(
        matches!(apply(patch.clone()).await, PatchOutcome::Rejected { reason, .. } if reason == "revision_mismatch")
    );
    let v0_exec = format!("/v0/sandboxes/{}/exec", target.sandbox_id);
    assert_eq!(
        request(
            &routers.standalone,
            "POST",
            &v0_exec,
            STANDALONE,
            json!({"argv": ["true"]})
        )
        .await
        .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        request(
            &routers.standalone,
            "POST",
            CREATE_PATH,
            STANDALONE,
            &create
        )
        .await
        .status(),
        StatusCode::NOT_FOUND
    );

    let expired = expired_sandbox(app, &target).await;
    assert_eq!(expired.state, wire::SandboxState::Expired);
    assert_eq!(expired.revision, 3);
    patch.mutation_id = "late-edit".into();
    patch.expected_revision = 3;
    assert!(
        matches!(apply(patch).await, PatchOutcome::Rejected { reason, .. } if reason == "invalid_state")
    );
    create.attempt.attempt_key = "after-expiry".into();
    let replacement = ready(posted(app, CREATE_PATH, MANAGEMENT, create).await);

    let mut delete = wire::Delete {
        target,
        budget: budget(),
        operation_id: "delete".into(),
        originating_key_id: "key-1".into(),
    };
    assert_eq!(
        request(app, "POST", DELETE_PATH, MANAGEMENT, &delete)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    let mut foreign = delete.clone();
    foreign.target.account_id = "other-account".into();
    assert!(
        matches!(posted(app, DELETE_PATH, DELETE, foreign).await, DeleteOutcome::Rejected { reason, .. } if reason == "not_found")
    );
    let result: DeleteOutcome = posted(app, DELETE_PATH, DELETE, &delete).await;
    assert!(matches!(result, DeleteOutcome::Absent { .. }));
    assert_eq!(
        posted::<DeleteOutcome>(app, DELETE_PATH, DELETE, &delete).await,
        result
    );
    delete.target = replacement.target;
    assert!(matches!(posted(app, DELETE_PATH, DELETE, delete).await,
        DeleteOutcome::Rejected { reason, .. } if reason == "operation_conflict"));
}

#[tokio::test]
async fn pending_delete_checks_the_retry_deadline_and_keeps_its_receipt() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("runtime.sqlite");
    let sandbox = ready(
        posted(
            &open(&db, 1).await.management,
            CREATE_PATH,
            MANAGEMENT,
            fixture(),
        )
        .await,
    );
    let mut delete = wire::Delete {
        target: sandbox.target,
        budget: wire::Budget {
            deadline_ms: 0,
            remaining_ms: 0,
        },
        operation_id: "pending-delete".into(),
        originating_key_id: "key-1".into(),
    };
    let fingerprint = Sha256::digest(serde_json::to_vec(&delete).unwrap());
    let store = open_store(&db).await;
    assert!(
        store
            .begin_hosted_delete(pp_store::HostedMutation {
                account_id: &delete.target.account_id,
                host_id: &delete.target.host_id,
                purpose: "delete",
                resource: "",
                id: &delete.operation_id,
                fingerprint: &fingerprint,
            })
            .unwrap()
    );
    drop(store);

    let app = open(&db, 1).await.management;
    delete.budget = wire::Budget {
        deadline_ms: 1,
        remaining_ms: 1,
    };
    let outcome: DeleteOutcome = posted(&app, DELETE_PATH, DELETE, &delete).await;
    assert!(
        matches!(outcome, DeleteOutcome::Rejected { reason, .. } if reason == "deadline_exceeded")
    );
    delete.budget = budget();
    let outcome: DeleteOutcome = posted(&app, DELETE_PATH, DELETE, &delete).await;
    assert!(matches!(outcome, DeleteOutcome::Absent { .. }));
    delete.budget = wire::Budget {
        deadline_ms: 1,
        remaining_ms: 1,
    };
    assert_eq!(
        posted::<DeleteOutcome>(&app, DELETE_PATH, DELETE, delete).await,
        outcome
    );
}

#[tokio::test]
async fn customer_delete_hides_a_protected_hosted_record() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("runtime.sqlite");
    let create = fixture();
    let mut sandbox = ready(
        posted(
            &open(&db, 1).await.management,
            CREATE_PATH,
            MANAGEMENT,
            &create,
        )
        .await,
    );
    // Simulate a protected sandbox discovered in the local store. The hosted
    // patch route itself will never accept this label.
    let mut store = open_store(&db).await;
    let target = sandbox.target.clone();
    let mut record = store.hosted_record(&target).unwrap().unwrap();
    sandbox.metadata.insert("ppr.ignore".into(), "false".into());
    record.sandbox = sandbox;
    store
        .save_hosted_patch(
            pp_store::HostedMutation {
                account_id: &target.account_id,
                host_id: &target.host_id,
                purpose: "operator-test",
                resource: "local",
                id: "mark-protected",
                fingerprint: b"protected",
            },
            &json!({}),
            Some(&record),
        )
        .unwrap();
    drop(store);
    let routers = open(&db, 1).await;
    let delete = wire::Delete {
        target: target.clone(),
        budget: budget(),
        operation_id: "protected".into(),
        originating_key_id: "key-1".into(),
    };
    let outcome: DeleteOutcome = posted(&routers.management, DELETE_PATH, DELETE, delete).await;
    assert!(matches!(outcome, DeleteOutcome::Rejected { reason, .. } if reason == "not_found"));
    let path = format!("/v0/sandboxes/{}", target.sandbox_id);
    assert_eq!(
        request(&routers.standalone, "GET", &path, STANDALONE, json!({}))
            .await
            .status(),
        StatusCode::OK
    );
}

#[tokio::test]
async fn retired_disks_keep_their_quota_until_authorized_deletion() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("runtime.sqlite");
    let disk_mib = hosted_disk_mib();
    let app = open_with_disk_limit(&db, 2, disk_mib).await.management;
    let mut create = fixture();
    create.timeout_seconds = Some(1);
    let original = ready(posted(&app, CREATE_PATH, MANAGEMENT, &create).await);
    assert_eq!(
        ready(posted(&app, CREATE_PATH, MANAGEMENT, &create).await),
        original
    );

    let mut foreign = create.clone();
    foreign.attempt.account_id = "other-account".into();
    let lookup = wire::CreateStatus {
        attempt: foreign.attempt.clone(),
        fence_if_missing: false,
    };
    assert!(matches!(
        posted(&app, STATUS_PATH, MANAGEMENT, lookup).await,
        CreateOutcome::Unknown { .. }
    ));
    assert_eq!(
        request(&app, "POST", CREATE_PATH, MANAGEMENT, foreign)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );

    let expired = expired_sandbox(&app, &original.target).await;
    assert_eq!(expired.state, wire::SandboxState::Expired);
    drop(app);
    let store = open_store(&db).await;
    let usage = store
        .hosted_capacity_usage("acme", "host-1", "local-fake", "agent")
        .unwrap();
    assert_eq!(
        (usage.active, usage.profile_active, usage.disk_mib),
        (0, 0, u64::from(disk_mib))
    );
    let app = hosted_router(store, 2, disk_mib).management;
    create.attempt.attempt_key = "quota-check".into();
    create.attempt.operation_id = "quota-check".into();
    create.budget = budget();
    assert!(matches!(
        posted(&app, CREATE_PATH, MANAGEMENT, &create).await,
        CreateOutcome::Rejected {
            reason: RejectionReason::Capacity,
            ..
        }
    ));

    assert!(matches!(
        posted(
            &app,
            DELETE_PATH,
            DELETE,
            wire::Delete {
                target: original.target,
                budget: budget(),
                operation_id: "delete-retained".into(),
                originating_key_id: "key-1".into(),
            }
        )
        .await,
        DeleteOutcome::Absent { .. }
    ));
    create.attempt.attempt_key = "quota-released".into();
    create.attempt.operation_id = "quota-released".into();
    assert!(matches!(
        posted(&app, CREATE_PATH, MANAGEMENT, create).await,
        CreateOutcome::Ready { .. }
    ));
}

#[tokio::test]
async fn recovery_fences_an_unfinished_hosted_reservation() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("runtime.sqlite");
    drop(open(&db, 1).await);
    let create = fixture();
    // Simulate a crash after reserving the key and slot, before the readiness commit.
    let mut store = open_store(&db).await;
    let pending = PreparedReservation::new(&pp_api::Sandbox {
        id: uuid::Uuid::new_v4(),
        profile_id: "agent".into(),
        template_id: "agent".into(),
        node_id: "local-fake".into(),
        state: pp_api::SandboxState::Running,
        labels: Default::default(),
        created_at_ms: create.budget.deadline_ms - 30_000,
    })
    .unwrap();
    assert!(matches!(
        store
            .admit_hosted(
                &create.attempt,
                &[1],
                &pending,
                HostedLimits {
                    max_per_node: 1,
                    max_sandboxes: 1,
                    disk_mib: 1,
                    max_disk_mib: 1,
                },
                || Ok(None)
            )
            .unwrap(),
        HostedAdmission::Launch
    ));
    drop(store);
    let status = wire::CreateStatus {
        attempt: create.attempt,
        fence_if_missing: false,
    };
    let app = open(&db, 1).await.management;
    let released: CreateOutcome = posted(&app, STATUS_PATH, MANAGEMENT, &status).await;
    assert!(matches!(
        &released,
        CreateOutcome::Failed { attempt, reason, released_at: Some(timestamp) }
            if attempt == &status.attempt && reason == "interrupted_create" && timestamp.ends_with('Z')
    ));
    drop(app);
    let app = open(&db, 1).await.management;
    let after_restart: CreateOutcome = posted(&app, STATUS_PATH, MANAGEMENT, status).await;
    assert_eq!(released, after_restart);
    let mut fresh = fixture();
    fresh.attempt.attempt_key = "fresh-after-crash".into();
    assert!(matches!(
        posted(&app, CREATE_PATH, MANAGEMENT, fresh).await,
        CreateOutcome::Ready { .. }
    ));
}

#[tokio::test]
async fn hosted_snapshot_operations_reject_another_account_and_credential() {
    let app = hosted_router(Store::in_memory("local").unwrap(), 1, 500 * 1024).management;
    let sandbox = uuid::Uuid::new_v4();
    let snapshot = uuid::Uuid::new_v4();
    let mut create = fixture();
    create.attempt.account_id = "another-account".into();
    create.attempt.host_id = "host-1".into();
    for (operation, body) in [
        (
            "list",
            json!({"account_id": "another-account", "host_id": "host-1", "sandbox_id": sandbox}),
        ),
        (
            "get",
            json!({"account_id": "another-account", "host_id": "host-1", "sandbox_id": sandbox, "snapshot_id": snapshot}),
        ),
        (
            "restore",
            json!({"create": create, "source": {"sandbox_id": sandbox, "snapshot_id": snapshot}}),
        ),
        (
            "list",
            json!({"account_id": "acme", "host_id": "another-host", "sandbox_id": sandbox}),
        ),
    ] {
        let path = format!("/hosted/v1/snapshots/{operation}");
        assert_eq!(
            request(&app, "POST", &path, MANAGEMENT, body)
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
    }
    assert_eq!(
        request(
            &app,
            "POST",
            "/hosted/v1/snapshots/list",
            STANDALONE,
            json!({"account_id": "acme", "host_id": "host-1", "sandbox_id": sandbox})
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
}

fn hosted_disk_mib() -> u32 {
    pp_profile::built_in_profiles()
        .unwrap()
        .into_iter()
        .find(|profile| profile.id == "agent")
        .unwrap()
        .resources
        .disk_mb
        .get()
}

fn unique_create(index: usize, timeout: u32) -> wire::Create {
    let mut create = fixture();
    create.timeout_seconds = Some(timeout);
    create.attempt.attempt_key = format!("create-{index}");
    create.attempt.operation_id = format!("create-{index}");
    create
}

async fn disk_inventory(app: &Router, extension: bool) -> Value {
    let path = if extension {
        "/hosted/v1/sandboxes/list?disk_released=1"
    } else {
        "/hosted/v1/sandboxes/list"
    };
    posted(
        app,
        path,
        MANAGEMENT,
        json!({"account_id":"acme","host_id":"host-1","limit":100}),
    )
    .await
}

#[tokio::test]
async fn thirty_two_expiries_release_disk_and_keep_visible_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let app = hosted_router_with_release(
        open_store(&dir.path().join("runtime.sqlite")).await,
        16,
        16 * hosted_disk_mib(),
        true,
    )
    .management;
    for batch in 0..2 {
        for index in 0..16 {
            ready(
                posted(
                    &app,
                    CREATE_PATH,
                    MANAGEMENT,
                    unique_create(batch * 16 + index, 1),
                )
                .await,
            );
        }
        tokio::time::timeout(EXPIRY_WAIT, async {
            loop {
                let inventory = disk_inventory(&app, true).await;
                let items = inventory["items"].as_array().unwrap();
                assert_eq!(items.len(), (batch + 1) * 16);
                if items
                    .iter()
                    .all(|item| item["state"] == "expired" && item["disk_released"] == true)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("every sandbox expires and releases its disk");
    }
    ready(posted(&app, CREATE_PATH, MANAGEMENT, unique_create(32, 60)).await);
    let legacy: wire::InventoryPage =
        serde_json::from_value(disk_inventory(&app, false).await).unwrap();
    assert_eq!(legacy.items.len(), 33);
    assert_eq!(
        legacy
            .items
            .iter()
            .filter(|item| item.state == wire::SandboxState::Expired)
            .count(),
        32
    );
    let victim = legacy
        .items
        .into_iter()
        .find(|item| item.state == wire::SandboxState::Expired)
        .unwrap();
    assert!(matches!(
        posted(
            &app,
            DELETE_PATH,
            DELETE,
            wire::Delete {
                target: victim.target,
                budget: budget(),
                operation_id: "delete-released".into(),
                originating_key_id: "key-1".into(),
            }
        )
        .await,
        DeleteOutcome::Absent { .. }
    ));
}

#[tokio::test]
async fn startup_refills_sixteen_after_a_crash_and_replay_finishes_missing_disks() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("runtime.sqlite");
    let limit = 16 * hosted_disk_mib();
    let app = hosted_router_with_release(open_store(&db).await, 16, limit, true).management;
    for index in 0..16 {
        ready(posted(&app, CREATE_PATH, MANAGEMENT, unique_create(index, 60)).await);
    }
    drop(app);
    // The fresh fake node has no old disks. The sweep still has to record all
    // sixteen confirmations before admitting the new requests.
    let store = open_store(&db).await;
    let started = std::time::Instant::now();
    let app = hosted_router_with_release(store, 16, limit, true).management;
    // The start gives up on the sweep after five seconds.
    assert!(started.elapsed() < Duration::from_secs(5));
    eprintln!("startup refill sweep: {:?}", started.elapsed());
    let items = disk_inventory(&app, true).await;
    assert_eq!(
        items["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["state"] == "stopped" && item["disk_released"] == true)
            .count(),
        16
    );
    for index in 16..32 {
        ready(posted(&app, CREATE_PATH, MANAGEMENT, unique_create(index, 60)).await);
    }
    drop(app);
    // A runtime with the feature disabled can still decode and read the
    // original strict summary and exact public state.
    let store = open_store(&db).await;
    // This is the same reservation sum used by the previous runtime. The
    // stopped cohort released before refill must be charged zero in that sum.
    assert_eq!(
        store
            .hosted_capacity_usage("acme", "host-1", "local-fake", "agent")
            .unwrap()
            .disk_mib,
        u64::from(limit)
    );
    let app = hosted_router(store, 16, limit).management;
    let legacy: wire::InventoryPage =
        serde_json::from_value(disk_inventory(&app, false).await).unwrap();
    assert_eq!(legacy.items.len(), 32);
    assert!(
        legacy
            .items
            .iter()
            .all(|item| item.state == wire::SandboxState::Stopped)
    );
}

#[tokio::test]
async fn bounded_inventory_pages_preserve_the_cursor_for_large_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("runtime.sqlite");
    let limit = 16 * hosted_disk_mib();
    let metadata: std::collections::BTreeMap<_, _> = (0..32)
        .map(|index| (format!("{}-{index}", "k".repeat(60)), "🗺".repeat(256)))
        .collect();
    for batch in 0..7 {
        let app = hosted_router_with_release(open_store(&db).await, 16, limit, true).management;
        for index in batch * 16..((batch + 1) * 16).min(100) {
            let mut create = unique_create(index, 60);
            create.metadata = metadata.clone();
            ready(posted(&app, CREATE_PATH, MANAGEMENT, create).await);
        }
    }
    let app = hosted_router_with_release(open_store(&db).await, 16, limit, true).management;
    let mut cursor = Value::Null;
    let mut ids = std::collections::HashSet::new();
    loop {
        let response = request(
            &app,
            "POST",
            "/hosted/v1/sandboxes/list?disk_released=1",
            MANAGEMENT,
            json!({"account_id":"acme","host_id":"host-1","limit":100,"cursor":cursor}),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        // Same byte ceiling as Pilot's runtime HTTP reader.
        let bytes = to_bytes(response.into_body(), 261_632).await.unwrap();
        let page: Value = serde_json::from_slice(&bytes).unwrap();
        for item in page["items"].as_array().unwrap() {
            assert_eq!(item["disk_released"], true);
            assert!(ids.insert(item["target"]["sandbox_id"].as_str().unwrap().to_owned()));
        }
        cursor = page["next_cursor"].clone();
        if cursor.is_null() {
            break;
        }
    }
    assert_eq!(ids.len(), 100);
}

#[tokio::test]
async fn startup_does_not_release_a_recorded_capture_or_a_protected_or_local_sandbox() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("runtime.sqlite");
    let app = hosted_router(open_store(&db).await, 4, 4 * hosted_disk_mib());
    let capture = ready(
        posted(
            &app.management,
            CREATE_PATH,
            MANAGEMENT,
            unique_create(0, 60),
        )
        .await,
    );
    let ignored = ready(
        posted(
            &app.management,
            CREATE_PATH,
            MANAGEMENT,
            unique_create(1, 60),
        )
        .await,
    );
    let local: pp_api::Sandbox = {
        let response = request(
            &app.standalone,
            "POST",
            "/v0/sandboxes",
            STANDALONE,
            json!({"profile_id":"agent"}),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CREATED);
        serde_json::from_slice(&to_bytes(response.into_body(), 64 * 1024).await.unwrap()).unwrap()
    };
    drop(app);
    let mut store = open_store(&db).await;
    let disk = pp_store::HostedDisk::Capture(Some(uuid::Uuid::new_v4()));
    store.set_hosted_disk(&capture.target, disk).unwrap();
    let mut record = store.hosted_record(&ignored.target).unwrap().unwrap();
    record
        .sandbox
        .metadata
        .insert("ppr.ignore".into(), "true".into());
    store
        .save_hosted_patch(
            pp_store::HostedMutation {
                account_id: "acme",
                host_id: "host-1",
                purpose: "local-test",
                resource: "",
                id: "mark-protected",
                fingerprint: b"test",
            },
            &json!({}),
            Some(&record),
        )
        .unwrap();
    store.mark_sandbox_dead(ignored.target.sandbox_id).unwrap();
    let app = hosted_router_with_release(store, 4, 4 * hosted_disk_mib(), true);
    let items = disk_inventory(&app.management, true).await;
    assert_eq!(items["items"].as_array().unwrap().len(), 1);
    assert!(items["items"][0]["disk_released"].is_null());
    drop(app);
    let store = open_store(&db).await;
    assert_eq!(store.hosted_disk(&capture.target).unwrap(), disk);
    assert_eq!(
        store.hosted_disk(&ignored.target).unwrap(),
        pp_store::HostedDisk::Retained
    );
    assert!(
        store
            .sandbox(local.id)
            .unwrap()
            .is_some_and(|(_, deleted)| !deleted)
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_failed_scheduled_capture_retries_and_only_completion_releases_the_disk() {
    exercise_hosted_stop_capture(false).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_export_captured_while_running_cannot_release_the_stopped_disk() {
    exercise_hosted_stop_capture(true).await;
}

#[cfg(target_os = "linux")]
async fn exercise_hosted_stop_capture(during_export: bool) {
    use axum::{Json, routing::post};
    use std::os::unix::fs::MetadataExt;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("runtime.sqlite");
    let path = dir.path().join("node.sock");
    let socket = tokio::net::UnixListener::bind(&path).unwrap();
    let uid = std::fs::metadata(&path).unwrap().uid();
    // The first runtime still owns a live sandbox. Only later runtimes sweep.
    let stage = Arc::new(AtomicUsize::new(usize::MAX));
    let attempts = Arc::new(AtomicUsize::new(0));
    let snapshot = Arc::new(Mutex::new(None::<Value>));
    let node = {
        let (stage, attempts, snapshot) = (stage.clone(), attempts.clone(), snapshot.clone());
        Router::new().route("/node", post(move |Json(frame): Json<Value>| {
            let (stage, attempts, snapshot) = (stage.clone(), attempts.clone(), snapshot.clone());
            async move {
                let input = &frame["message"];
                let step = stage.load(Ordering::SeqCst);
                let result = match input["operation"].as_str().unwrap() {
                    "begin_idle_sleep" => json!({"result":"sleep_supported","value":false}),
                    "describe" => json!({"result":"capabilities","value":{"pause":false,"snapshots":false,"vmm_version":"fixture","cpu_model":"fixture"}}),
                    "sleep_supported" => json!({"result":"sleep_supported","value":false}),
                    "inventory" => json!({"result":"inventory","value":{"machines":[],"untracked_jails":[],
                        "backup":[{"schedule_seconds":null,"on_pause":false,"on_stop":during_export,"hosted":true}, pp_api::BackupHealth::default()]}}),
                    "hosted_create" => json!({"result":"hosted_ready","value":{"ready_at_ms":budget().deadline_ms - 30_000}}),
                    "hosted_lease_status" if step == usize::MAX => json!({"result":"lease_status","value":"Live"}),
                    "hosted_lease_status" => json!({"result":"lease_status","value":{"Retired":{"lease":null,"expired":true}}}),
                    "backup" if input["request"]["operation"] == "capture" => {
                        attempts.fetch_add(1, Ordering::SeqCst);
                        assert_eq!(input["request"]["sandbox"]["state"], "dead");
                        if during_export && step == 0 {
                            return Json(json!({"node_protocol_version":pp_api::NODE_PROTOCOL_VERSION,
                                "message":{"result":"backup","value":{"kind":"error","value":"busy"}}}));
                        }
                        let saved = json!({"id":uuid::Uuid::new_v4(),"status":"pending",
                            "source":input["request"]["sandbox"],"captured_at_ms":1});
                        *snapshot.lock().unwrap() = Some(saved.clone());
                        json!({"result":"backup","value":{"kind":"snapshot","value":saved}})
                    }
                    "backup" if input["request"]["operation"] == "get" => {
                        let mut saved = snapshot.lock().unwrap().clone().unwrap();
                        assert_eq!(input["request"]["id"], saved["id"]);
                        saved["status"] = json!(match (during_export, step) {
                            (false, 0 | 1) => "pending",
                            // The failed capture is no longer in the node's latest index
                            // after restart. Retrying a known failure is covered with a clock.
                            (false, 2) => return Json(json!({
                                "node_protocol_version":pp_api::NODE_PROTOCOL_VERSION,
                                "message":{"result":"backup","value":{"kind":"error","value":"missing"}}
                            })),
                            (true, 0 | 1) => "pending",
                            _ => "complete",
                        });
                        json!({"result":"backup","value":{"kind":"snapshot","value":saved}})
                    }
                    "release_hosted_disk" if during_export => {
                        if input["probe_only"] == true && step < 2 {
                            let mut saved = snapshot.lock().unwrap().clone().unwrap();
                            assert_eq!(saved["source"]["state"], "running");
                            saved["status"] = json!("pending");
                            json!({"result":"backup","value":{"kind":"snapshot","value":saved}})
                        } else if input["probe_only"] == true {
                            json!({"result":"lease_updated","value":false})
                        } else {
                            assert_eq!(input["captured"], true);
                            json!({"result":"lease_updated","value":true})
                        }
                    }
                    "release_hosted_disk" => {
                        if step == 0 {
                            let saved = snapshot.lock().unwrap().clone().unwrap();
                            return Json(json!({"node_protocol_version":pp_api::NODE_PROTOCOL_VERSION,
                                "message":{"result":"backup","value":{"kind":"snapshot","value":saved}}}));
                        }
                        assert!(step >= 3 && input["captured"] == true);
                        if !during_export && step == 3 {
                            // The node removed the disk, but the API's deadline expired before its reply.
                            tokio::time::sleep(Duration::from_secs(3)).await;
                        }
                        json!({"result":"lease_updated","value":true})
                    }
                    "delete" => json!({"result":"ok"}),
                    _ => panic!("unexpected node request {frame}"),
                };
                Json(json!({"node_protocol_version":pp_api::NODE_PROTOCOL_VERSION,"message":result}))
            }
        }))
    };
    let server = tokio::spawn(async move { axum::serve(socket, node).await.unwrap() });
    let open = |store, release| open_stop_capture_fixture(&path, uid, store, release);
    let app = open(open_store(&db).await, false).await.unwrap();
    let ready = ready(posted(&app, CREATE_PATH, MANAGEMENT, unique_create(0, 60)).await);
    drop(app);
    let mut store = open_store(&db).await;
    let running = store.sandbox(ready.target.sandbox_id).unwrap().unwrap().0;
    store.finish_hosted_expiry(ready.target.sandbox_id).unwrap();
    let source = if during_export {
        running
    } else {
        store.sandbox(ready.target.sandbox_id).unwrap().unwrap().0
    };
    *snapshot.lock().unwrap() = Some(json!({
        "id":uuid::Uuid::new_v4(),"status":"failed","source":source,"captured_at_ms":1,
    }));
    let mut wrong = ready.target.clone();
    wrong.generation += 1;
    store
        .set_hosted_disk(&wrong, pp_store::HostedDisk::Released)
        .unwrap();
    assert_eq!(
        store.hosted_disk(&ready.target).unwrap(),
        pp_store::HostedDisk::Retained
    );
    assert_eq!(
        store
            .hosted_capacity_usage("acme", "host-1", "local-firecracker", "agent")
            .unwrap()
            .disk_mib,
        u64::from(hosted_disk_mib())
    );
    let final_step = if during_export { 3 } else { 4 };
    for step in 0..=final_step {
        stage.store(step, Ordering::SeqCst);
        let started = std::time::Instant::now();
        let app = open(store, true).await.unwrap();
        if !during_export && step == 3 {
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "{:?}",
                started.elapsed()
            );
        }
        drop(app);
        // Holding the store lock ensures both startup and background work
        // from this runtime have finished before inspecting or advancing it.
        store = open_store(&db).await;
        assert_eq!(
            store.hosted_disk(&ready.target).unwrap().is_released(),
            step == final_step
        );
        if during_export {
            assert_eq!(
                attempts.load(Ordering::SeqCst),
                if step < 2 { 1 } else { 2 }
            );
        } else {
            assert_eq!(
                attempts.load(Ordering::SeqCst),
                if step < 2 { 0 } else { 1 }
            );
        }
    }
    let app = open(store, false).await.unwrap();
    let inventory = disk_inventory(&app, true).await;
    assert_eq!(inventory["items"][0]["state"], "expired");
    assert_eq!(inventory["items"][0]["disk_released"], true);
    let deleted: DeleteOutcome = posted(
        &app,
        DELETE_PATH,
        DELETE,
        wire::Delete {
            target: ready.target.clone(),
            budget: budget(),
            operation_id: "delete-released".into(),
            originating_key_id: "key-1".into(),
        },
    )
    .await;
    assert!(matches!(deleted, DeleteOutcome::Absent { .. }));
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        if during_export { 2 } else { 1 }
    );
    server.abort();
}

// A sleeping disk is backed up once, even when that check only confirms an
// older backup. With on_stop off, that capture is also the only record that a
// final backup is owed for anything the sandbox writes after it wakes.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_sleeping_disk_is_backed_up_once_and_the_final_backup_stays_owed() {
    use axum::{Json, routing::post};
    use pp_store::HostedDisk;
    use std::os::unix::fs::MetadataExt;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("runtime.sqlite");
    let path = dir.path().join("node.sock");
    let socket = tokio::net::UnixListener::bind(&path).unwrap();
    let uid = std::fs::metadata(&path).unwrap().uid();
    let stopped = Arc::new(AtomicBool::new(false));
    let disk_full = Arc::new(AtomicBool::new(true));
    let captures = Arc::new(Mutex::new(Vec::<Value>::new()));
    let reused = Arc::new(Mutex::new(Vec::<bool>::new()));
    let lookups = Arc::new(AtomicUsize::new(0));
    let missing = Arc::new(AtomicBool::new(false));
    let node = {
        let (stopped, captures, disk_full) = (stopped.clone(), captures.clone(), disk_full.clone());
        let (lookups, missing, reused) = (lookups.clone(), missing.clone(), reused.clone());
        Router::new().route("/node", post(move |Json(frame): Json<Value>| {
            let (stopped, captures, disk_full) = (stopped.clone(), captures.clone(), disk_full.clone());
            let (lookups, missing, reused) = (lookups.clone(), missing.clone(), reused.clone());
            async move {
                let input = &frame["message"];
                let result = match input["operation"].as_str().unwrap() {
                    "begin_idle_sleep" => json!({"result":"sleep_supported","value":true}),
                    "cancel_idle_sleep" => {
                        assert_eq!(input["wait"], true);
                        json!({"result":"ok"})
                    }
                    "describe" => json!({"result":"capabilities","value":{"pause":false,"snapshots":false,"vmm_version":"fixture","cpu_model":"fixture"}}),
                    "sleep_supported" => json!({"result":"sleep_supported","value":true}),
                    "inventory" => json!({"result":"inventory","value":{"machines":[],"untracked_jails":[],
                        "sleeping":captures.lock().unwrap().first().filter(|_| !stopped.load(Ordering::SeqCst))
                            .map(|saved| json!({saved["source"]["id"].as_str().unwrap():"asleep"})).unwrap_or(json!({})),
                        "backup":[{"schedule_seconds":null,"on_pause":false,"on_stop":false,"hosted":true,"retention_days":7}, pp_api::BackupHealth::default()]}}),
                    "hosted_create" => json!({"result":"hosted_ready","value":{"ready_at_ms":budget().deadline_ms - 30_000}}),
                    "sleep" if disk_full.load(Ordering::SeqCst) => json!({
                        "result":"host_capacity", "value":{"limit":100,"current":100,"resource":"disk"}
                    }),
                    "sleep" => json!({"result":"ok"}),
                    "power" => json!({"result":"power","value":pp_api::power::SandboxPower {
                        cannot_sleep: None, generation: 1, boot: 1, power: pp_api::power::SleepState::Asleep, wake_reason: None,
                        snapshot_bytes: 1, pause_ms: 1, parked_at_ms: Some(2), waiting_for_boot_confirmation: false,
                        on_wake: None,
                    }}),
                    "hosted_lease_status" if stopped.load(Ordering::SeqCst) => json!({"result":"lease_status","value":{"Retired":{"lease":null,"expired":true}}}),
                    "hosted_lease_status" => json!({"result":"lease_status","value":"Live"}),
                    "backup" if input["request"]["operation"] == "capture" => {
                        reused.lock().unwrap().push(input["request"]["reuse_unchanged"] == true);
                        let saved = json!({"id":uuid::Uuid::new_v4(),"status":"complete",
                            "source":input["request"]["sandbox"],"captured_at_ms":1});
                        captures.lock().unwrap().push(saved.clone());
                        json!({"result":"backup","value":{"kind":"snapshot","value":saved}})
                    }
                    "backup" if input["request"]["operation"] == "get" && missing.load(Ordering::SeqCst) => {
                        json!({"result":"backup","value":{"kind":"error","value":"missing"}})
                    }
                    "backup" if input["request"]["operation"] == "get" => {
                        lookups.fetch_add(1, Ordering::SeqCst);
                        let saved = captures.lock().unwrap().iter()
                            .find(|saved| saved["id"] == input["request"]["id"]).cloned().unwrap();
                        // The check may have confirmed a backup with another ID.
                        let mut saved = saved;
                        if saved["source"]["state"] == "running" {
                            saved["id"] = json!(uuid::Uuid::new_v4());
                        }
                        json!({"result":"backup","value":{"kind":"snapshot","value":saved}})
                    }
                    "release_hosted_disk" => {
                        assert_eq!(input["captured"], true, "released without the final backup");
                        json!({"result":"lease_updated","value":true})
                    }
                    _ => panic!("unexpected node request {frame}"),
                };
                Json(json!({"node_protocol_version":pp_api::NODE_PROTOCOL_VERSION,"message":result}))
            }
        }))
    };
    let server = tokio::spawn(async move { axum::serve(socket, node).await.unwrap() });
    let app = open_stop_capture_fixture(&path, uid, open_store(&db).await, false)
        .await
        .unwrap();
    let policy = json!({"account_id":"acme","host_id":"host-1","profile_id":"agent",
        "policy":{"enabled":true,"idle_seconds":60,"max_sleep_seconds":3600}});
    let reply = request(&app, "PUT", "/hosted/v1/sleep-policy", MANAGEMENT, policy).await;
    assert_eq!(reply.status(), StatusCode::OK);
    let ready = ready(posted(&app, CREATE_PATH, MANAGEMENT, unique_create(0, 60)).await);
    let sleep = || {
        request(
            &app,
            "POST",
            "/hosted/v1/sandboxes/sleep",
            MANAGEMENT,
            json!({"target":ready.target}),
        )
    };
    let reply = sleep().await;
    assert_eq!(reply.status(), StatusCode::CONFLICT);
    let failure: wire::HostedError =
        serde_json::from_slice(&to_bytes(reply.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(failure.code, "capacity");
    assert_eq!(failure.message, "sandbox disk capacity reached");
    assert!(captures.lock().unwrap().is_empty());
    disk_full.store(false, Ordering::SeqCst);
    assert_eq!(sleep().await.status(), StatusCode::OK);
    // An explicit request gets its own backup, which then covers this sleep.
    let body = json!({"account_id":"acme","host_id":"host-1","sandbox_id":ready.target.sandbox_id});
    let capture = "/hosted/v1/snapshots/capture";
    let reply = request(&app, "POST", capture, MANAGEMENT, body).await;
    assert_eq!(reply.status(), StatusCode::OK);
    drop(app);
    let mut store = open_store(&db).await;
    let asleep = captures.lock().unwrap()[1].clone();
    assert_eq!(asleep["source"]["state"], "running");
    assert_eq!(
        store.hosted_disk(&ready.target).unwrap(),
        HostedDisk::Capture(Some(asleep["id"].as_str().unwrap().parse().unwrap()))
    );

    lookups.store(0, Ordering::SeqCst);
    // After a restart, the recorded backup still covers this sleep.
    let app = open_stop_capture_fixture(&path, uid, store, false)
        .await
        .unwrap();
    until(|| lookups.load(Ordering::SeqCst) > 0).await;
    drop(app);
    store = open_store(&db).await;
    assert_eq!(captures.lock().unwrap().len(), 2);

    // If the node lost its record of that check, the disk is captured again.
    missing.store(true, Ordering::SeqCst);
    let app = open_stop_capture_fixture(&path, uid, store, false)
        .await
        .unwrap();
    until(|| captures.lock().unwrap().len() > 2).await;
    drop(app);
    store = open_store(&db).await;
    missing.store(false, Ordering::SeqCst);
    let again = captures.lock().unwrap()[2].clone();
    assert_eq!(again["source"]["state"], "running");
    assert_eq!(
        store.hosted_disk(&ready.target).unwrap(),
        HostedDisk::Capture(Some(again["id"].as_str().unwrap().parse().unwrap()))
    );

    store.finish_hosted_expiry(ready.target.sandbox_id).unwrap();
    stopped.store(true, Ordering::SeqCst);
    for released in [false, true] {
        let app = open_stop_capture_fixture(&path, uid, store, true)
            .await
            .unwrap();
        drop(app);
        store = open_store(&db).await;
        assert_eq!(
            store.hosted_disk(&ready.target).unwrap().is_released(),
            released
        );
    }
    let captures = captures.lock().unwrap();
    assert_eq!(captures.len(), 4);
    assert_eq!(*reused.lock().unwrap(), [true, false, true, true]);
    assert_eq!(captures[3]["source"]["state"], "dead");
    server.abort();
}

// With on_stop off, a capture of the running disk is the only record that a
// final backup is owed for anything the sandbox writes after it.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_running_capture_leaves_the_final_backup_owed() {
    use axum::{Json, routing::post};
    use pp_store::HostedDisk;
    use std::os::unix::fs::MetadataExt;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicU8, Ordering},
    };

    const RUNNING: u8 = 0;
    const BUSY: u8 = 1;
    const STOPPED: u8 = 2;

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("runtime.sqlite");
    let path = dir.path().join("node.sock");
    let socket = tokio::net::UnixListener::bind(&path).unwrap();
    let uid = std::fs::metadata(&path).unwrap().uid();
    let phase = Arc::new(AtomicU8::new(BUSY));
    let captures = Arc::new(Mutex::new(Vec::<Value>::new()));
    let node = {
        let (phase, captures) = (phase.clone(), captures.clone());
        Router::new().route("/node", post(move |Json(frame): Json<Value>| {
            let (phase, captures) = (phase.load(Ordering::SeqCst), captures.clone());
            async move {
                let input = &frame["message"];
                let result = match input["operation"].as_str().unwrap() {
                    "begin_idle_sleep" | "sleep_supported" => json!({"result":"sleep_supported","value":false}),
                    "describe" => json!({"result":"capabilities","value":{"pause":false,"snapshots":false,"vmm_version":"fixture","cpu_model":"fixture"}}),
                    "inventory" => json!({"result":"inventory","value":{"machines":[],"untracked_jails":[],
                        "backup":[{"schedule_seconds":null,"on_pause":false,"on_stop":false,"hosted":true}, pp_api::BackupHealth::default()]}}),
                    "hosted_create" => json!({"result":"hosted_ready","value":{"ready_at_ms":budget().deadline_ms - 30_000}}),
                    "hosted_lease_status" if phase == STOPPED => json!({"result":"lease_status","value":{"Retired":{"lease":null,"expired":true}}}),
                    "hosted_lease_status" => json!({"result":"lease_status","value":"Live"}),
                    "backup" if input["request"]["operation"] == "capture" && phase == BUSY => {
                        json!({"result":"backup","value":{"kind":"error","value":"busy"}})
                    }
                    "backup" if input["request"]["operation"] == "capture" => {
                        let saved = json!({"id":uuid::Uuid::new_v4(),"status":"complete",
                            "source":input["request"]["sandbox"],"captured_at_ms":1});
                        captures.lock().unwrap().push(saved.clone());
                        json!({"result":"backup","value":{"kind":"snapshot","value":saved}})
                    }
                    "backup" if input["request"]["operation"] == "get" => {
                        let saved = captures.lock().unwrap().iter()
                            .find(|saved| saved["id"] == input["request"]["id"]).cloned().unwrap();
                        json!({"result":"backup","value":{"kind":"snapshot","value":saved}})
                    }
                    "release_hosted_disk" => {
                        assert_eq!(input["captured"], true, "released without the final backup");
                        json!({"result":"lease_updated","value":true})
                    }
                    _ => panic!("unexpected node request {frame}"),
                };
                Json(json!({"node_protocol_version":pp_api::NODE_PROTOCOL_VERSION,"message":result}))
            }
        }))
    };
    let server = tokio::spawn(async move { axum::serve(socket, node).await.unwrap() });
    let mut app = open_stop_capture_fixture(&path, uid, open_store(&db).await, false)
        .await
        .unwrap();
    let ready = ready(posted(&app, CREATE_PATH, MANAGEMENT, unique_create(0, 60)).await);
    let sandbox = ready.target.sandbox_id;
    let capture = |app: Router| async move {
        let body = json!({"account_id":"acme","host_id":"host-1","sandbox_id":sandbox});
        request(
            &app,
            "POST",
            "/hosted/v1/snapshots/capture",
            MANAGEMENT,
            body,
        )
        .await
        .status()
    };
    // A capture that never started leaves nothing owed.
    assert!(!capture(app).await.is_success());
    let store = open_store(&db).await;
    assert_eq!(
        store.hosted_disk(&ready.target).unwrap(),
        HostedDisk::Retained
    );
    app = open_stop_capture_fixture(&path, uid, store, false)
        .await
        .unwrap();

    phase.store(RUNNING, Ordering::SeqCst);
    assert!(capture(app).await.is_success());
    let mut store = open_store(&db).await;
    let running = captures.lock().unwrap()[0].clone();
    assert_eq!(running["source"]["state"], "running");
    assert_eq!(
        store.hosted_disk(&ready.target).unwrap(),
        HostedDisk::Capture(Some(running["id"].as_str().unwrap().parse().unwrap()))
    );

    store.finish_hosted_expiry(ready.target.sandbox_id).unwrap();
    phase.store(STOPPED, Ordering::SeqCst);
    for released in [false, true] {
        let app = open_stop_capture_fixture(&path, uid, store, true)
            .await
            .unwrap();
        drop(app);
        store = open_store(&db).await;
        assert_eq!(
            store.hosted_disk(&ready.target).unwrap().is_released(),
            released
        );
    }
    let captures = captures.lock().unwrap();
    assert_eq!(captures.len(), 2);
    assert_eq!(captures[1]["source"]["state"], "dead");
    server.abort();
}

#[cfg(target_os = "linux")]
async fn until(done: impl Fn() -> bool) {
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        while !done() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
}

#[cfg(target_os = "linux")]
fn open_stop_capture_fixture(
    path: &Path,
    uid: u32,
    store: Store,
    release: bool,
) -> tokio::task::JoinHandle<Router> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || {
        let mut enrollment: pp_server::HostedEnrollment = serde_json::from_value(json!({
                "account_id":"acme","host_id":"host-1","data_origin":"https://host.example","trust_root_id":"root-1",
                "profiles":{"agent":{"revision":"rev-1","lease":{"default_seconds":60,"maximum_seconds":120}}}
            })).unwrap();
        enrollment.release_finished_disks = release;
        hosted_lifecycle(
            store,
            RuntimeToken::new(STANDALONE).unwrap(),
            &pp_profile::built_in_profiles().unwrap(),
            Some(pp_server::NodeClient::new(path, uid, "node-fixture".into()).unwrap()),
            NonZeroU32::new(2).unwrap(),
            enrollment,
            HostedManagementCredentials {
                lifecycle: RuntimeToken::new(MANAGEMENT).unwrap(),
                customer_delete: RuntimeToken::new(DELETE).unwrap(),
            },
        )
        .unwrap()
        .management
    })
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StopDiskCase {
    CompletedRunningCapture,
    WrongSandboxCapture,
    FailedRunningRelease,
    NoCapture,
    UncertainDisk,
    TimedOut,
    OlderNode,
    OwnerlessJail,
    QuarantinedSleeper,
    ArchiveAcrossRestart,
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_completed_running_capture_cannot_satisfy_a_required_final_backup() {
    check_stop_disk_case(StopDiskCase::CompletedRunningCapture).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_probe_cannot_record_another_sandboxes_capture() {
    check_stop_disk_case(StopDiskCase::WrongSandboxCapture).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_failed_running_capture_on_release_leaves_a_stopped_capture_owed() {
    check_stop_disk_case(StopDiskCase::FailedRunningRelease).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_missing_disk_without_a_capture_stops_charging_retained_quota() {
    check_stop_disk_case(StopDiskCase::NoCapture).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_quarantined_sleeper_is_stopped_and_keeps_its_disk_charge() {
    check_stop_disk_case(StopDiskCase::QuarantinedSleeper).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_node_error_cannot_confirm_the_final_disk_is_missing() {
    check_stop_disk_case(StopDiskCase::UncertainDisk).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_lease_status_timeout_cannot_confirm_the_final_disk_is_missing() {
    check_stop_disk_case(StopDiskCase::TimedOut).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_older_node_cannot_confirm_the_final_disk_is_missing() {
    check_stop_disk_case(StopDiskCase::OlderNode).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_ownerless_jail_allows_stopping_but_holds_quota_until_it_is_removed() {
    check_stop_disk_case(StopDiskCase::OwnerlessJail).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_retained_disk_finishes_its_owed_backup_after_the_runtime_reopens() {
    check_stop_disk_case(StopDiskCase::ArchiveAcrossRestart).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_completed_capture_cannot_release_a_retained_disk_during_cutover() {
    let hold = "PP_ADDITIONAL_RETAINED_CUTOVER_HOLD";
    if std::env::var_os(hold).is_none() {
        let dir = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "a_completed_capture_cannot_release_a_retained_disk_during_cutover",
                "--nocapture",
            ])
            .env(hold, dir.path().join("retained-cutover.json"))
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed; 0 failed"),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    check_stop_disk_case(StopDiskCase::ArchiveAcrossRestart).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn hosted_delete_rejects_customer_mutations_during_retained_cutover() {
    let hold = "PP_ADDITIONAL_RETAINED_CUTOVER_HOLD";
    let child = "PP_TEST_HOSTED_DELETE_HOLD";
    let dir = tempfile::tempdir().unwrap();
    if std::env::var_os(child).is_none() {
        let marker = dir.path().join("retained-cutover.json");
        std::fs::write(&marker, b"operation").unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "hosted_delete_rejects_customer_mutations_during_retained_cutover",
                "--nocapture",
            ])
            .env(child, "1")
            .env(hold, marker)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed; 0 failed"),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let db = dir.path().join("runtime.sqlite");
    let routers = open(&db, 2).await;
    let app = &routers.management;
    let ready = ready(posted(app, CREATE_PATH, MANAGEMENT, unique_create(0, 60)).await);
    let waking = pp_api::power::HostedWake {
        target: ready.target.clone(),
        allow_memory_loss: true,
    };
    let response = request(app, "POST", "/hosted/v1/sandboxes/wake", MANAGEMENT, waking).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(response.headers().contains_key("retry-after"));
    let body = to_bytes(response.into_body(), 4096).await.unwrap();
    let error: wire::HostedError = serde_json::from_slice(&body).unwrap();
    assert_eq!(error.code, "lifecycle_busy");
    assert_eq!(error.message, "runtime upgrade in progress");
    let delete = wire::Delete {
        target: ready.target,
        operation_id: "cutover-delete".into(),
        originating_key_id: "key-1".into(),
        budget: budget(),
    };
    let response = request(app, "POST", DELETE_PATH, DELETE, &delete).await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body = to_bytes(response.into_body(), 4096).await.unwrap();
    let error: wire::HostedError = serde_json::from_slice(&body).unwrap();
    assert_eq!(error.code, "conflict");

    std::fs::remove_file(std::env::var_os(hold).unwrap()).unwrap();
    let outcome: DeleteOutcome = posted(app, DELETE_PATH, DELETE, delete).await;
    assert!(matches!(outcome, DeleteOutcome::Absent { .. }));
}

#[cfg(target_os = "linux")]
async fn check_stop_disk_case(case: StopDiskCase) {
    use StopDiskCase::*;
    use axum::{Json, routing::post};
    use pp_store::HostedDisk;
    use std::os::unix::fs::MetadataExt;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("runtime.sqlite");
    let path = dir.path().join("node.sock");
    let socket = tokio::net::UnixListener::bind(&path).unwrap();
    let uid = std::fs::metadata(&path).unwrap().uid();
    let old_snapshot = Arc::new(Mutex::new(Value::Null));
    let retry = Arc::new(AtomicBool::new(false));
    let first_create = Arc::new(AtomicBool::new(true));
    let ownerless = dir.path().join("ownerless-jail");
    if case == OwnerlessJail {
        std::fs::create_dir(&ownerless).unwrap();
    }
    let attempts = Arc::new(AtomicUsize::new(0));
    let node = {
        let (old_snapshot, retry, attempts) =
            (old_snapshot.clone(), retry.clone(), attempts.clone());
        let first_create = first_create.clone();
        let ownerless = ownerless.clone();
        Router::new().route("/node", post(move |Json(frame): Json<Value>| {
            let (old_snapshot, retry, attempts) =
                (old_snapshot.clone(), retry.clone(), attempts.clone());
            let first_create = first_create.clone();
            let ownerless = ownerless.clone();
            async move {
                let input = &frame["message"];
                let snapshot = || json!({"result":"backup","value":{
                    "kind":"snapshot","value":old_snapshot.lock().unwrap().clone()
                }});
                let result = match input["operation"].as_str().unwrap() {
                    "describe" => json!({"result":"capabilities","value":{"pause":false,"snapshots":false,"vmm_version":"fixture","cpu_model":"fixture"}}),
                    "begin_idle_sleep" | "sleep_supported" => json!({"result":"sleep_supported","value":false}),
                    "inventory" => json!({"result":"inventory","value":{"machines":[],"untracked_jails":[],
                        "backup":[{"schedule_seconds":null,"on_pause":false,"on_stop":!matches!(case, FailedRunningRelease | ArchiveAcrossRestart),"hosted":true}, pp_api::BackupHealth::default()]}}),
                    "hosted_create" => json!({"result":"hosted_ready","value":{"ready_at_ms":budget().deadline_ms - 30_000}}),
                    "hosted_lease_status" => match case {
                        OwnerlessJail | ArchiveAcrossRestart | QuarantinedSleeper if first_create.load(Ordering::SeqCst) => json!({"result":"lease_status","value":"Live"}),
                        QuarantinedSleeper => json!({"result":"lease_status","value":{"Quarantined":{"expired":false}}}),
                        CompletedRunningCapture | NoCapture | OlderNode | OwnerlessJail | TimedOut | UncertainDisk => json!({"result":"lease_status","value":"Missing"}),
                        FailedRunningRelease if !retry.load(Ordering::SeqCst) => json!({"result":"lease_status","value":"Live"}),
                        _ => json!({"result":"lease_status","value":{"Retired":{"lease":null,"expired":true}}}),
                    },
                    "confirm_hosted_disk_missing" => match case {
                        CompletedRunningCapture | NoCapture => json!({"result":"hosted_disk_missing","value":true}),
                        OwnerlessJail => json!({"result":"hosted_disk_missing","value":!ownerless.try_exists().unwrap()}),
                        UncertainDisk => json!({"result":"error","value":"untracked jail may contain hosted disk"}),
                        TimedOut => std::future::pending().await,
                        OlderNode => return Err(StatusCode::UNPROCESSABLE_ENTITY),
                        _ => panic!("unexpected disk absence check in {case:?}"),
                    },
                    "release_hosted_disk" if case == ArchiveAcrossRestart => {
                        attempts.fetch_add(1, Ordering::SeqCst);
                        assert_eq!(input["captured"], true);
                        assert_eq!(input["probe_only"], false);
                        json!({"result":"lease_updated","value":true})
                    }
                    "release_hosted_disk" if case == CompletedRunningCapture => {
                        // Accepting the stale completed capture would release the disk without a loss receipt.
                        assert_eq!(input["captured"], true);
                        json!({"result":"lease_updated","value":true})
                    }
                    "release_hosted_disk" if retry.load(Ordering::SeqCst) => {
                        assert_ne!(input["probe_only"], input["captured"]);
                        json!({"result":"lease_updated","value":input["captured"]})
                    }
                    "release_hosted_disk" if matches!(case, WrongSandboxCapture | FailedRunningRelease) => {
                        assert_eq!(input["probe_only"], case == WrongSandboxCapture);
                        assert_eq!(input["captured"], false);
                        snapshot()
                    }
                    "backup" if input["request"]["operation"] == "get" => snapshot(),
                    "backup" if input["request"]["operation"] == "capture" && retry.load(Ordering::SeqCst) => {
                        attempts.fetch_add(1, Ordering::SeqCst);
                        assert_eq!(input["request"]["sandbox"]["state"], "dead");
                        let saved = json!({"id":uuid::Uuid::new_v4(),"status":"pending",
                            "source":input["request"]["sandbox"],"captured_at_ms":1});
                        *old_snapshot.lock().unwrap() = saved;
                        snapshot()
                    }
                    _ => panic!("unexpected node request in {case:?}: {frame}"),
                };
                Ok(Json(json!({"node_protocol_version":pp_api::NODE_PROTOCOL_VERSION,"message":result})))
            }
        }))
    };
    let server = tokio::spawn(async move { axum::serve(socket, node).await.unwrap() });
    let app = open_stop_capture_fixture(&path, uid, open_store(&db).await, false)
        .await
        .unwrap();
    let ready = ready(posted(&app, CREATE_PATH, MANAGEMENT, unique_create(0, 60)).await);
    drop(app);
    let mut store = open_store(&db).await;
    let mut source = store.sandbox(ready.target.sandbox_id).unwrap().unwrap().0;
    if !matches!(case, OwnerlessJail | QuarantinedSleeper) {
        store.finish_hosted_expiry(ready.target.sandbox_id).unwrap();
    }
    first_create.store(false, Ordering::SeqCst);
    let capture = uuid::Uuid::new_v4();
    let (disk, status) = match case {
        CompletedRunningCapture => {
            // Background observation can already have marked the sandbox dead.
            source.state = pp_api::SandboxState::Running;
            (HostedDisk::Capture(Some(capture)), "complete")
        }
        ArchiveAcrossRestart => {
            source.state = pp_api::SandboxState::Dead;
            (HostedDisk::Capture(Some(capture)), "pending")
        }
        WrongSandboxCapture => {
            source.state = pp_api::SandboxState::Dead;
            source.id = uuid::Uuid::new_v4();
            (HostedDisk::Capture(None), "pending")
        }
        _ => (HostedDisk::Retained, "failed"),
    };
    *old_snapshot.lock().unwrap() = json!({
        "id":capture,"status":status,"source":source,"captured_at_ms":1,
    });
    store.set_hosted_disk(&ready.target, disk).unwrap();
    let app = open_stop_capture_fixture(&path, uid, store, true)
        .await
        .unwrap();
    let lost = matches!(case, CompletedRunningCapture | NoCapture);
    if case == QuarantinedSleeper {
        let inventory = tokio::time::timeout(std::time::Duration::from_secs(35), async {
            loop {
                let inventory = disk_inventory(&app, true).await;
                if inventory["items"][0]["state"] == "stopped" {
                    break inventory;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the runtime reports the quarantined sleeper as stopped");
        assert_eq!(inventory["items"][0]["target"], json!(ready.target));
        assert!(inventory["items"][0]["disk_released"].is_null());
    }
    drop(app);
    let store = open_store(&db).await;
    let expected = match case {
        CompletedRunningCapture | NoCapture => HostedDisk::Lost,
        WrongSandboxCapture | FailedRunningRelease => HostedDisk::Capture(None),
        ArchiveAcrossRestart => HostedDisk::Capture(Some(capture)),
        UncertainDisk | TimedOut | OlderNode | OwnerlessJail | QuarantinedSleeper => {
            HostedDisk::Retained
        }
    };
    assert_eq!(store.hosted_disk(&ready.target).unwrap(), expected);
    assert_eq!(
        store
            .hosted_capacity_usage("acme", "host-1", "local-firecracker", "agent")
            .unwrap()
            .disk_mib,
        if lost {
            0
        } else {
            u64::from(hosted_disk_mib())
        }
    );

    if case == ArchiveAcrossRestart {
        assert_eq!(attempts.load(Ordering::SeqCst), 0);
        let retained = store.hosted_record(&ready.target).unwrap().unwrap();
        assert_eq!(retained.sandbox.target, ready.target);
        assert_eq!(retained.sandbox.state, wire::SandboxState::Expired);
        old_snapshot.lock().unwrap()["status"] = json!("complete");
        let store = if let Some(hold) = std::env::var_os("PP_ADDITIONAL_RETAINED_CUTOVER_HOLD") {
            std::fs::write(&hold, b"operation").unwrap();
            let app = open_stop_capture_fixture(&path, uid, store, true)
                .await
                .unwrap();
            drop(app);
            let store = open_store(&db).await;
            assert_eq!(attempts.load(Ordering::SeqCst), 0);
            assert_eq!(
                store.hosted_disk(&ready.target).unwrap(),
                HostedDisk::Capture(Some(capture))
            );
            assert_eq!(
                store
                    .hosted_capacity_usage("acme", "host-1", "local-firecracker", "agent")
                    .unwrap()
                    .disk_mib,
                u64::from(hosted_disk_mib())
            );
            std::fs::remove_file(hold).unwrap();
            store
        } else {
            store
        };
        let app = open_stop_capture_fixture(&path, uid, store, true)
            .await
            .unwrap();
        drop(app);
        let store = open_store(&db).await;
        assert_eq!(
            store.hosted_disk(&ready.target).unwrap(),
            HostedDisk::Released
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert_eq!(
            store
                .hosted_capacity_usage("acme", "host-1", "local-firecracker", "agent")
                .unwrap()
                .disk_mib,
            0
        );
    } else if case == FailedRunningRelease {
        retry.store(true, Ordering::SeqCst);
        let app = open_stop_capture_fixture(&path, uid, store, true)
            .await
            .unwrap();
        drop(app);
        let store = open_store(&db).await;
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert!(matches!(
            store.hosted_disk(&ready.target).unwrap(),
            HostedDisk::Capture(Some(_))
        ));
        old_snapshot.lock().unwrap()["status"] = json!("complete");
        let app = open_stop_capture_fixture(&path, uid, store, true)
            .await
            .unwrap();
        drop(app);
        let store = open_store(&db).await;
        assert_eq!(
            store.hosted_disk(&ready.target).unwrap(),
            HostedDisk::Released
        );
        assert_eq!(
            store
                .hosted_capacity_usage("acme", "host-1", "local-firecracker", "agent")
                .unwrap()
                .disk_mib,
            0
        );
    } else if case == OwnerlessJail {
        let record = store.hosted_record(&ready.target).unwrap().unwrap();
        assert_eq!(record.sandbox.state, wire::SandboxState::Stopped);
        std::fs::remove_dir(ownerless).unwrap();
        let app = open_stop_capture_fixture(&path, uid, store, true)
            .await
            .unwrap();
        drop(app);
        let store = open_store(&db).await;
        assert_eq!(store.hosted_disk(&ready.target).unwrap(), HostedDisk::Lost);
        assert_eq!(
            store
                .hosted_capacity_usage("acme", "host-1", "local-firecracker", "agent")
                .unwrap()
                .disk_mib,
            0
        );
    } else if lost {
        let app = open_stop_capture_fixture(&path, uid, store, false)
            .await
            .unwrap();
        assert_eq!(
            disk_inventory(&app, true).await["items"][0]["disk_released"],
            true
        );
    }
    server.abort();
}

fn type_fixtures() -> Value {
    serde_json::from_str(include_str!(
        "../../../contracts/runtime-api/sandbox-types/v1/hosted-types.fixtures.json"
    ))
    .unwrap()
}

fn local_type_put(mut body: Value) -> Value {
    body["account_id"] = json!("acme");
    body["host_id"] = json!("host-1");
    body
}

fn type_rehash(body: &mut Value) {
    let canonical = serde_json::to_string(&body["spec"]).unwrap();
    body["revision"] = json!(format!("sha256-{:x}", Sha256::digest(canonical)));
}

async fn put_type(app: &HostedLifecycle, body: Value) -> (StatusCode, Value) {
    let response = request(&app.management, "PUT", "/hosted/v1/types", MANAGEMENT, body).await;
    let status = response.status();
    let reply =
        serde_json::from_slice(&to_bytes(response.into_body(), 65536).await.unwrap()).unwrap();
    (status, reply)
}

#[tokio::test]
async fn management_types_refuse_mismatched_identity_bounds_and_unapproved_access() {
    let fixture = type_fixtures();
    let body = local_type_put(fixture["runtime_put"].clone());
    let dir = tempfile::tempdir().unwrap();
    let app = open(&dir.path().join("runtime.sqlite"), 2).await;
    let denied = request(
        &app.management,
        "PUT",
        "/hosted/v1/types",
        STANDALONE,
        &body,
    )
    .await;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    let mut wrong = body.clone();
    wrong["host_id"] = json!("not-enrolled");
    assert_eq!(put_type(&app, wrong).await.1["code"], "not_found");
    let mut wrong = body.clone();
    wrong["revision"] = json!(format!("sha256-{}", "0".repeat(64)));
    assert_eq!(put_type(&app, wrong).await.1["code"], "type_invalid");
    let mut wrong = body.clone();
    wrong["spec"]["max_per_server"] = json!(3);
    type_rehash(&mut wrong);
    assert_eq!(put_type(&app, wrong).await.1["code"], "type_limit_exceeded");
    let mut wrong = body.clone();
    wrong["spec"]["lease"]["maximum_seconds"] = json!(86_401);
    type_rehash(&mut wrong);
    assert_eq!(put_type(&app, wrong).await.1["code"], "type_limit_exceeded");
    let mut wrong = body.clone();
    wrong["spec"]["sleep"] = json!({"mode": "never"});
    assert_eq!(
        put_type(&app, wrong).await.1["code"],
        "type_sleep_unavailable"
    );
    let mut wrong = body.clone();
    wrong["spec"]["resources"]["disk_mb"] = json!(600 * 1024);
    type_rehash(&mut wrong);
    let refusal = put_type(&app, wrong).await.1;
    assert_eq!(refusal["code"], "type_too_large");
    assert_eq!(refusal["resource"], "disk_mb");
    assert_eq!(refusal["limit"], 500 * 1024);

    assert_eq!(put_type(&app, body.clone()).await.1["result"], "applied");
    assert_eq!(put_type(&app, body.clone()).await.1["result"], "unchanged");
    let mut changed = body.clone();
    changed["active"] = json!(false);
    assert_eq!(
        put_type(&app, changed).await.1["code"],
        "type_version_stale"
    );
    let mut widening = local_type_put(fixture["runtime_put_open"].clone());
    widening.as_object_mut().unwrap().remove("approval");
    assert_eq!(
        put_type(&app, widening.clone()).await.1["code"],
        "type_approval_required"
    );
    widening["approval"] = fixture["internet_approval"]["proof"].clone();
    widening["approval"]["manifest"] = json!("{invalid}");
    assert_eq!(
        put_type(&app, widening).await.1["code"],
        "type_approval_invalid"
    );
}

#[tokio::test]
async fn baseline_stop_survives_restart_without_fencing_standalone_agent() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runtime.sqlite");
    let fixture = type_fixtures();
    let app = open(&path, 4).await;
    let baseline = |name: &str| {
        let mut body = local_type_put(fixture["baseline"][name].clone());
        body["revision"] = json!("rev-1");
        body
    };
    let wrong = local_type_put(fixture["baseline"]["mismatched_revision"].clone());
    assert_eq!(put_type(&app, wrong).await.1["code"], "type_invalid");
    let wrong = local_type_put(fixture["baseline"]["opaque_revision_with_spec"].clone());
    assert_eq!(put_type(&app, wrong).await.1["code"], "type_invalid");
    assert_eq!(put_type(&app, baseline("stop")).await.1["baseline"], true);
    drop(app);

    let app = open(&path, 4).await;
    let outcome: CreateOutcome = posted(
        &app.management,
        CREATE_PATH,
        MANAGEMENT,
        unique_create(11, 60),
    )
    .await;
    assert!(matches!(
        outcome,
        CreateOutcome::Rejected {
            reason: RejectionReason::ProfileUnavailable,
            ..
        }
    ));
    let canary = request(
        &app.standalone,
        "POST",
        "/v0/sandboxes",
        STANDALONE,
        json!({"profile_id": "agent"}),
    )
    .await;
    assert!(canary.status().is_success(), "{}", canary.status());
    assert_eq!(
        put_type(&app, baseline("offer")).await.1["result"],
        "applied"
    );
    let outcome: CreateOutcome = posted(
        &app.management,
        CREATE_PATH,
        MANAGEMENT,
        unique_create(12, 60),
    )
    .await;
    assert_eq!(ready(outcome).profile_revision, "rev-1");
}

#[tokio::test]
async fn public_hosted_and_standalone_summary_never_report_internal_catalog_ids() {
    let dir = tempfile::tempdir().unwrap();
    let app = open(&dir.path().join("runtime.sqlite"), 4).await;
    let put = local_type_put(type_fixtures()["runtime_put"].clone());
    assert_eq!(put_type(&app, put.clone()).await.0, StatusCode::OK);
    let mut create = unique_create(17, 60);
    create.profile_id = "browser".into();
    create.profile_revision = put["revision"].as_str().unwrap().into();
    let outcome: CreateOutcome = posted(&app.management, CREATE_PATH, MANAGEMENT, create).await;
    let sandbox = ready(outcome);
    assert_eq!(sandbox.profile_id, "browser");
    assert_eq!(sandbox.profile_revision, put["revision"]);
    let snapshot = request(&app.standalone, "GET", "/v0/sandboxes", STANDALONE, ()).await;
    let items = to_bytes(snapshot.into_body(), 65536).await.unwrap();
    let items = std::str::from_utf8(&items).unwrap();
    assert!(items.contains("browser"));
    assert!(!items.contains("tv-"));
    let profiles = request(&app.standalone, "GET", "/v0/profiles", STANDALONE, ()).await;
    let profiles = to_bytes(profiles.into_body(), 65536).await.unwrap();
    assert!(!std::str::from_utf8(&profiles).unwrap().contains("tv-"));
}

fn sleepy_type(sleep: Value, on_wake: Value) -> Value {
    let mut body = local_type_put(type_fixtures()["runtime_put"].clone());
    body["spec"]["schema"] = json!("sandbox-type-spec/v2");
    body["spec"]["sleep"] = sleep;
    body["spec"]["on_wake"] = on_wake;
    type_rehash(&mut body);
    body
}

fn sleep_settings() -> Value {
    json!({"mode":"fixed","idle_seconds":600,"keep_memory":false,"max_sleep_seconds":7200,
        "allow_background":true,"allow_connections":false})
}

#[tokio::test]
async fn the_second_type_spec_checks_its_sleep_settings() {
    let dir = tempfile::tempdir().unwrap();
    let app = open(&dir.path().join("runtime.sqlite"), 2).await;
    let command = json!({"argv":["/bin/refresh"],"timeout_ms":1000,"wait_ms":0});
    let never = || json!({"mode":"never"});
    let with = |key: &str, value: Value| {
        let mut sleep = sleep_settings();
        sleep[key] = value;
        sleep
    };
    let mut invalid = vec![
        sleepy_type(never(), command.clone()),
        sleepy_type(json!({"mode":"automatic"}), Value::Null),
        sleepy_type(Value::Null, Value::Null),
        sleepy_type(with("idle_seconds", json!(59)), Value::Null),
        sleepy_type(with("max_sleep_seconds", json!(86_401)), Value::Null),
        sleepy_type(with("keep_memory", Value::Null), Value::Null),
        sleepy_type(with("extra", json!(1)), Value::Null),
        sleepy_type(
            sleep_settings(),
            json!({"argv":[],"timeout_ms":1000,"wait_ms":0}),
        ),
        // Every field is sent, so a default cannot change what was approved.
        sleepy_type(sleep_settings(), json!({"argv":["/bin/refresh"]})),
    ];
    let mut missing = sleepy_type(never(), Value::Null);
    missing["spec"].as_object_mut().unwrap().remove("on_wake");
    type_rehash(&mut missing);
    invalid.push(missing);
    let mut first = sleepy_type(never(), Value::Null);
    first["spec"]["schema"] = json!("sandbox-type-spec/v1");
    type_rehash(&mut first);
    invalid.push(first);
    for body in invalid {
        let spec = body["spec"].clone();
        assert_eq!(
            put_type(&app, body).await.1["code"],
            "type_invalid",
            "{spec}"
        );
    }
    // Sleep is off on this server. A wrong revision would be `type_invalid`.
    let examples: Value = serde_json::from_str(include_str!(
        "../../../contracts/runtime-api/sandbox-types/v2/sandbox-type-spec.fixtures.json"
    ))
    .unwrap();
    for name in ["keeps_memory", "starts_from_disk"] {
        let mut body = local_type_put(type_fixtures()["runtime_put"].clone());
        body["spec"] = examples[name]["spec"].clone();
        body["revision"] = examples[name]["revision"].clone();
        let refusal = put_type(&app, body).await;
        assert_eq!(refusal.1["code"], "type_sleep_unavailable", "{name}");
    }
    let sleepy = sleepy_type(sleep_settings(), command);
    let refusal = put_type(&app, sleepy).await;
    assert_eq!(refusal.1["code"], "type_sleep_unavailable");
    let reply = put_type(&app, sleepy_type(never(), Value::Null)).await;
    assert_eq!(reply.1["result"], "applied");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_type_decides_how_its_sandboxes_sleep() {
    use axum::{Json, routing::post};
    use std::os::unix::fs::MetadataExt;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    };

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("runtime.sqlite");
    let path = dir.path().join("node.sock");
    let socket = tokio::net::UnixListener::bind(&path).unwrap();
    let uid = std::fs::metadata(&path).unwrap().uid();
    let sleeps = Arc::new(Mutex::new(Vec::<Value>::new()));
    let woke = Arc::new(AtomicBool::new(false));
    let node = {
        let sleeps = sleeps.clone();
        Router::new().route("/node", post(move |Json(frame): Json<Value>| {
            let (sleeps, woke) = (sleeps.clone(), woke.clone());
            async move {
                let input = &frame["message"];
                let result = match input["operation"].as_str().unwrap() {
                    "begin_idle_sleep" | "sleep_supported" => json!({"result":"sleep_supported","value":true}),
                    "cancel_idle_sleep" => json!({"result":"ok"}),
                    "check_type_profile" => json!({"result":"type_profile_check","value":null}),
                    "describe" => json!({"result":"capabilities","value":{"pause":false,"snapshots":false,"vmm_version":"fixture","cpu_model":"fixture"}}),
                    "inventory" => json!({"result":"inventory","value":{"machines":[],"untracked_jails":[],"sleeping":{},
                        "backup":[{"schedule_seconds":null,"on_pause":false,"on_stop":false,"hosted":true,"retention_days":null}, pp_api::BackupHealth::default()]}}),
                    "hosted_create" => json!({"result":"hosted_ready","value":{"ready_at_ms":budget().deadline_ms - 30_000}}),
                    "sleep" => {
                        sleeps.lock().unwrap().push(input.clone());
                        json!({"result":"ok"})
                    }
                    "wake" => {
                        woke.store(true, Ordering::SeqCst);
                        json!({"result":"woke","value":false})
                    }
                    "power" if woke.load(Ordering::SeqCst) => json!({"result":"power","value":{
                        "generation":1,"boot":2,"power":"awake","wake_reason":"memory_not_kept",
                        "snapshot_bytes":0,"pause_ms":0,"parked_at_ms":null,"waiting_for_boot_confirmation":false,
                    }}),
                    "power" => json!({"result":"power","value":pp_api::power::SandboxPower {
                        cannot_sleep: None, generation: 1, boot: 1, power: pp_api::power::SleepState::Asleep, wake_reason: None,
                        snapshot_bytes: 0, pause_ms: 1, parked_at_ms: Some(2), waiting_for_boot_confirmation: false,
                        on_wake: None,
                    }}),
                    "hosted_lease_status" => json!({"result":"lease_status","value":"Live"}),
                    _ => panic!("unexpected node request {frame}"),
                };
                Json(json!({"node_protocol_version":pp_api::NODE_PROTOCOL_VERSION,"message":result}))
            }
        }))
    };
    let server = tokio::spawn(async move { axum::serve(socket, node).await.unwrap() });
    let app = open_stop_capture_fixture(&path, uid, open_store(&db).await, false)
        .await
        .unwrap();
    // A profile's policy does not reach the sandboxes of a type that never sleeps.
    let policy = json!({"account_id":"acme","host_id":"host-1","profile_id":"agent",
        "policy":{"enabled":true,"idle_seconds":60,"max_sleep_seconds":3600}});
    let reply = request(&app, "PUT", "/hosted/v1/sleep-policy", MANAGEMENT, policy).await;
    assert_eq!(reply.status(), StatusCode::OK);
    let command = json!({"argv":["/bin/refresh"],"timeout_ms":1000,"wait_ms":0});
    let mut index = 0;
    for (sleep, on_wake, version) in [
        (sleep_settings(), command.clone(), 1),
        (json!({"mode":"never"}), Value::Null, 2),
    ] {
        // The size of the installed profile, so that only sleep differs from it.
        let mut body = sleepy_type(sleep.clone(), on_wake);
        let base = &pp_profile::built_in_profiles().unwrap()[0].resources;
        body["spec"]["resources"] = json!({"disk_mb":base.disk_mb,"memory_mb":base.memory_mb,
            "shm_mb":base.shm_mb,"vcpu":base.vcpu});
        body["version"] = json!(version);
        type_rehash(&mut body);
        let reply = request(&app, "PUT", "/hosted/v1/types", MANAGEMENT, &body).await;
        let status = reply.status();
        let bytes = to_bytes(reply.into_body(), 65536).await.unwrap();
        assert_eq!(
            status,
            StatusCode::OK,
            "{}",
            String::from_utf8_lossy(&bytes)
        );
        index += 1;
        let mut create = unique_create(index, 60);
        create.profile_id = body["type_id"].as_str().unwrap().into();
        create.profile_revision = body["revision"].as_str().unwrap().into();
        let ready = ready(posted(&app, CREATE_PATH, MANAGEMENT, create).await);
        let reply = request(
            &app,
            "POST",
            "/hosted/v1/sandboxes/sleep",
            MANAGEMENT,
            json!({"target":ready.target}),
        )
        .await;
        if sleep["mode"] == "never" {
            assert_ne!(reply.status(), StatusCode::OK);
            assert_eq!(sleeps.lock().unwrap().len(), 1);
            continue;
        }
        let status = reply.status();
        let bytes = to_bytes(reply.into_body(), 65536).await.unwrap();
        assert_eq!(
            status,
            StatusCode::OK,
            "{}",
            String::from_utf8_lossy(&bytes)
        );
        let sent = sleeps.lock().unwrap()[0].clone();
        assert_eq!(sent["keep_memory"], false);
        // It starts from its disk without asking, because that is what the type says.
        let wake = json!({"target":ready.target});
        let reply = request(&app, "POST", "/hosted/v1/sandboxes/wake", MANAGEMENT, wake).await;
        let status = reply.status();
        let bytes = to_bytes(reply.into_body(), 65536).await.unwrap();
        assert_eq!(
            status,
            StatusCode::OK,
            "{}",
            String::from_utf8_lossy(&bytes)
        );
        let wake: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(wake["memory_restored"], false);
        assert_eq!(wake["boot"], 2);
        assert_eq!(wake["reason"], "memory_not_kept");
        assert_eq!(sent["on_wake"], command);
        assert_eq!(
            sent["policy"],
            json!({"enabled":true,"idle_seconds":600,"max_sleep_seconds":7200,
                "allow_background":true,"allow_connections":false})
        );
    }
    drop(app);
    server.abort();
}
