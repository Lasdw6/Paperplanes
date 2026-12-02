use crate::RuntimeToken;
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode},
    routing::post,
};
use pp_api::NODE_PROTOCOL_VERSION;
use pp_guest::{Reply as GuestReply, Request as GuestRequest};
use pp_profile::{Profile, StartMode};
use pp_vmm::{Capabilities, MachineConfig, Snapshot, Vmm, VmmError};
use serde::{Deserialize, Serialize};
use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};
use uuid::Uuid;

pub(crate) const REMOTE_NODE: &str = "local-firecracker";

#[derive(Deserialize, Serialize)]
struct Envelope<T> {
    node_protocol_version: String,
    message: T,
}

impl<T> Envelope<T> {
    fn new(message: T) -> Self {
        Self {
            node_protocol_version: NODE_PROTOCOL_VERSION.into(),
            message,
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub(crate) enum NodeRequest {
    Describe,
    Create { id: Uuid, profile: Box<Profile> },
    SetPaused { id: Uuid, paused: bool },
    Delete { id: Uuid },
    Guest { id: Uuid, request: GuestRequest },
    Snapshot { id: Uuid },
    Restore { id: Uuid, snapshot: Snapshot },
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "result", content = "value", rename_all = "snake_case")]
pub(crate) enum NodeReply {
    Ok,
    Capabilities(Capabilities),
    Guest(GuestReply),
    Snapshot(Snapshot),
    Error(String),
}

pub struct NodeClient {
    endpoint: String,
    token: String,
    agent: ureq::Agent,
}

impl NodeClient {
    pub fn new(address: SocketAddr, token: String) -> Result<Self, VmmError> {
        if !address.ip().is_loopback() {
            return Err(VmmError::Driver(
                "node protocol requires a loopback address".into(),
            ));
        }
        let token = token.trim_end_matches(['\r', '\n']).to_owned();
        RuntimeToken::new(&token).map_err(driver_error)?;
        let agent = ureq::Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .timeout_connect(Some(Duration::from_secs(3)))
            .timeout_global(Some(Duration::from_secs(360)))
            .build()
            .new_agent();
        Ok(Self {
            endpoint: format!("http://{address}/node"),
            token,
            agent,
        })
    }

    pub(crate) fn call(&self, request: NodeRequest) -> Result<NodeReply, VmmError> {
        let reply: Envelope<NodeReply> = self
            .agent
            .post(&self.endpoint)
            .header("authorization", format!("Bearer {}", self.token))
            .send_json(Envelope::new(request))
            .map_err(driver_error)?
            .body_mut()
            .with_config()
            .limit(pp_guest::MAX_FRAME as u64 + 4096)
            .read_json()
            .map_err(driver_error)?;
        if reply.node_protocol_version != NODE_PROTOCOL_VERSION {
            return Err(VmmError::Driver("node protocol version mismatch".into()));
        }
        match reply.message {
            NodeReply::Error(message) => Err(VmmError::Driver(message)),
            reply => Ok(reply),
        }
    }
}

#[derive(Clone)]
struct NodeState {
    vmm: Arc<Mutex<Box<dyn Vmm>>>,
    auth: RuntimeToken,
}

pub fn node_router(vmm: impl Vmm + 'static, auth: RuntimeToken) -> Router {
    crate::health_router().merge(
        Router::new()
            .route("/node", post(handle_node))
            .layer(DefaultBodyLimit::max(pp_guest::MAX_FRAME + 4096))
            .with_state(NodeState {
                vmm: Arc::new(Mutex::new(Box::new(vmm))),
                auth,
            }),
    )
}

async fn handle_node(
    State(state): State<NodeState>,
    headers: HeaderMap,
    request: Result<Json<Envelope<NodeRequest>>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<Envelope<NodeReply>>, StatusCode> {
    if !state.auth.permits_admin(&headers) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let Json(request) = request.map_err(|_| StatusCode::BAD_REQUEST)?;
    if request.node_protocol_version != NODE_PROTOCOL_VERSION {
        return Err(StatusCode::CONFLICT);
    }
    let reply = tokio::task::spawn_blocking(move || {
        let mut vmm = state
            .vmm
            .lock()
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let result = match &request.message {
            NodeRequest::Create { profile, .. } if !matches!(profile.start, StartMode::Cold) => {
                Err(VmmError::Driver("this node supports cold starts".into()))
            }
            _ => apply(vmm.as_mut(), request.message),
        };
        Ok::<_, StatusCode>(match result {
            Ok(reply) => reply,
            Err(error) => NodeReply::Error(error.to_string()),
        })
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)??;
    Ok(Json(Envelope::new(reply)))
}

pub(crate) fn apply(vmm: &mut dyn Vmm, request: NodeRequest) -> Result<NodeReply, VmmError> {
    match request {
        NodeRequest::Describe => return Ok(NodeReply::Capabilities(vmm.capabilities())),
        NodeRequest::Create { id, profile } => {
            profile.validate().map_err(driver_error)?;
            let image = vmm.prepare_image(&profile.guest)?;
            vmm.create(
                id,
                &MachineConfig {
                    image,
                    resources: profile.resources,
                    egress: profile.egress,
                    readiness: profile.readiness,
                },
            )?;
            if let Err(error) = vmm.start(id) {
                if let Err(cleanup) = remove(vmm, id) {
                    return Err(VmmError::Driver(format!(
                        "{error}; cleanup failed: {cleanup}"
                    )));
                }
                return Err(error);
            }
        }
        NodeRequest::SetPaused { id, paused: true } => vmm.pause(id)?,
        NodeRequest::SetPaused { id, paused: false } => vmm.resume(id)?,
        NodeRequest::Delete { id } => remove(vmm, id)?,
        NodeRequest::Guest { id, request } => return Ok(NodeReply::Guest(vmm.guest(id, request)?)),
        NodeRequest::Snapshot { id } => return Ok(NodeReply::Snapshot(vmm.snapshot(id)?)),
        NodeRequest::Restore { id, snapshot } => vmm.restore(id, &snapshot)?,
    }
    Ok(NodeReply::Ok)
}

fn remove(vmm: &mut dyn Vmm, id: Uuid) -> Result<(), VmmError> {
    match vmm.stop(id) {
        Ok(()) | Err(VmmError::NotFound(_)) => {}
        Err(error) => return Err(error),
    }
    match vmm.destroy(id) {
        Ok(()) | Err(VmmError::NotFound(_)) => Ok(()),
        Err(error) => Err(error),
    }
}

fn driver_error(error: impl std::fmt::Display) -> VmmError {
    VmmError::Driver(error.to_string())
}
