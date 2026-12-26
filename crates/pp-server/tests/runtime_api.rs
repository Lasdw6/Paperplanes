use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode, header, request::Builder},
    response::Response,
};
use pp_api::{
    CapacityDetails, CapacityScope, CreateAndExecResult, ErrorCode, ErrorEnvelope, Health,
    HealthStatus, InitialExec, List, Node, NodeState, ProfileInfo, Sandbox, SandboxState, Template,
};
use pp_server::{
    RuntimeToken, health_router, node_router, runtime_router, server_router,
    server_router_with_upgrade_gate,
};
use pp_store::{Store, StoreError};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::num::NonZeroU32;
use tower::ServiceExt;

const TOKEN: &str = "test-token";
const SANDBOXES: &str = "/v0/sandboxes";

fn app(store: Store) -> Router {
    runtime_router(
        store,
        RuntimeToken::new(TOKEN).unwrap(),
        &pp_profile::built_in_profiles().unwrap(),
    )
    .unwrap()
}

fn in_memory() -> Router {
    app(Store::in_memory("test").unwrap())
}

fn request(method: Method, path: &str) -> Builder {
    Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
}

async fn send(app: &Router, req: Builder, body: Body) -> Response {
    app.clone().oneshot(req.body(body).unwrap()).await.unwrap()
}

async fn call(app: &Router, method: Method, path: &str) -> Response {
    send(app, request(method, path), Body::empty()).await
}

async fn send_json(app: &Router, req: Builder, body: Value) -> Response {
    send(
        app,
        req.header(header::CONTENT_TYPE, "application/json"),
        Body::from(body.to_string()),
    )
    .await
}

async fn read<T: DeserializeOwned>(response: Response, status: StatusCode) -> T {
    assert_eq!(response.status(), status);
    let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    serde_json::from_slice(&body).unwrap()
}

async fn assert_error(response: Response, status: StatusCode, code: ErrorCode) {
    let error: ErrorEnvelope = read(response, status).await;
    assert_eq!(error.error.code, code);
}

#[tokio::test]
async fn live_upgrade_fence_allows_health_and_reopens_the_api_on_commit() {
    let directory = tempfile::tempdir().unwrap();
    let gate = directory.path().join(".paperplanes-upgrade");
    let app = server_router_with_upgrade_gate(
        Store::in_memory("test").unwrap(),
        RuntimeToken::new(TOKEN).unwrap(),
        &pp_profile::built_in_profiles().unwrap(),
        None,
        NonZeroU32::new(4).unwrap(),
        gate.clone(),
    )
    .unwrap();
    std::fs::write(&gate, "").unwrap();
    assert_eq!(
        call(&app, Method::GET, "/healthz").await.status(),
        StatusCode::OK
    );
    assert_error(
        call(&app, Method::POST, SANDBOXES).await,
        StatusCode::SERVICE_UNAVAILABLE,
        ErrorCode::TeardownDraining,
    )
    .await;
    std::fs::remove_file(gate).unwrap();
    assert_eq!(
        call(&app, Method::GET, SANDBOXES).await.status(),
        StatusCode::OK
    );
}

async fn create(app: &Router, key: Option<&str>, body: Value) -> Response {
    let mut req = request(Method::POST, SANDBOXES);
    if let Some(key) = key {
        req = req.header("Idempotency-Key", key);
    }
    send_json(app, req, body).await
}

