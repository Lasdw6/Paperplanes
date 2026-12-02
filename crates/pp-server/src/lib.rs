//! Axum implementation of the Paperplanes runtime API v0.

mod auth;
mod http_error;
mod runtime;

pub use auth::{InvalidToken, RuntimeToken};
pub use runtime::RuntimeError;

use axum::{
    Json, Router,
    extract::{
        FromRequestParts, Path, Query, State,
        rejection::{JsonRejection, QueryRejection},
    },
    http::{HeaderMap, StatusCode, header, request::Parts},
    middleware,
    routing::{get, post},
};
use http_error::HttpError;
use pp_api::{
    CreateSandbox, ErrorCode, ExecRequest, Health, HealthStatus, List, Node, ProfileInfo, Sandbox,
    SandboxState, Template,
};
use pp_profile::Profile;
use pp_store::Store;
use runtime::Runtime;
use serde::{Deserialize, de::DeserializeOwned};
use std::sync::Arc;
use tokio::sync::Mutex;
use uuid::Uuid;

#[derive(Clone)]
struct AppState(Arc<Mutex<Runtime>>);

impl AppState {
    async fn run<T: Send + 'static>(
        self,
        operation: impl FnOnce(&mut Runtime) -> Result<T, RuntimeError> + Send + 'static,
    ) -> Result<T, HttpError> {
        let mut runtime = self.0.lock_owned().await;
        let result = tokio::task::spawn_blocking(move || operation(&mut runtime))
            .await
            .map_err(HttpError::internal)?;
        result.map_err(Into::into)
    }
}

struct ApiPath<T>(T);

impl<S: Send + Sync, T: DeserializeOwned + Send> FromRequestParts<S> for ApiPath<T> {
    type Rejection = HttpError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        Path::from_request_parts(parts, state)
            .await
            .map(|Path(value)| Self(value))
            .map_err(|_| HttpError::bad_request("invalid resource ID"))
    }
}

pub fn health_router() -> Router {
    Router::new()
        .route("/healthz", get(health))
        .route("/v0/healthz", get(health))
        .method_not_allowed_fallback(method_not_allowed)
        .fallback(not_found)
}

pub fn runtime_router(
    store: Store,
    token: RuntimeToken,
    profiles: &[Profile],
) -> Result<Router, RuntimeError> {
    let state = AppState(Arc::new(Mutex::new(Runtime::new(store, profiles)?)));
    let api = Router::new()
        .route("/v0/sandboxes", post(create_sandbox).get(list_sandboxes))
        .route(
            "/v0/sandboxes/{sandbox_id}",
            get(get_sandbox).delete(delete_sandbox),
        )
        .route("/v0/sandboxes/{sandbox_id}/pause", post(pause_sandbox))
        .route("/v0/sandboxes/{sandbox_id}/resume", post(resume_sandbox))
        .route("/v0/sandboxes/{sandbox_id}/exec", post(exec))
        .route(
            "/v0/sandboxes/{sandbox_id}/files",
            get(read_file).put(write_file),
        )
        .route("/v0/templates", get(list_templates))
        .route("/v0/templates/{template_id}", get(get_template))
        .route("/v0/profiles", get(list_profiles))
        .route("/v0/profiles/{profile_id}", get(get_profile))
        .route("/v0/nodes", get(list_nodes))
        .route("/v0/nodes/{node_id}", get(get_node))
        .method_not_allowed_fallback(method_not_allowed)
        .route_layer(middleware::from_fn_with_state(token, auth::require_bearer))
        .with_state(state);
    Ok(health_router().merge(api))
}

async fn health() -> Json<Health> {
    Json(Health {
        status: HealthStatus::Ok,
    })
}

async fn not_found() -> HttpError {
    HttpError::not_found("route not found")
}

async fn method_not_allowed() -> HttpError {
    HttpError::new(
        StatusCode::METHOD_NOT_ALLOWED,
        ErrorCode::MethodNotAllowed,
        "method not allowed",
    )
}

async fn create_sandbox(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: Result<Json<CreateSandbox>, JsonRejection>,
) -> Result<(StatusCode, Json<Sandbox>), HttpError> {
    let Json(request) = request.map_err(|_| HttpError::bad_request("invalid create payload"))?;
    let key = idempotency_key(&headers)?;
    let sandbox = state
        .run(move |runtime| runtime.create(request, key.as_deref()))
        .await?;
    Ok((StatusCode::CREATED, Json(sandbox)))
}

fn idempotency_key(headers: &HeaderMap) -> Result<Option<String>, HttpError> {
    let mut keys = headers.get_all("idempotency-key").iter();
    let Some(key) = keys.next() else {
        return Ok(None);
    };
    let value = key.to_str().ok().filter(|value| {
        (1..=128).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_graphic())
    });
    if let Some(value) = value
        && keys.next().is_none()
    {
        return Ok(Some(value.to_owned()));
    }
    Err(HttpError::bad_request("invalid idempotency key"))
}

