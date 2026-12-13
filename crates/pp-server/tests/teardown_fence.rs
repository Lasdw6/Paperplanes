use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode, header},
    response::Response,
};
use pp_api::{ErrorCode, ErrorEnvelope, TeardownFenceAcquire, TeardownFenceToken};
use pp_server::{RuntimeToken, runtime_router};
use pp_store::Store;
use serde_json::json;
use sha2::{Digest, Sha256};
use tower::ServiceExt;
use uuid::Uuid;

const ADMIN: &str = "admin-token";
const OPERATE: &str = "operate-token";

fn tokens() -> RuntimeToken {
    RuntimeToken::from_hash_file(
        &json!([
            {"sha256": format!("{:x}", Sha256::digest(ADMIN.as_bytes())), "scope": "admin"},
            {"sha256": format!("{:x}", Sha256::digest(OPERATE.as_bytes())), "scope": "operate"}
        ])
        .to_string(),
    )
    .unwrap()
}

fn app(store: Store) -> Router {
    runtime_router(store, tokens(), &pp_profile::built_in_profiles().unwrap()).unwrap()
}

async fn json_response(response: Response) -> (StatusCode, serde_json::Value) {
    let status = response.status();
    let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    let value = if body.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::from_slice(&body).unwrap()
    };
    (status, value)
}

async fn admin_json(
    app: &Router,
    method: Method,
    path: &str,
    body: impl serde::Serialize,
) -> (StatusCode, serde_json::Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header(header::AUTHORIZATION, format!("Bearer {ADMIN}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    json_response(response).await
}

#[tokio::test]
async fn create_is_rejected_while_teardown_fence_is_active() {
    let app = app(Store::in_memory("fence-create").unwrap());
    let (status, fence) = admin_json(
        &app,
        Method::POST,
        "/v0/admission/teardown-fence",
        TeardownFenceAcquire {
            operation_id: "fleet-op-1".into(),
            lease_ms: 120_000,
        },
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(fence["destroy_started"], false);
    let response = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v0/sandboxes")
                .header(header::AUTHORIZATION, format!("Bearer {OPERATE}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({"profile_id":"agent"}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let (status, body) = json_response(response).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let error: ErrorEnvelope = serde_json::from_value(body).unwrap();
    assert_eq!(error.error.code, ErrorCode::TeardownDraining);
}

#[tokio::test]
async fn released_teardown_fence_reopens_admission() {
    let app = app(Store::in_memory("fence-release").unwrap());
    let (_, fence) = admin_json(
        &app,
        Method::POST,
        "/v0/admission/teardown-fence",
        TeardownFenceAcquire {
            operation_id: "fleet-op-3".into(),
            lease_ms: 120_000,
        },
    )
    .await;
    let (status, _) = admin_json(
        &app,
        Method::DELETE,
        "/v0/admission/teardown-fence",
        TeardownFenceToken {
            fence_token: fence["fence_token"].as_str().unwrap().into(),
            lease_ms: 120_000,
        },
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let response = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v0/sandboxes")
                .header(header::AUTHORIZATION, format!("Bearer {OPERATE}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({"profile_id":"agent"}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
}

#[tokio::test]
async fn teardown_fence_survives_runtime_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runtime.sqlite3");
    let token = Uuid::new_v4().as_bytes().to_vec();
    {
        let mut store = Store::open(&path, "tenant").unwrap();
        let now_ms = store.wall_clock_ms().unwrap();
        store
            .acquire_teardown_fence("fleet-op-4", 120_000, now_ms, &token)
            .unwrap();
    }
    let store = Store::open(&path, "tenant").unwrap();
    assert!(
        store
            .teardown_fence_blocks_admission(store.wall_clock_ms().unwrap())
            .unwrap()
    );
}