#[tokio::test]
#[cfg(target_os = "linux")]
async fn failed_upgrade_recovery_exposes_only_the_read_only_catalog() {
    use std::os::unix::fs::MetadataExt;

    let directory = tempfile::tempdir().unwrap();
    let gate = directory.path().join(".paperplanes-upgrade");
    let degraded = directory.path().join(".paperplanes-upgrade-degraded");
    let database = directory.path().join("runtime.sqlite3");
    let seed = app(Store::open(&database, "test").unwrap());
    let created: Sandbox = read(
        create(&seed, None, json!({"profile_id": "agent"})).await,
        StatusCode::CREATED,
    )
    .await;
    drop(seed);

    std::fs::write(&degraded, "").unwrap();
    let path = directory.path().join("node.sock");
    let socket = tokio::net::UnixListener::bind(&path).unwrap();
    let uid = std::fs::metadata(&path).unwrap().uid();
    let node_server = tokio::spawn(async move {
        let router = pp_server::degraded_upgrade_node_router(RuntimeToken::new(TOKEN).unwrap());
        axum::serve(socket, router).await.unwrap();
    });
    let app = tokio::task::spawn_blocking(move || {
        let node = pp_server::NodeClient::new(path, uid, TOKEN.into()).unwrap();
        server_router_with_upgrade_gate(
            Store::open(&database, "test").unwrap(),
            RuntimeToken::new(TOKEN).unwrap(),
            &pp_profile::built_in_profiles().unwrap(),
            Some(node),
            NonZeroU32::new(4).unwrap(),
            gate,
        )
        .unwrap()
    })
    .await
    .unwrap();
    let health: Health = read(
        call(&app, Method::GET, "/healthz").await,
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await;
    assert_eq!(health.status, HealthStatus::UpgradeRecoveryDegraded);
    assert!(health.recovery.unwrap().degraded);
    let response = call(&app, Method::GET, SANDBOXES).await;
    assert_eq!(
        response.headers()["x-paperplanes-upgrade-recovery"],
        "degraded"
    );
    let catalog: List<Sandbox> = read(response, StatusCode::OK).await;
    assert_eq!(catalog.items[0].id, created.id);
    let item = format!("{SANDBOXES}/{}", created.id);
    assert_eq!(
        call(&app, Method::GET, &item).await.status(),
        StatusCode::OK
    );
    for (method, path) in [
        (Method::DELETE, item.clone()),
        (Method::POST, format!("{item}/exec")),
        (Method::GET, format!("{item}/metrics")),
        (Method::POST, SANDBOXES.into()),
    ] {
        assert_error(
            call(&app, method, &path).await,
            StatusCode::SERVICE_UNAVAILABLE,
            ErrorCode::TeardownDraining,
        )
        .await;
    }
    std::fs::remove_file(degraded).unwrap();
    assert_eq!(
        call(&app, Method::GET, "/healthz").await.status(),
        StatusCode::OK
    );
    node_server.abort();
}

#[tokio::test]
async fn backup_routes_require_admin_scope_and_report_when_disabled() {
    let digest = format!("{:x}", Sha256::digest(TOKEN.as_bytes()));
    let token =
        RuntimeToken::from_hash_file(&json!([{"sha256": digest, "scope": "operate"}]).to_string())
            .unwrap();
    let operate_app = runtime_router(
        Store::in_memory("scope-test").unwrap(),
        token,
        &pp_profile::built_in_profiles().unwrap(),
    )
    .unwrap();
    let snapshot = uuid::Uuid::new_v4();
    for (method, path) in [
        (Method::POST, format!("/v0/sandboxes/{snapshot}/snapshots")),
        (Method::GET, "/v0/snapshots".into()),
        (Method::GET, format!("/v0/snapshots/{snapshot}")),
        (Method::POST, format!("/v0/snapshots/{snapshot}/restore")),
    ] {
        assert_error(
            call(&operate_app, method, &path).await,
            StatusCode::FORBIDDEN,
            ErrorCode::Forbidden,
        )
        .await;
    }
    assert_error(
        call(&in_memory(), Method::GET, "/v0/snapshots").await,
        StatusCode::NOT_IMPLEMENTED,
        ErrorCode::NotImplemented,
    )
    .await;
}

#[tokio::test]
async fn create_rejects_invalid_catalog_vcpus_and_request_overrides_before_reserving() {
    let mut store = Store::in_memory("test").unwrap();
    let mut legacy = pp_profile::built_in_profiles().unwrap().remove(0);
    legacy.id = "legacy-odd".into();
    legacy.resources.vcpu = 3.try_into().unwrap();
    let mut oversized = legacy.clone();
    oversized.id = "legacy-oversized".into();
    oversized.start = pp_profile::StartMode::Cold;
    oversized.resources.vcpu = 33.try_into().unwrap();
    store
        .register_catalog(
            &[legacy, oversized],
            &Node {
                id: "local-fake".into(),
                state: NodeState::Ready,
                protocol_version: pp_api::NODE_PROTOCOL_VERSION.into(),
            },
        )
        .unwrap();
    let app = server_router(
        store,
        RuntimeToken::new(TOKEN).unwrap(),
        &pp_profile::built_in_profiles().unwrap(),
        None,
        NonZeroU32::MIN,
    )
    .unwrap();

    for profile in ["legacy-odd", "legacy-oversized"] {
        let response = create(&app, Some("retry"), json!({"profile_id": profile})).await;
        let body: ErrorEnvelope = read(response, StatusCode::BAD_REQUEST).await;
        assert_eq!(body.error.code, ErrorCode::BadRequest);
        assert_eq!(body.error.message, pp_profile::INVALID_VCPU_MESSAGE);
    }
    for count in [json!(0), json!(1), json!(1.5)] {
        let response = create(
            &app,
            Some("retry"),
            json!({"profile_id": "agent", "vcpu": count}),
        )
        .await;
        assert_error(response, StatusCode::BAD_REQUEST, ErrorCode::BadRequest).await;
    }
    let response = send_json(
        &app,
        request(Method::POST, "/v0/sandboxes/create-and-exec"),
        json!({"sandbox": {"profile_id": "agent", "vcpu": 3}, "exec": {"argv": ["true"]}}),
    )
    .await;
    assert_error(response, StatusCode::BAD_REQUEST, ErrorCode::BadRequest).await;
    let list: List<Sandbox> = read(call(&app, Method::GET, SANDBOXES).await, StatusCode::OK).await;
    assert!(list.items.is_empty());
    let response = create(
        &app,
        Some("retry"),
        json!({"profile_id": "agent", "future_field": true}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
}

#[tokio::test]
async fn concurrent_creates_enforce_the_profile_and_server_caps() {
    let dir = tempfile::tempdir().unwrap();
    let mut profiles = pp_profile::built_in_profiles().unwrap();
    let agent = profiles
        .iter_mut()
        .find(|profile| profile.id == "agent")
        .unwrap();
    agent.admission.max_per_node = NonZeroU32::MIN;
    // The bundled pool is larger than this cap. Let it follow the cap instead.
    if let pp_profile::StartMode::Warm { pool_size, .. } = &mut agent.start {
        *pool_size = None;
    }
    // Both contenders for the last slot need a supported launch mode.
    let mut alternate = profiles
        .iter()
        .find(|profile| profile.id == "ci")
        .unwrap()
        .clone();
    alternate.id = "ci-alternate".into();
    profiles.push(alternate);
    let app = server_router(
        Store::open(&dir.path().join("runtime.sqlite3"), "capacity").unwrap(),
        RuntimeToken::new(TOKEN).unwrap(),
        &profiles,
        None,
        NonZeroU32::new(2).unwrap(),
    )
    .unwrap();
    let mut attempts = tokio::task::JoinSet::new();
    let start = std::sync::Arc::new(tokio::sync::Barrier::new(100));
    for _ in 0..100 {
        let (app, start) = (app.clone(), start.clone());
        attempts.spawn(async move {
            start.wait().await;
            create(&app, None, json!({"profile_id": "agent"})).await
        });
    }
    let mut admitted = 0;
    while let Some(response) = attempts.join_next().await {
        let response = response.unwrap();
        if response.status() == StatusCode::CREATED {
            admitted += 1;
        } else {
            let error: ErrorEnvelope = read(response, StatusCode::CONFLICT).await;
            assert_eq!(error.error.code, ErrorCode::CapacityExceeded);
            assert_eq!(
                error.error.details,
                Some(CapacityDetails {
                    scope: CapacityScope::Profile,
                    limit: 1,
                    current: 1,
                    resource: None,
                })
            );
        }
    }
    assert_eq!(admitted, 1);
    let (ci, alternate) = tokio::join!(
        create(&app, None, json!({"profile_id": "ci"})),
        create(&app, None, json!({"profile_id": "ci-alternate"})),
    );
    let rejected = if ci.status() == StatusCode::CREATED {
        alternate
    } else {
        assert_eq!(alternate.status(), StatusCode::CREATED);
        ci
    };
    let error: ErrorEnvelope = read(rejected, StatusCode::CONFLICT).await;
    assert_eq!(error.error.code, ErrorCode::CapacityExceeded);
    assert_eq!(
        error.error.details,
        Some(CapacityDetails {
            scope: CapacityScope::Server,
            limit: 2,
            current: 2,
            resource: None,
        })
    );
    let listed: List<Sandbox> =
        read(call(&app, Method::GET, SANDBOXES).await, StatusCode::OK).await;
    assert_eq!(listed.items.len(), 2);
}

#[tokio::test]
async fn parallel_creates_for_one_key_share_one_reservation_at_capacity() {
    let dir = tempfile::tempdir().unwrap();
    let app = server_router(
        Store::open(&dir.path().join("runtime.sqlite3"), "parallel-key").unwrap(),
        RuntimeToken::new(TOKEN).unwrap(),
        &pp_profile::built_in_profiles().unwrap(),
        None,
        NonZeroU32::MIN,
    )
    .unwrap();
    let mut attempts = tokio::task::JoinSet::new();
    let start = std::sync::Arc::new(tokio::sync::Barrier::new(32));
    let body = json!({"profile_id": "agent", "labels": {"purpose": "parallel"}});
    for _ in 0..32 {
        let (app, start, body) = (app.clone(), start.clone(), body.clone());
        attempts.spawn(async move {
            start.wait().await;
            read::<Sandbox>(
                create(&app, Some("shared"), body).await,
                StatusCode::CREATED,
            )
            .await
        });
    }
    let original = attempts.join_next().await.unwrap().unwrap();
    while let Some(replay) = attempts.join_next().await {
        assert_eq!(replay.unwrap(), original);
    }
    let listed: List<Sandbox> =
        read(call(&app, Method::GET, SANDBOXES).await, StatusCode::OK).await;
    assert_eq!(listed.items, [original]);
    assert_error(
        create(&app, Some("shared"), json!({"profile_id": "agent"})).await,
        StatusCode::CONFLICT,
        ErrorCode::Conflict,
    )
    .await;
    assert_error(
        create(&app, Some("different"), body).await,
        StatusCode::CONFLICT,
        ErrorCode::CapacityExceeded,
    )
    .await;
}

#[tokio::test]
async fn create_and_exec_validates_before_admission_and_replays_only_the_sandbox() {
    let app = in_memory();
    let req = || {
        request(Method::POST, "/v0/sandboxes/create-and-exec").header("Idempotency-Key", "combined")
    };
    let invalid = json!({"sandbox": {"profile_id": "agent"}, "exec": {"argv": []}});
    assert_error(
        send_json(&app, req(), invalid).await,
        StatusCode::BAD_REQUEST,
        ErrorCode::BadRequest,
    )
    .await;
    let listed: List<Sandbox> =
        read(call(&app, Method::GET, SANDBOXES).await, StatusCode::OK).await;
    assert!(listed.items.is_empty());

    let body = json!({"sandbox": {"profile_id": "agent"}, "exec": {"argv": ["node", "-v"]}});
    let response = send_json(&app, req(), body.clone()).await;
    assert!(
        response.headers()["server-timing"]
            .to_str()
            .unwrap()
            .starts_with("runtime;dur=")
    );
    let header = response.headers()["x-paperplanes-sandbox-id"]
        .to_str()
        .unwrap()
        .to_owned();
    let original: CreateAndExecResult = read(response, StatusCode::CREATED).await;
    assert_eq!(header, original.sandbox.id.to_string());
    assert!(
        matches!(original.exec, InitialExec::Failed { error } if error.code == ErrorCode::NotImplemented)
    );
    let replay: CreateAndExecResult =
        read(send_json(&app, req(), body).await, StatusCode::CREATED).await;
    assert_eq!(replay.sandbox, original.sandbox);
    assert!(matches!(replay.exec, InitialExec::Replay));
}

#[tokio::test]
async fn create_and_exec_shares_create_capacity_and_preserves_the_created_sandbox() {
    let app = pp_server::server_router(
        Store::in_memory("combined-capacity").unwrap(),
        RuntimeToken::new(TOKEN).unwrap(),
        &pp_profile::built_in_profiles().unwrap(),
        None,
        NonZeroU32::MIN,
    )
    .unwrap();
    let body = json!({"sandbox": {"profile_id": "agent"}, "exec": {"argv": ["node", "-v"]}});
    let combined = || request(Method::POST, "/v0/sandboxes/create-and-exec");
    let original: CreateAndExecResult = read(
        send_json(&app, combined(), body.clone()).await,
        StatusCode::CREATED,
    )
    .await;
    assert!(matches!(original.exec, InitialExec::Failed { .. }));
    assert_error(
        create(&app, None, json!({"profile_id": "agent"})).await,
        StatusCode::CONFLICT,
        ErrorCode::CapacityExceeded,
    )
    .await;
    assert_error(
        send_json(&app, combined(), body).await,
        StatusCode::CONFLICT,
        ErrorCode::CapacityExceeded,
    )
    .await;
    let listed: List<Sandbox> =
        read(call(&app, Method::GET, SANDBOXES).await, StatusCode::OK).await;
    assert_eq!(listed.items, [original.sandbox]);
}

#[tokio::test]
async fn scoped_token_hashes_and_node_protocol_version_are_enforced() {
    let config: Vec<_> = ["read", "operate", "admin"]
        .into_iter()
        .map(|scope| json!({"scope": scope, "sha256": format!("{:x}", Sha256::digest(scope))}))
        .collect();
    let app = runtime_router(
        Store::in_memory("scopes").unwrap(),
        RuntimeToken::from_hash_file(&json!(config).to_string()).unwrap(),
        &pp_profile::built_in_profiles().unwrap(),
    )
    .unwrap();
    let bearer = |method: Method, path: &str, scope: &str| {
        Request::builder()
            .method(method)
            .uri(path)
            .header(header::AUTHORIZATION, format!("Bearer {scope}"))
    };
    assert_eq!(
        send(&app, bearer(Method::GET, SANDBOXES, "read"), Body::empty())
            .await
            .status(),
        StatusCode::OK
    );
    assert_error(
        send_json(
            &app,
            bearer(Method::POST, SANDBOXES, "read"),
            json!({"profile_id":"agent"}),
        )
        .await,
        StatusCode::FORBIDDEN,
        ErrorCode::Forbidden,
    )
    .await;
    assert_error(
        send_json(
            &app,
            bearer(Method::POST, "/v0/sandboxes/create-and-exec", "read"),
            json!({"sandbox": {"profile_id":"agent"}, "exec": {"argv": ["node", "-v"]}}),
        )
        .await,
        StatusCode::FORBIDDEN,
        ErrorCode::Forbidden,
    )
    .await;
    let sandbox: Sandbox = read(
        send_json(
            &app,
            bearer(Method::POST, SANDBOXES, "operate"),
            json!({"profile_id":"agent"}),
        )
        .await,
        StatusCode::CREATED,
    )
    .await;
    let path = format!("{SANDBOXES}/{}", sandbox.id);
    assert_error(
        send(
            &app,
            bearer(Method::DELETE, &path, "operate"),
            Body::empty(),
        )
        .await,
        StatusCode::FORBIDDEN,
        ErrorCode::Forbidden,
    )
    .await;
    assert_eq!(
        send(&app, bearer(Method::DELETE, &path, "admin"), Body::empty())
            .await
            .status(),
        StatusCode::NO_CONTENT
    );

    let node = node_router(
        pp_vmm::FakeVmm::default(),
        RuntimeToken::new(TOKEN).unwrap(),
    );
    for (version, status) in [
        ("v1", StatusCode::CONFLICT),
        (pp_api::NODE_PROTOCOL_VERSION, StatusCode::OK),
    ] {
        let response = send_json(
            &node,
            request(Method::POST, "/node"),
            json!({"node_protocol_version": version, "message": {"operation": "describe"}}),
        )
        .await;
        assert_eq!(response.status(), status);
    }
}

#[tokio::test]
async fn serves_health_and_requires_bearer_auth_for_inventory() {
    for router in [health_router(), in_memory()] {
        for path in ["/healthz", "/v0/healthz"] {
            let result: Health = read(
                send(&router, Request::builder().uri(path), Body::empty()).await,
                StatusCode::OK,
            )
            .await;
            assert_eq!(result.status, HealthStatus::Ok);
        }
    }

    let app = in_memory();
    for auth in [None, Some("Bearer wrong"), Some("Basic test-token")] {
        let mut req = Request::builder().uri(SANDBOXES);
        if let Some(auth) = auth {
            req = req.header(header::AUTHORIZATION, auth);
        }
        let response = send(&app, req, Body::empty()).await;
        assert_eq!(response.headers()[header::WWW_AUTHENTICATE], "Bearer");
        assert_error(response, StatusCode::UNAUTHORIZED, ErrorCode::Unauthorized).await;
    }

    assert_error(
        call(&app, Method::GET, "/v0/missing").await,
        StatusCode::NOT_FOUND,
        ErrorCode::NotFound,
    )
    .await;
    let wrong_method = call(&app, Method::PUT, SANDBOXES).await;
    assert!(
        wrong_method.headers()[header::ALLOW]
            .to_str()
            .unwrap()
            .contains("POST")
    );
    assert_error(
        wrong_method,
        StatusCode::METHOD_NOT_ALLOWED,
        ErrorCode::MethodNotAllowed,
    )
    .await;
}

#[tokio::test]
async fn sandbox_lifecycle_and_create_replay() {
    let app = in_memory();
    let original = json!({"profile_id":"agent","labels":{"purpose":"test"}});
    let created: Sandbox = read(
        create(&app, Some("once"), original.clone()).await,
        StatusCode::CREATED,
    )
    .await;
    assert_eq!(created.state, SandboxState::Running);

    let path = format!("{SANDBOXES}/{}", created.id);
    let fetched: Sandbox = read(call(&app, Method::GET, &path).await, StatusCode::OK).await;
    assert_eq!(fetched, created);
    let listed: List<Sandbox> =
        read(call(&app, Method::GET, SANDBOXES).await, StatusCode::OK).await;
    assert_eq!(listed.items, std::slice::from_ref(&created));

    for _ in 0..2 {
        let paused: Sandbox = read(
            call(&app, Method::POST, &format!("{path}/pause")).await,
            StatusCode::OK,
        )
        .await;
        assert_eq!(paused.state, SandboxState::Paused);
    }
    let replay: Sandbox = read(
        create(&app, Some("once"), original.clone()).await,
        StatusCode::CREATED,
    )
    .await;
    assert_eq!(replay, created);

    let resumed: Sandbox = read(
        call(&app, Method::POST, &format!("{path}/resume")).await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(resumed, created);

    for _ in 0..2 {
        assert_eq!(
            call(&app, Method::DELETE, &path).await.status(),
            StatusCode::NO_CONTENT
        );
    }
    assert_error(
        call(&app, Method::GET, &path).await,
        StatusCode::NOT_FOUND,
        ErrorCode::NotFound,
    )
    .await;
    let listed: List<Sandbox> =
        read(call(&app, Method::GET, SANDBOXES).await, StatusCode::OK).await;
    assert!(listed.items.is_empty());

    let replay: Sandbox = read(
        create(&app, Some("once"), original).await,
        StatusCode::CREATED,
    )
    .await;
    assert_eq!(replay, created);
    assert_error(
        create(&app, Some("once"), json!({"profile_id":"ci"})).await,
        StatusCode::CONFLICT,
        ErrorCode::Conflict,
    )
    .await;
}

#[tokio::test]
async fn concurrent_retries_and_restarts_preserve_lifecycle() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runtime.sqlite3");
    let router = app(Store::open(&path, "test").unwrap());
    assert!(matches!(
        Store::open(&path, "test"),
        Err(StoreError::Locked(_))
    ));
    let body = json!({"profile_id":"ci"});
    let (first, second) = tokio::join!(
        create(&router, Some("retry"), body.clone()),
        create(&router, Some("retry"), body.clone()),
    );
    let created: Sandbox = read(first, StatusCode::CREATED).await;
    let replay: Sandbox = read(second, StatusCode::CREATED).await;
    assert_eq!(replay, created);

    let endpoint = format!("{SANDBOXES}/{}", created.id);
    let response = call(&router, Method::POST, &format!("{endpoint}/pause")).await;
    assert_eq!(response.status(), StatusCode::OK);
    drop(router);

    let reopened = app(Store::open(&path, "test").unwrap());
    let current: Sandbox = read(
        call(&reopened, Method::GET, &endpoint).await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(current.state, SandboxState::Paused);
    let replay: Sandbox = read(
        create(&reopened, Some("retry"), body).await,
        StatusCode::CREATED,
    )
    .await;
    assert_eq!(replay, created);
    let resumed: Sandbox = read(
        call(&reopened, Method::POST, &format!("{endpoint}/resume")).await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(resumed, created);
    assert_eq!(
        call(&reopened, Method::DELETE, &endpoint).await.status(),
        StatusCode::NO_CONTENT
    );
    drop(reopened);

    let other_account = app(Store::open(&path, "other").unwrap());
    assert_error(
        call(&other_account, Method::GET, &endpoint).await,
        StatusCode::NOT_FOUND,
        ErrorCode::NotFound,
    )
    .await;
    let other: Sandbox = read(
        create(&other_account, Some("retry"), json!({"profile_id":"agent"})).await,
        StatusCode::CREATED,
    )
    .await;
    assert_ne!(other.id, created.id);
}

#[tokio::test]
async fn catalog_routes_and_guest_placeholders_match_the_contract() {
    let app = in_memory();
    let templates: List<Template> = read(
        call(&app, Method::GET, "/v0/templates").await,
        StatusCode::OK,
    )
    .await;
    let profiles: List<ProfileInfo> = read(
        call(&app, Method::GET, "/v0/profiles").await,
        StatusCode::OK,
    )
    .await;
    let nodes: List<Node> = read(call(&app, Method::GET, "/v0/nodes").await, StatusCode::OK).await;
    assert_eq!(templates.items.len(), 4);
    assert_eq!(profiles.items.len(), 4);
    assert_eq!(nodes.items.len(), 1);
    for (collection, id) in [
        ("templates", templates.items[0].id.as_str()),
        ("profiles", profiles.items[0].id.as_str()),
        ("nodes", nodes.items[0].id.as_str()),
    ] {
        let item: Value = read(
            call(&app, Method::GET, &format!("/v0/{collection}/{id}")).await,
            StatusCode::OK,
        )
        .await;
        assert_eq!(item["id"], id);
        assert_error(
            call(&app, Method::GET, &format!("/v0/{collection}/missing")).await,
            StatusCode::NOT_FOUND,
            ErrorCode::NotFound,
        )
        .await;
    }

    let created: Sandbox = read(
        create(&app, None, json!({"profile_id":"agent"})).await,
        StatusCode::CREATED,
    )
    .await;
    let path = format!("{SANDBOXES}/{}", created.id);
    let exec = send_json(
        &app,
        request(Method::POST, &format!("{path}/exec")),
        json!({"argv":["true"]}),
    )
    .await;
    let files = format!("{path}/files?path=%2Ftmp%2Fexample");
    let write = send(
        &app,
        request(Method::PUT, &files).header(header::CONTENT_TYPE, "application/octet-stream"),
        Body::from("bytes"),
    )
    .await;
    for response in [exec, write, call(&app, Method::GET, &files).await] {
        assert_error(
            response,
            StatusCode::NOT_IMPLEMENTED,
            ErrorCode::NotImplemented,
        )
        .await;
    }

    assert_error(
        create(
            &app,
            None,
            json!({"profile_id":"agent","labels":{"ppr.ignore":"true"}}),
        )
        .await,
        StatusCode::BAD_REQUEST,
        ErrorCode::BadRequest,
    )
    .await;
}

#[tokio::test]
async fn invalid_inputs_use_the_error_envelope() {
    let app = in_memory();
    let malformed = send(
        &app,
        request(Method::POST, SANDBOXES).header(header::CONTENT_TYPE, "application/json"),
        Body::from("{"),
    )
    .await;
    let key = create(&app, Some("not valid"), json!({"profile_id":"agent"})).await;
    let bad_id = call(&app, Method::GET, &format!("{SANDBOXES}/invalid")).await;
    for response in [malformed, key, bad_id] {
        assert_error(response, StatusCode::BAD_REQUEST, ErrorCode::BadRequest).await;
    }
}