async fn list_sandboxes(State(state): State<AppState>) -> Result<Json<List<Sandbox>>, HttpError> {
    let items = state.run(|runtime| Ok(runtime.store.sandboxes()?)).await?;
    Ok(Json(List { items }))
}

async fn get_sandbox(
    State(state): State<AppState>,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<Json<Sandbox>, HttpError> {
    state.run(move |runtime| runtime.get(id)).await.map(Json)
}

async fn pause_sandbox(
    State(state): State<AppState>,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<Json<Sandbox>, HttpError> {
    state
        .run(move |runtime| runtime.set_state(id, SandboxState::Paused))
        .await
        .map(Json)
}

async fn resume_sandbox(
    State(state): State<AppState>,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<Json<Sandbox>, HttpError> {
    state
        .run(move |runtime| runtime.set_state(id, SandboxState::Running))
        .await
        .map(Json)
}

async fn delete_sandbox(
    State(state): State<AppState>,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<StatusCode, HttpError> {
    state.run(move |runtime| runtime.delete(id)).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn exec(
    State(state): State<AppState>,
    ApiPath(id): ApiPath<Uuid>,
    request: Result<Json<ExecRequest>, JsonRejection>,
) -> Result<(), HttpError> {
    let Json(request) = request.map_err(|_| HttpError::bad_request("invalid exec payload"))?;
    if request
        .argv
        .first()
        .is_none_or(|program| program.is_empty())
        || request.argv.iter().any(|arg| arg.contains('\0'))
        || request.timeout_ms == Some(0)
    {
        return Err(HttpError::bad_request("invalid argv or timeout_ms"));
    }
    guest_unavailable(state, id).await
}

#[derive(Deserialize)]
struct FileQuery {
    path: String,
}

async fn read_file(
    State(state): State<AppState>,
    ApiPath(id): ApiPath<Uuid>,
    query: Result<Query<FileQuery>, QueryRejection>,
) -> Result<(), HttpError> {
    check_file_path(query)?;
    guest_unavailable(state, id).await
}

async fn write_file(
    State(state): State<AppState>,
    ApiPath(id): ApiPath<Uuid>,
    query: Result<Query<FileQuery>, QueryRejection>,
    headers: HeaderMap,
) -> Result<(), HttpError> {
    check_file_path(query)?;
    if !headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case("application/octet-stream"))
    {
        return Err(HttpError::bad_request(
            "application/octet-stream is required",
        ));
    }
    guest_unavailable(state, id).await
}

fn check_file_path(query: Result<Query<FileQuery>, QueryRejection>) -> Result<(), HttpError> {
    let Query(query) = query.map_err(|_| HttpError::bad_request("file path is required"))?;
    if !query.path.starts_with('/') || query.path.contains('\0') {
        return Err(HttpError::bad_request(
            "file path must be an absolute guest path",
        ));
    }
    Ok(())
}

async fn guest_unavailable(state: AppState, id: Uuid) -> Result<(), HttpError> {
    state
        .run(move |runtime| runtime.check_guest_access(id))
        .await?;
    Err(HttpError::new(
        StatusCode::NOT_IMPLEMENTED,
        ErrorCode::NotImplemented,
        "guest operations are unavailable",
    ))
}

async fn list_templates(State(state): State<AppState>) -> Result<Json<List<Template>>, HttpError> {
    let items = state.run(|runtime| Ok(runtime.store.templates()?)).await?;
    Ok(Json(List { items }))
}

async fn get_template(
    State(state): State<AppState>,
    ApiPath(id): ApiPath<String>,
) -> Result<Json<Template>, HttpError> {
    state
        .run(move |runtime| Ok(runtime.store.template(&id)?))
        .await?
        .map(Json)
        .ok_or_else(|| HttpError::not_found("template not found"))
}

async fn list_profiles(
    State(state): State<AppState>,
) -> Result<Json<List<ProfileInfo>>, HttpError> {
    let items = state.run(|runtime| Ok(runtime.store.profiles()?)).await?;
    Ok(Json(List { items }))
}

async fn get_profile(
    State(state): State<AppState>,
    ApiPath(id): ApiPath<String>,
) -> Result<Json<ProfileInfo>, HttpError> {
    state
        .run(move |runtime| Ok(runtime.store.profile(&id)?))
        .await?
        .map(Json)
        .ok_or_else(|| HttpError::not_found("profile not found"))
}

async fn list_nodes(State(state): State<AppState>) -> Result<Json<List<Node>>, HttpError> {
    let items = state.run(|runtime| Ok(runtime.store.nodes()?)).await?;
    Ok(Json(List { items }))
}

async fn get_node(
    State(state): State<AppState>,
    ApiPath(id): ApiPath<String>,
) -> Result<Json<Node>, HttpError> {
    state
        .run(move |runtime| Ok(runtime.store.node(&id)?))
        .await?
        .map(Json)
        .ok_or_else(|| HttpError::not_found("node not found"))
}
