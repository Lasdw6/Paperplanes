use crate::{
    RuntimeToken,
    backup::{self, BackupService, RESTORE_WINDOW},
    guest_slots::{GuestClass, GuestSlots},
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode},
    routing::post,
};
use pp_api::{
    BackupError, BackupHealth, NODE_PROTOCOL_VERSION, RecoveryCheck, WarmPoolStatus,
    hosted::ImageCheck,
};
use pp_guest::{Reply as GuestReply, Request as GuestRequest};
use pp_profile::{Profile, StartMode};
use pp_vmm::{
    Capabilities, CreateCheck, CreatePhase, ExecPhase, LeaseStatus, MachineConfig, NodeDiagnostics,
    Snapshot, VmLease, Vmm, VmmError, create_clock_us, record_exec_phase,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    num::NonZeroUsize,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{RwLock, Semaphore, watch};
use uuid::Uuid;

mod retirement;
#[cfg(target_os = "linux")]
mod transport;
mod type_internet;

pub(crate) const REMOTE_NODE: &str = "local-firecracker";
pub(crate) const NODE_REQUEST_TIMEOUT: Duration = Duration::from_secs(360);
// A hosted create or restore waits up to half of this for the first check of its image.
const IMAGE_CHECK_WAIT: Duration = Duration::from_secs(10);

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

fn keeps_memory() -> bool {
    true
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub(crate) enum NodeRequest {
    Describe,
    PlacementBoot,
    Inventory,
    RetirementCensus,
    /// The same inventory, and refuse new work from then on if it is empty.
    /// Not after `expires_at_us`, when the server may have been opened again.
    RetirementLock {
        expires_at_us: u64,
    },
    RetirementUnlock,
    Diagnostics,
    VerifyTypeApproval {
        approval: serde_json::Value,
    },
    CheckTypeProfile {
        profile: Box<Profile>,
        check_internet: bool,
    },
    AdmissionCapacity {
        profile: Box<Profile>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        include_image: bool,
    },
    ImageCheck {
        profile: Box<Profile>,
    },
    Create {
        id: Uuid,
        profile: Box<Profile>,
        expires_at_us: u64,
    },
    HostedCreate {
        id: Uuid,
        profile: Box<Profile>,
        expires_at_us: u64,
        lease_seconds: u32,
        maximum_lease_seconds: u32,
    },
    RestoreDisk {
        id: Uuid,
        snapshot: Uuid,
        #[serde(default)]
        hosted: Option<backup::HostedSource>,
        #[serde(default)]
        lease: Option<(u32, u32)>,
        profile: Box<Profile>,
        register_by_us: u64,
        expires_at_us: u64,
    },
    StartPlacement {
        id: Uuid,
        /// Another one each time that the order is sent.
        order: Uuid,
        source: PlacementSource,
        lease: pp_vmm::PlacementLease,
        profile: Box<Profile>,
        register_by_us: u64,
        expires_at_us: u64,
    },
    SettlePlacement {
        id: Uuid,
        generation: u64,
    },
    /// Stops this start, but no other one of the sandbox. If it is not here yet, it is
    /// refused when it arrives, which it can until `register_by_us`.
    WithdrawStart {
        id: Uuid,
        order: Uuid,
        register_by_us: u64,
    },
    /// Not after `deadline_us`, when the server has given up on the answer and may have
    /// asked again.
    SupersedePlacement {
        id: Uuid,
        generation: u64,
        deadline_us: u64,
        /// The node saves it with its fence, so that the release can be settled after a
        /// lost answer.
        release: Option<pp_vmm::Release>,
    },
    PlacementGivenUp {
        id: Uuid,
        generation: u64,
    },
    KeepSleepingPlacement {
        id: Uuid,
        kept: pp_vmm::KeptPlacement,
    },
    PlacementFinalSnapshot {
        id: Uuid,
        generation: u64,
        deadline_us: u64,
    },
    DeletePlacement {
        id: Uuid,
        generation: u64,
    },
    Backup {
        request: backup::Request,
    },
    SetPaused {
        id: Uuid,
        paused: bool,
    },
    SleepSupported,
    BeginIdleSleep,
    IdleSleep {
        id: Uuid,
        policy: pp_profile::SleepPolicy,
        attempt: pp_vmm::IdleSleepAttempt,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        on_wake: Option<pp_profile::OnWake>,
        #[serde(default = "keeps_memory", skip_serializing_if = "Clone::clone")]
        keep_memory: bool,
    },
    CancelIdleSleep {
        id: Uuid,
        attempt: u64,
        #[serde(default)]
        wait: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        deleting: bool,
    },
    Sleep {
        id: Uuid,
        policy: pp_profile::SleepPolicy,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        on_wake: Option<pp_profile::OnWake>,
        #[serde(default = "keeps_memory", skip_serializing_if = "Clone::clone")]
        keep_memory: bool,
    },
    Wake {
        id: Uuid,
        allow_memory_loss: bool,
        #[serde(default)]
        management: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        generation: Option<u64>,
    },
    Power {
        id: Uuid,
    },
    Activity {
        id: Uuid,
    },
    Delete {
        id: Uuid,
    },
    SetHostedLease {
        id: Uuid,
        lease: VmLease,
    },
    HostedLeaseStatus {
        id: Uuid,
    },
    ConfirmHostedDiskMissing {
        id: Uuid,
    },
    Retire {
        id: Uuid,
    },
    ReleaseHostedDisk {
        id: Uuid,
        captured: bool,
        #[serde(default)]
        probe_only: bool,
    },
    Snapshot {
        id: Uuid,
    },
    Restore {
        id: Uuid,
        snapshot: Snapshot,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
enum GuestNodeRequest {
    GuestLimit {
        id: Uuid,
    },
    Guest {
        id: Uuid,
        request: GuestRequest,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        queue_deadline_us: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        generation: Option<u64>,
    },
}

#[derive(Deserialize)]
#[serde(untagged)]
enum NodeMessage {
    Guest(GuestNodeRequest),
    Lifecycle(NodeRequest),
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum PlacementSource {
    Snapshot {
        id: Uuid,
        generation: std::num::NonZeroU64,
        hosted: Box<backup::HostedSource>,
    },
    RetainedDisk,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "result", content = "value", rename_all = "snake_case")]
pub(crate) enum NodeReply {
    Ok,
    HostedReady {
        ready_at_ms: u64,
    },
    /// The sandbox of a start without an answer runs, and this boot started it.
    PlacementRuns {
        ready_at_ms: u64,
        boot_id: Uuid,
    },
    LeaseUpdated(bool),
    LeaseStatus(LeaseStatus),
    HostedDiskMissing(bool),
    Capabilities(Capabilities),
    PlacementBoot(Option<Uuid>),
    SleepSupported(bool),
    Woke(bool),
    Power(pp_api::power::SandboxPower),
    Activity(pp_api::power::SandboxActivity),
    SleepUnavailable,
    SleepTooSlow {
        mib: u64,
    },
    SleepBusy,
    PlacementAwake,
    SleepStorageBusy,
    /// The same order can come again.
    PlacementWaits {
        reason: String,
    },
    RoomBusy,
    IdleSleepRefused(pp_api::power::IdleSleepRefusal),
    WakeMemoryLossRequired,
    // From a node that has not restarted since the update.
    ColdWakeExhausted,
    DiskStartResting {
        left_ms: u64,
    },
    BootConfirmationRequired,
    SleepCheckpointIncompatible,
    SleepReturn(pp_vmm::ReturnFailure),
    Inventory {
        machines: Vec<Uuid>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        sleeping: BTreeMap<Uuid, pp_api::power::SleepState>,
        /// Those of `sleeping` that count only in the backup storage and are not on their
        /// way back.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        away: BTreeMap<Uuid, pp_vmm::AwayStage>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wake_reserve_slots: Option<u32>,
        untracked_jails: Vec<Uuid>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        sandbox_record_issues: Vec<pp_api::SandboxRecordIssue>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        unused_pool_vms: Vec<Uuid>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        reattached_paused: Vec<Uuid>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        warm_pools: BTreeMap<String, RecoveryCheck<WarmPoolStatus>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        backup: Option<(backup::Policy, BackupHealth)>,
    },
    RetirementCensus {
        boot_id: Uuid,
        instance: Uuid,
        backups: bool,
        blockers: pp_api::elastic::Blockers,
    },
    Diagnostics(NodeDiagnostics),
    AdmissionCapacity(Option<pp_api::hosted::AdmissionCapacity>),
    AdmissionCapacityWithImage {
        report: pp_api::hosted::AdmissionCapacity,
        image: ImageCheck,
    },
    ImageCheck(ImageCheck),
    TypeProfileCheck(Option<TypeProfileRejection>),
    TypeApprovalVerified(bool),
    RestoreDiskSizeMismatch,
    PlacementStopped {
        retained: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    PlacementNewerSnapshot {
        snapshot_id: Uuid,
    },
    PlacementUnreadableSnapshot {
        snapshot_id: Uuid,
    },
    PlacementRetired {
        stopped_current: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        release: Option<pp_vmm::Release>,
    },
    PlacementKept {
        asleep: bool,
    },
    PlacementGivenUp(Option<pp_vmm::GivenUp>),
    PlacementFinalSnapshot(pp_api::placement::FinalSnapshot),
    Guest(GuestReply),
    GuestLimit(NonZeroUsize),
    Snapshot(Snapshot),
    Backup(backup::Reply),
    Error(String),
    GuestUnavailable,
    GuestBusy,
    GuestQueueFull,
    GuestQueueTimeout,
    VmMissing(Uuid),
    ImageNotInstalled,
    ImageUnchecked,
    ImageUnusable,
    RestoreNotStarted,
    RegistrationExpired,
    HostCapacity {
        limit: u32,
        current: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resource: Option<String>,
    },
}

/// Owns the connection pool for one runtime's fixed node endpoint and credential.
pub struct NodeClient {
    endpoint: String,
    token: String,
    agent: ureq::Agent,
    #[cfg(test)]
    first_create_window: std::sync::Mutex<Option<Duration>>,
    #[cfg(target_os = "linux")]
    guest_socket: Option<(std::path::PathBuf, u32)>,
}

impl NodeClient {
    #[cfg(target_os = "linux")]
    pub fn new(path: std::path::PathBuf, uid: u32, token: String) -> Result<Self, VmmError> {
        let agent = ureq::Agent::with_parts(
            node_config(),
            transport::UnixConnector {
                path: path.clone(),
                uid,
            },
            ureq::unversioned::resolver::DefaultResolver::default(),
        );
        let mut client = Self::with_agent("http://127.0.0.1/node".into(), token, agent)?;
        client.guest_socket = Some((path, uid));
        Ok(client)
    }

    /// TCP is available for non-Linux development only.
    #[cfg(not(target_os = "linux"))]
    pub fn new_dev(address: std::net::SocketAddr, token: String) -> Result<Self, VmmError> {
        if !address.ip().is_loopback() {
            return Err(VmmError::Driver(
                "development node protocol requires a loopback address".into(),
            ));
        }
        Self::with_agent(
            format!("http://{address}/node"),
            token,
            node_config().new_agent(),
        )
    }

    fn with_agent(endpoint: String, token: String, agent: ureq::Agent) -> Result<Self, VmmError> {
        let token = token.trim_end_matches(['\r', '\n']).to_owned();
        RuntimeToken::new(&token).map_err(driver_error)?;
        Ok(Self {
            endpoint,
            token,
            agent,
            #[cfg(test)]
            first_create_window: Default::default(),
            #[cfg(target_os = "linux")]
            guest_socket: None,
        })
    }

    fn create_window(&self) -> Duration {
        #[cfg(test)]
        if let Some(window) = self.first_create_window.lock().unwrap().take() {
            return window;
        }
        NODE_REQUEST_TIMEOUT
    }

    pub(crate) fn create_deadline_us(&self) -> u64 {
        create_clock_us() + self.create_window().as_micros() as u64
    }

    pub(crate) fn restore_deadline_us(&self) -> u64 {
        self.bounded_restore_deadline_us(RESTORE_WINDOW)
    }

    pub(crate) fn bounded_restore_deadline_us(&self, remaining: Duration) -> u64 {
        create_clock_us() + remaining.min(RESTORE_WINDOW).as_micros() as u64
    }

    pub(crate) fn bounded_create_deadline_us(&self, remaining: Duration) -> u64 {
        create_clock_us() + remaining.min(self.create_window()).as_micros() as u64
    }

    pub(crate) fn call(&self, request: NodeRequest) -> Result<NodeReply, VmmError> {
        let timeout = match &request {
            NodeRequest::RestoreDisk { .. } | NodeRequest::StartPlacement { .. } => {
                Some(RESTORE_WINDOW)
            }
            NodeRequest::CheckTypeProfile { .. } | NodeRequest::VerifyTypeApproval { .. } => {
                Some(Duration::from_secs(5))
            }
            NodeRequest::Backup {
                request: backup::Request::Capture { .. },
            } => Some(NODE_REQUEST_TIMEOUT),
            _ => None,
        };
        self.call_with_timeout(request, timeout)
    }

    /// Shows all last backups of deleted sandboxes that are not stored yet or lost, after
    /// those in `give_up` were recorded as lost.
    pub fn final_backups(
        &self,
        give_up: Option<backup::GiveUp>,
    ) -> Result<pp_api::FinalBackups, VmmError> {
        let request = backup::Request::FinalBackups {
            owner: None,
            give_up,
        };
        match self.call(NodeRequest::Backup { request })? {
            NodeReply::Backup(backup::Reply::FinalBackups(finals)) => Ok(finals),
            NodeReply::Backup(backup::Reply::Error(error)) => {
                Err(driver_error(format!("the node answered {error:?}")))
            }
            _ => Err(driver_error("unexpected node response")),
        }
    }

    pub(crate) fn placement_boot_id(&self) -> Option<Uuid> {
        match self.call_with_timeout(NodeRequest::PlacementBoot, Some(Duration::from_secs(3))) {
            Ok(NodeReply::PlacementBoot(boot)) => boot,
            _ => None,
        }
    }

    pub(crate) fn call_with_timeout(
        &self,
        request: NodeRequest,
        timeout: Option<Duration>,
    ) -> Result<NodeReply, VmmError> {
        let _rpc = match &request {
            NodeRequest::Create { id, .. } | NodeRequest::HostedCreate { id, .. } => {
                Some(CreatePhase::begin(*id, "node_create_rpc"))
            }
            _ => None,
        };
        let mut http = self
            .agent
            .post(&self.endpoint)
            .header("authorization", format!("Bearer {}", self.token));
        if let Some(timeout) = timeout {
            http = http
                .config()
                .timeout_global(Some(timeout))
                .timeout_connect(Some(timeout.min(Duration::from_secs(3))))
                .build();
        }
        let sleep_probe = matches!(
            request,
            NodeRequest::SleepSupported
                | NodeRequest::BeginIdleSleep
                | NodeRequest::KeepSleepingPlacement { .. }
        );
        let capture = matches!(
            request,
            NodeRequest::Backup {
                request: backup::Request::Capture { .. }
            }
        );
        let response = http
            .send_json(Envelope::new(request))
            .map_err(|error| match error {
                ureq::Error::StatusCode(400) if sleep_probe => VmmError::SleepUnavailable,
                _ if capture => VmmError::CaptureUnconfirmed,
                error => driver_error(error),
            });
        let reply: Envelope<NodeReply> = response?
            .body_mut()
            .with_config()
            .limit(pp_guest::MAX_FRAME as u64 + 4096)
            .read_json()
            .map_err(|error| {
                if capture {
                    VmmError::CaptureUnconfirmed
                } else {
                    driver_error(error)
                }
            })?;
        if capture && reply.node_protocol_version != NODE_PROTOCOL_VERSION {
            return Err(VmmError::CaptureUnconfirmed);
        }
        Self::decode_reply(reply)
    }

    pub(crate) async fn guest_concurrency_limit(&self, id: Uuid) -> Result<NonZeroUsize, VmmError> {
        match self
            .call_guest_rpc(
                GuestNodeRequest::GuestLimit { id },
                None,
                Duration::from_secs(3),
            )
            .await?
        {
            NodeReply::GuestLimit(limit) => Ok(limit),
            _ => Err(driver_error("unexpected node guest limit response")),
        }
    }

    pub(crate) async fn call_guest(
        &self,
        id: Uuid,
        request: GuestRequest,
        generation: Option<u64>,
        queue_deadline_us: u64,
    ) -> Result<NodeReply, VmmError> {
        let exec = matches!(request, GuestRequest::Exec { .. });
        let request = GuestNodeRequest::Guest {
            id,
            request,
            queue_deadline_us: Some(queue_deadline_us),
            generation,
        };
        self.call_guest_rpc(request, exec.then_some(id), NODE_REQUEST_TIMEOUT)
            .await
    }

    async fn call_guest_rpc(
        &self,
        request: GuestNodeRequest,
        exec_id: Option<Uuid>,
        timeout: Duration,
    ) -> Result<NodeReply, VmmError> {
        tokio::time::timeout(timeout, async {
            let connect = exec_id.map(|id| ExecPhase::begin(id, "api", "node_socket_connect"));
            #[cfg(target_os = "linux")]
            if let Some((path, uid)) = &self.guest_socket {
                let stream = tokio::time::timeout(
                    Duration::from_secs(3),
                    transport::connect_async(path, *uid),
                )
                .await
                .map_err(driver_error)?
                .map_err(driver_error)?;
                drop(connect);
                return self.exchange_guest(stream, request, exec_id).await;
            }
            let uri: axum::http::Uri = self.endpoint.parse().map_err(driver_error)?;
            let address = uri
                .authority()
                .ok_or_else(|| driver_error("missing node address"))?;
            let stream = tokio::time::timeout(
                Duration::from_secs(3),
                tokio::net::TcpStream::connect(address.as_str()),
            )
            .await
            .map_err(driver_error)?
            .map_err(driver_error)?;
            drop(connect);
            self.exchange_guest(stream, request, exec_id).await
        })
        .await
        .map_err(driver_error)?
    }

    async fn exchange_guest(
        &self,
        stream: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
        request: GuestNodeRequest,
        exec_id: Option<Uuid>,
    ) -> Result<NodeReply, VmmError> {
        use axum::body::{Body, to_bytes};
        use hyper::client::conn::http1;
        use hyper_util::rt::TokioIo;

        let start = Instant::now();
        let (mut sender, connection) = http1::handshake(TokioIo::new(stream))
            .await
            .map_err(driver_error)?;
        let request = axum::http::Request::post("/node")
            .header("host", "localhost")
            .header("authorization", format!("Bearer {}", self.token))
            .header("content-type", "application/json")
            .header("connection", "close")
            .body(Body::from(
                serde_json::to_vec(&Envelope::new(request)).map_err(driver_error)?,
            ))
            .map_err(driver_error)?;
        let response = async {
            let response = sender.send_request(request).await.map_err(driver_error)?;
            if let Some(id) = exec_id {
                record_exec_phase(id, "exec_node_headers", start.elapsed());
            }
            if !response.status().is_success() {
                return Err(driver_error(response.status()));
            }
            let start = Instant::now();
            let body = to_bytes(Body::new(response.into_body()), pp_guest::MAX_FRAME + 4096)
                .await
                .map_err(driver_error)?;
            if let Some(id) = exec_id {
                record_exec_phase(id, "exec_node_body", start.elapsed());
            }
            Self::decode_reply(serde_json::from_slice(&body).map_err(driver_error)?)
        };
        // Poll both halves in this future. Cancellation must close the socket
        // even if the node is still waiting for the command to return.
        tokio::pin!(response);
        tokio::select! {
            biased;
            reply = &mut response => reply,
            result = connection => {
                result.map_err(driver_error)?;
                response.await
            }
        }
    }

    fn decode_reply(reply: Envelope<NodeReply>) -> Result<NodeReply, VmmError> {
        if reply.node_protocol_version != NODE_PROTOCOL_VERSION {
            return Err(VmmError::Driver("node protocol version mismatch".into()));
        }
        match reply.message {
            NodeReply::Error(message) => Err(VmmError::Driver(message)),
            NodeReply::GuestUnavailable => Err(VmmError::GuestUnavailable),
            NodeReply::GuestBusy => Err(VmmError::GuestBusy),
            NodeReply::SleepUnavailable => Err(VmmError::SleepUnavailable),
            NodeReply::SleepTooSlow { mib } => Err(VmmError::SleepTooSlow { mib }),
            NodeReply::SleepBusy => Err(VmmError::SleepBusy),
            NodeReply::PlacementAwake => Err(VmmError::PlacementAwake),
            NodeReply::SleepStorageBusy => Err(VmmError::SleepStorageBusy),
            NodeReply::RoomBusy => Err(VmmError::RoomBusy),
            NodeReply::IdleSleepRefused(reason) => Err(VmmError::IdleSleepRefused(reason)),
            NodeReply::WakeMemoryLossRequired => Err(VmmError::WakeMemoryLossRequired),
            NodeReply::ColdWakeExhausted => Err(VmmError::DiskStartResting {
                left: Duration::from_secs(60),
            }),
            NodeReply::DiskStartResting { left_ms } => Err(VmmError::DiskStartResting {
                left: Duration::from_millis(left_ms),
            }),
            NodeReply::BootConfirmationRequired => Err(VmmError::BootConfirmationRequired),
            NodeReply::SleepCheckpointIncompatible => Err(VmmError::SleepCheckpointIncompatible),
            NodeReply::SleepReturn(failure) => Err(VmmError::SleepReturn(failure)),
            NodeReply::GuestQueueFull => Err(VmmError::GuestQueueFull),
            NodeReply::GuestQueueTimeout => Err(VmmError::GuestQueueTimeout),
            NodeReply::VmMissing(id) => Err(VmmError::NotFound(id)),
            reply => Ok(reply),
        }
    }
}

fn node_config() -> ureq::config::Config {
    ureq::Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .timeout_connect(Some(Duration::from_secs(3)))
        .timeout_global(Some(NODE_REQUEST_TIMEOUT))
        .build()
}

const REQUEST_WINDOW_US: u64 = NODE_REQUEST_TIMEOUT.as_secs() * 1_000_000;

#[derive(Default)]
struct CreateClaims {
    active: HashMap<Uuid, Arc<CreateClaim>>,
    cancelled: HashMap<Uuid, u64>,
    /// Starts that were withdrawn before they came here, and until when they can come.
    withdrawn: HashMap<Uuid, u64>,
    prune_after_us: u64,
}

impl CreateClaims {
    fn prune(&mut self, now: u64) {
        if now >= self.prune_after_us {
            self.cancelled.retain(|_, expires| *expires > now);
            self.withdrawn.retain(|_, expires| *expires > now);
            self.prune_after_us = now + REQUEST_WINDOW_US;
        }
    }
}

#[derive(Default)]
struct CreateClaim {
    order: Option<Uuid>,
    cancelled: AtomicBool,
    finished: watch::Sender<bool>,
}

struct ClaimGuard {
    state: Arc<Mutex<CreateClaims>>,
    id: Uuid,
    claim: Arc<CreateClaim>,
}

impl ClaimGuard {
    fn register(
        state: &Arc<Mutex<CreateClaims>>,
        id: Uuid,
        order: Option<(Uuid, u64)>,
        expires_at_us: u64,
        window_us: u64,
    ) -> Result<Self, VmmError> {
        let started = Instant::now();
        let mut claims = state.lock().map_err(driver_error)?;
        // Not before the lock: a withdrawal is forgotten once its start comes too late.
        let now = create_clock_us();
        CreatePhase::record_debug(id, "node_create_claim_lock_wait", started.elapsed());
        claims.prune(now);
        if expires_at_us <= now
            || expires_at_us > now + window_us
            || claims
                .cancelled
                .get(&id)
                .is_some_and(|expires| *expires > now)
            || order.is_some_and(|(order, register_by_us)| {
                register_by_us <= now || claims.withdrawn.contains_key(&order)
            })
        {
            return Err(VmmError::Driver(
                "sandbox create was cancelled or expired".into(),
            ));
        }
        if claims.active.contains_key(&id) {
            return Err(VmmError::AlreadyExists(id));
        }
        let claim = Arc::new(CreateClaim {
            order: order.map(|(order, _)| order),
            ..CreateClaim::default()
        });
        claims.active.insert(id, Arc::clone(&claim));
        Ok(Self {
            state: Arc::clone(state),
            id,
            claim,
        })
    }
}

impl Drop for ClaimGuard {
    fn drop(&mut self) {
        if let Ok(mut claims) = self.state.lock() {
            claims.active.remove(&self.id);
        }
        self.claim.finished.send_replace(true);
    }
}

type PlacementLocks = Arc<Mutex<HashMap<Uuid, Weak<RwLock<()>>>>>;

#[derive(Clone)]
struct NodeState {
    placements: PlacementLocks,
    placement_changes: PlacementLocks,
    vmm: Arc<dyn Vmm>,
    guest_workers: Arc<GuestSlots>,
    creates: Arc<Mutex<CreateClaims>>,
    auth: RuntimeToken,
    backup: Option<Arc<BackupService>>,
    retirement: Arc<retirement::RetirementGate>,
    capacity_probe: Arc<Semaphore>,
    /// New for every node process.
    instance: Uuid,
}

impl NodeState {
    fn schedule_placement_prune(&self, id: Uuid, after: u64) {
        let state = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_micros(
                after.saturating_sub(create_clock_us()),
            ))
            .await;
            let Ok(lock) = Self::placement_lock_in(&state.placement_changes, id) else {
                return;
            };
            let guard = lock.write_owned().await;
            let _ = tokio::task::spawn_blocking(move || {
                let _guard = guard;
                if let Err(error) = state.vmm.prune_placement_journal(id) {
                    tracing::warn!(sandbox=%id, %error, "could not prune placement journal");
                }
            })
            .await;
        });
    }

    fn placement_lock(&self, id: Uuid) -> Result<Arc<RwLock<()>>, VmmError> {
        Self::placement_lock_in(&self.placements, id)
    }

    fn placement_lock_in(locks: &PlacementLocks, id: Uuid) -> Result<Arc<RwLock<()>>, VmmError> {
        let mut locks = locks.lock().map_err(driver_error)?;
        if let Some(lock) = locks.get(&id).and_then(Weak::upgrade) {
            return Ok(lock);
        }
        locks.retain(|_, lock| lock.strong_count() != 0);
        let lock = Arc::new(RwLock::new(()));
        locks.insert(id, Arc::downgrade(&lock));
        Ok(lock)
    }
}

pub fn node_router(vmm: impl Vmm + 'static, auth: RuntimeToken) -> Router {
    node_router_shared(Arc::new(vmm), auth)
}

pub fn node_router_shared(vmm: Arc<dyn Vmm>, auth: RuntimeToken) -> Router {
    node_router_with_backup(vmm, auth, None)
}

pub fn node_router_with_backup(
    vmm: Arc<dyn Vmm>,
    auth: RuntimeToken,
    backup: Option<Arc<BackupService>>,
) -> Router {
    let state = NodeState {
        placements: Arc::default(),
        placement_changes: Arc::default(),
        vmm,
        guest_workers: Arc::new(GuestSlots::new("node")),
        creates: Arc::new(Mutex::new(CreateClaims::default())),
        auth,
        backup,
        retirement: Arc::default(),
        capacity_probe: Arc::new(Semaphore::new(1)),
        instance: Uuid::new_v4(),
    };
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        let state = state.clone();
        handle.spawn(async move {
            let vmm = Arc::clone(&state.vmm);
            match tokio::task::spawn_blocking(move || vmm.pending_placement_prunes()).await {
                Ok(Ok(pending)) => {
                    for (id, after) in pending {
                        state.schedule_placement_prune(id, after);
                    }
                }
                Ok(Err(error)) => {
                    tracing::warn!(%error, "could not resume placement journal cleanup")
                }
                Err(error) => tracing::warn!(%error, "placement journal cleanup task stopped"),
            }
        });
    }
    crate::health_router().merge(
        Router::new()
            .route("/node", post(handle_node))
            .route("/hosted/v1/backup-self-test", post(node_backup_self_test))
            .layer(DefaultBodyLimit::max(pp_guest::MAX_FRAME + 4096))
            .with_state(state),
    )
}

/// Allow the API to open its catalog without opening a VMM or serving VM operations.
pub fn degraded_upgrade_node_router(auth: RuntimeToken) -> Router {
    Router::new()
        .route("/node", post(describe_degraded_node))
        .with_state(auth)
}

async fn describe_degraded_node(
    State(auth): State<RuntimeToken>,
    headers: HeaderMap,
    request: Result<Json<Envelope<NodeMessage>>, JsonRejection>,
) -> Result<Json<Envelope<NodeReply>>, StatusCode> {
    if !matches!(
        node_message(&auth, &headers, request)?,
        NodeMessage::Lifecycle(NodeRequest::Describe)
    ) {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    Ok(Json(Envelope::new(NodeReply::Capabilities(Capabilities {
        pause: false,
        snapshots: false,
        vmm_version: "unavailable".into(),
        cpu_model: "unavailable".into(),
    }))))
}

fn node_message(
    auth: &RuntimeToken,
    headers: &HeaderMap,
    request: Result<Json<Envelope<NodeMessage>>, JsonRejection>,
) -> Result<NodeMessage, StatusCode> {
    if !auth.permits_admin(headers) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let Json(request) = request.map_err(|_| StatusCode::BAD_REQUEST)?;
    if request.node_protocol_version != NODE_PROTOCOL_VERSION {
        return Err(StatusCode::CONFLICT);
    }
    Ok(request.message)
}

async fn node_backup_self_test(
    State(state): State<NodeState>,
    headers: HeaderMap,
) -> Result<Json<backup::BackupSelfTest>, StatusCode> {
    if !state.auth.permits_admin(&headers) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let result = match state.backup {
        Some(service) => service.self_test(None).await,
        None => backup::BackupSelfTest::Failed {
            reason: backup::BackupSelfTestFailure::NotConfigured,
        },
    };
    Ok(Json(result))
}

async fn handle_node(
    State(state): State<NodeState>,
    headers: HeaderMap,
    request: Result<Json<Envelope<NodeMessage>>, JsonRejection>,
) -> Result<Json<Envelope<NodeReply>>, StatusCode> {
    let request = match node_message(&state.auth, &headers, request)? {
        NodeMessage::Lifecycle(request) => request,
        NodeMessage::Guest(GuestNodeRequest::GuestLimit { id }) => {
            let limit = state
                .vmm
                .guest_concurrency_limit(id)
                .map(NodeReply::GuestLimit);
            return Ok(Json(Envelope::new(reply_for(limit))));
        }
        NodeMessage::Guest(GuestNodeRequest::Guest {
            id,
            request,
            queue_deadline_us,
            generation,
        }) => {
            let reply = async {
                let exec = matches!(request, GuestRequest::Exec { .. });
                let lookup = exec.then(|| ExecPhase::begin(id, "node", "guest_limit_lookup"));
                let guest_limit = state.vmm.guest_concurrency_limit(id)?;
                drop(lookup);
                let mut permit = state
                    .guest_workers
                    .acquire_with_limit(
                        id,
                        GuestClass::for_request(&request),
                        queue_deadline_us,
                        guest_limit,
                    )
                    .await?;
                let placement = state.placement_lock(id)?;
                let _placement = placement.try_read().map_err(|_| VmmError::SleepBusy)?;
                state
                    .vmm
                    .check_placement_guest(id, generation.unwrap_or(1))?;
                permit.dispatch()?;
                let start = Instant::now();
                let reply = state.vmm.guest_async(id, request, permit.deadline_us).await;
                if exec {
                    record_exec_phase(id, "exec_node_guest", start.elapsed());
                }
                reply.map(NodeReply::Guest)
            }
            .await;
            return Ok(Json(Envelope::new(reply_for(reply))));
        }
    };
    let work = match state.retirement.begin(&request) {
        Ok(work) => work,
        Err(retirement::Locked) => {
            return Ok(Json(Envelope::new(retirement::refused(&request))));
        }
    };
    if let NodeRequest::WithdrawStart {
        id,
        order,
        register_by_us,
    } = request
    {
        let mut creates = state
            .creates
            .lock()
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let creates = &mut *creates;
        creates.prune(create_clock_us());
        match creates.active.get(&id) {
            Some(claim) if claim.order == Some(order) => {
                claim.cancelled.store(true, Ordering::Release);
            }
            // It ended, or it is still on its way.
            _ => {
                creates.withdrawn.insert(order, register_by_us);
            }
        }
        return Ok(Json(Envelope::new(NodeReply::Ok)));
    }
    if let NodeRequest::Delete { id } | NodeRequest::DeletePlacement { id, .. } = request {
        let generation = match request {
            NodeRequest::DeletePlacement { generation, .. } => Some(generation),
            _ => None,
        };
        // Fence a Create that has been sent but has not reached this handler.
        let pending = {
            let now = create_clock_us();
            let mut creates = state
                .creates
                .lock()
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            creates.prune(now);
            creates.cancelled.insert(id, now + REQUEST_WINDOW_US);
            creates.active.get(&id).map(|claim| {
                claim.cancelled.store(true, Ordering::Release);
                claim.finished.subscribe()
            })
        };
        // The cleanup continues even if the API loses its connection while joining.
        let reply = tokio::spawn(async move {
            let _work = work;
            if let Some(mut pending) = pending {
                let _ = pending.wait_for(|finished| *finished).await;
            }
            let write = match NodeState::placement_lock_in(&state.placement_changes, id) {
                Ok(lock) => lock.write_owned().await,
                Err(error) => return Ok(reply_for(Err(error))),
            };
            tokio::task::spawn_blocking(move || {
                let _write = write;
                let delete = || {
                    if let Some(generation) = generation {
                        state.vmm.fence_placement(id, generation)?;
                    }
                    state.vmm.delete(id)?;
                    let after = create_clock_us().saturating_add(REQUEST_WINDOW_US);
                    if state.vmm.placement_deleted(id, generation, after)? {
                        state.schedule_placement_prune(id, after);
                    }
                    Ok(NodeReply::Ok)
                };
                reply_for(match &state.backup {
                    Some(backup) => backup.with_disk_delete(id, delete),
                    None => delete(),
                })
            })
            .await
        })
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        return Ok(Json(Envelope::new(reply)));
    }
    let claim = if let NodeRequest::Create {
        id, expires_at_us, ..
    }
    | NodeRequest::HostedCreate {
        id, expires_at_us, ..
    }
    | NodeRequest::RestoreDisk {
        id, expires_at_us, ..
    }
    | NodeRequest::StartPlacement {
        id, expires_at_us, ..
    } = &request
    {
        let window = if matches!(
            request,
            NodeRequest::RestoreDisk { .. } | NodeRequest::StartPlacement { .. }
        ) {
            RESTORE_WINDOW.as_micros() as u64
        } else {
            REQUEST_WINDOW_US
        };
        if let NodeRequest::RestoreDisk { register_by_us, .. }
        | NodeRequest::StartPlacement { register_by_us, .. } = &request
        {
            let now = create_clock_us();
            if *register_by_us <= now || *register_by_us > now + REQUEST_WINDOW_US {
                return Ok(Json(Envelope::new(NodeReply::RegistrationExpired)));
            }
        }
        let order = match &request {
            NodeRequest::StartPlacement {
                order,
                register_by_us,
                ..
            } => Some((*order, *register_by_us)),
            _ => None,
        };
        match ClaimGuard::register(&state.creates, *id, order, *expires_at_us, window) {
            Ok(claim) => Some((claim, *expires_at_us)),
            Err(error) => return Ok(Json(Envelope::new(reply_for(Err(error))))),
        }
    } else {
        None
    };
    let capacity_probe = if matches!(&request, NodeRequest::AdmissionCapacity { .. }) {
        match Arc::clone(&state.capacity_probe).try_acquire_owned() {
            Ok(permit) => Some(permit),
            Err(_) => return Ok(Json(Envelope::new(NodeReply::AdmissionCapacity(None)))),
        }
    } else {
        None
    };
    let wake_guard = if let NodeRequest::Wake { id, .. } = &request {
        match state
            .placement_lock(*id)
            .and_then(|lock| lock.try_read_owned().map_err(|_| VmmError::SleepBusy))
        {
            Ok(guard) => Some(guard),
            Err(error) => return Ok(Json(Envelope::new(reply_for(Err(error))))),
        }
    } else {
        None
    };
    let (placement, changes) = match &request {
        NodeRequest::StartPlacement { id, .. }
        | NodeRequest::SettlePlacement { id, .. }
        | NodeRequest::SupersedePlacement { id, .. }
        | NodeRequest::KeepSleepingPlacement { id, .. }
        | NodeRequest::HostedCreate { id, .. }
        | NodeRequest::RestoreDisk {
            id, lease: Some(_), ..
        } => {
            let guards = (|| {
                let changes = NodeState::placement_lock_in(&state.placement_changes, *id)?
                    .try_write_owned()
                    .map_err(|_| VmmError::SleepBusy)?;
                let access = state.placement_lock(*id)?;
                let access = if let NodeRequest::SupersedePlacement { generation, .. } = request {
                    lock_for_release(state.vmm.as_ref(), *id, generation, access)?
                } else {
                    access.try_write_owned().map_err(|_| VmmError::SleepBusy)?
                };
                Ok((Some(access), Some(changes)))
            })();
            match guards {
                Ok(guards) => guards,
                Err(error) => return Ok(Json(Envelope::new(reply_for(Err(error))))),
            }
        }
        _ => (None, None),
    };
    let queued = Instant::now();
    let create = match &request {
        NodeRequest::Create { id, .. } | NodeRequest::HostedCreate { id, .. } => Some(*id),
        _ => None,
    };
    let reply = tokio::task::spawn_blocking(move || {
        let _work = work;
        // The worker owns the permit even if the API drops the request.
        let _capacity_probe = capacity_probe;
        let _placement = placement;
        let _changes = changes;
        let _wake_guard = wake_guard;
        let _worker = create.map(|id| {
            CreatePhase::record(id, "node_create_worker_wait", queued.elapsed());
            CreatePhase::begin(id, "node_create_worker")
        });
        let check = claim
            .as_ref()
            .map_or_else(CreateCheck::default, |(guard, deadline)| {
                CreateCheck::new(&guard.claim.cancelled, *deadline)
            });
        let vmm = state.vmm.as_ref();
        match request {
            NodeRequest::ReleaseHostedDisk {
                id,
                captured,
                probe_only,
            } => {
                if state
                    .backup
                    .as_ref()
                    .is_some_and(|backup| backup.capturing_disk(id))
                {
                    NodeReply::SleepBusy
                } else if let Some(job) = state
                    .backup
                    .as_ref()
                    .and_then(|backup| backup.disk_capture_for_release(id, probe_only))
                {
                    NodeReply::Backup(backup::Reply::Snapshot(job))
                } else if probe_only
                    || (!captured
                        && state
                            .backup
                            .as_ref()
                            .is_some_and(|backup| backup.requires_stop_capture()))
                {
                    NodeReply::LeaseUpdated(false)
                } else {
                    let release = || {
                        apply(
                            vmm,
                            NodeRequest::ReleaseHostedDisk {
                                id,
                                captured,
                                probe_only,
                            },
                            check,
                        )
                    };
                    reply_for(match &state.backup {
                        Some(backup) => backup.with_disk_delete(id, release),
                        None => release(),
                    })
                }
            }
            NodeRequest::RetirementCensus => reply_for(state.retirement_census(None)),
            NodeRequest::RetirementLock { expires_at_us } => {
                reply_for(state.retirement_census(Some(expires_at_us)))
            }
            NodeRequest::RetirementUnlock => state.retirement_unlock(),
            NodeRequest::SupersedePlacement { deadline_us, .. }
                if create_clock_us() >= deadline_us =>
            {
                NodeReply::SleepBusy
            }
            NodeRequest::SupersedePlacement {
                id,
                generation,
                release,
                ..
            } => reply_for(
                vmm.retire_placement_through(id, generation, release.as_ref())
                    .and_then(|stopped_current| {
                        Ok(NodeReply::PlacementRetired {
                            stopped_current,
                            // An earlier try of this release may have saved another one.
                            release: vmm
                                .placement_given_up(id, generation)?
                                .and_then(|given_up| given_up.released),
                        })
                    }),
            ),
            NodeRequest::PlacementFinalSnapshot {
                id,
                generation,
                deadline_us,
            } => {
                let snapshot = state.backup.as_ref().map_or(
                    pp_api::placement::FinalSnapshot::Unknown {
                        reason: "backups_disabled".into(),
                    },
                    |backup| backup.placement_final_snapshot(id, generation, deadline_us),
                );
                NodeReply::PlacementFinalSnapshot(snapshot)
            }
            NodeRequest::Backup { request } => NodeReply::Backup(match state.backup {
                Some(backup) => backup.call(&state.vmm, request),
                None if let backup::Request::FinalBackups { owner, give_up } = &request => {
                    backup::final_disks_without_backups(vmm, owner.as_ref(), give_up.as_ref())
                }
                None => backup::Reply::Error(BackupError::Disabled),
            }),
            NodeRequest::RestoreDisk { id, lease, .. }
                if lease.is_some()
                    && let Err(error) = vmm.check_placement_guest(id, 1) =>
            {
                reply_for(Err(error))
            }
            NodeRequest::RestoreDisk { lease, profile, .. }
                if let Ok(config) = machine_config(vmm, &profile)
                    && let image = wait_for_image(vmm, &config, lease.is_some(), check)
                    && !matches!(image, Ok(true)) =>
            {
                reply_for(image.map(|_| NodeReply::ImageUnchecked))
            }
            NodeRequest::RestoreDisk {
                id,
                snapshot,
                hosted,
                lease,
                profile,
                ..
            } => match state.backup {
                Some(backup) => {
                    match backup.restore(vmm, id, snapshot, hosted.as_ref(), *profile, check) {
                        Ok(()) => match lease {
                            Some((seconds, maximum_seconds)) => {
                                let result = (|| {
                                    check.check()?;
                                    let ready_at_ms =
                                        vmm.install_hosted_lease(id, seconds, maximum_seconds)?;
                                    check.check()?;
                                    Ok(NodeReply::HostedReady { ready_at_ms })
                                })();
                                if result.is_err() {
                                    let _ = vmm.delete(id);
                                }
                                reply_for(result)
                            }
                            None => NodeReply::Ok,
                        },
                        Err(backup::RestoreError::Driver(error)) => reply_for(Err(error)),
                        Err(
                            backup::RestoreError::TooSlow
                            | backup::RestoreError::NewerPlacementSnapshot(_)
                            | backup::RestoreError::UnreadablePlacementSnapshot(_),
                        ) => {
                            unreachable!("restore-as-copy has no placement source check")
                        }
                        Err(backup::RestoreError::DiskSizeMismatch) => {
                            NodeReply::RestoreDiskSizeMismatch
                        }
                        Err(backup::RestoreError::NotStarted(_)) if lease.is_some() => {
                            NodeReply::RestoreNotStarted
                        }
                        Err(backup::RestoreError::NotStarted(_)) => {
                            NodeReply::Backup(backup::Reply::Error(BackupError::Busy))
                        }
                        Err(backup::RestoreError::Backup(error)) => {
                            NodeReply::Backup(backup::Reply::Error(error))
                        }
                    }
                }
                None => NodeReply::Backup(backup::Reply::Error(BackupError::Disabled)),
            },
            NodeRequest::SettlePlacement { id, generation } => reply_for(
                vmm.settle_placement(id, generation)
                    .and_then(|settled| match settled {
                        pp_vmm::PlacementPreparation::Ready(ready_at_ms) => {
                            let boot_id = vmm
                                .placement_boot_id()
                                .ok_or(VmmError::BootConfirmationRequired)?;
                            Ok(NodeReply::PlacementRuns {
                                ready_at_ms,
                                boot_id,
                            })
                        }
                        pp_vmm::PlacementPreparation::Failed(failure) => {
                            placement_stopped(vmm, id, Some(failure))
                        }
                        pp_vmm::PlacementPreparation::Stopped
                        | pp_vmm::PlacementPreparation::New => placement_stopped(vmm, id, None),
                    }),
            ),
            NodeRequest::StartPlacement {
                id,
                source,
                lease,
                profile,
                ..
            } => start_placement(
                vmm,
                state.backup.as_deref(),
                id,
                source,
                lease,
                *profile,
                check,
            ),
            request => {
                if let NodeRequest::Wake { id, generation, .. } = &request
                    && let Err(error) =
                        bring_back(vmm, state.backup.as_ref(), *id, generation.unwrap_or(1))
                {
                    return reply_for(Err(error));
                }
                if let NodeRequest::Inventory = request {
                    return reply_for(inventory(vmm, state.backup.as_ref()));
                }
                reply_for(apply(vmm, request, check))
            }
        }
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(Envelope::new(reply)))
}

fn inventory(vmm: &dyn Vmm, backup: Option<&Arc<BackupService>>) -> Result<NodeReply, VmmError> {
    let found = match backup {
        Some(service) => service.power_inventory(vmm)?,
        None => vmm.power_inventory()?,
    };
    Ok(NodeReply::Inventory {
        machines: found.awake,
        sleeping: found.sleeping,
        away: found.away,
        wake_reserve_slots: vmm.wake_reserve_slots(),
        untracked_jails: vmm.untracked_jails()?,
        sandbox_record_issues: vmm.sandbox_record_issues(),
        unused_pool_vms: vmm.unused_pool_vms()?,
        reattached_paused: vmm.reattached_paused()?,
        warm_pools: vmm.warm_pool_health(),
        backup: backup.map(|service| service.status(vmm.has_failed_backup_resume())),
    })
}

/// Wakes and commands share the lock of a placement, and a sandbox that one of them uses
/// is not released. Everything else holds it alone, and how that ends is not known yet.
fn lock_for_release(
    vmm: &dyn Vmm,
    id: Uuid,
    generation: u64,
    access: Arc<RwLock<()>>,
) -> Result<tokio::sync::OwnedRwLockWriteGuard<()>, VmmError> {
    Arc::clone(&access)
        .try_write_owned()
        .map_err(|_| match access.try_read() {
            // A server that missed the answer to an earlier release still sends wakes and
            // commands. They fail here, and the release has to be settled, not refused.
            Ok(_) => match vmm.placement_given_up(id, generation) {
                Ok(None) => VmmError::PlacementAwake,
                Ok(Some(_)) => VmmError::SleepBusy,
                Err(error) => error,
            },
            Err(_) => VmmError::SleepBusy,
        })
}

/// A sleep that is only in the backup storage has to come back before a wake.
fn bring_back(
    vmm: &dyn Vmm,
    backup: Option<&Arc<BackupService>>,
    id: Uuid,
    generation: u64,
) -> Result<(), VmmError> {
    vmm.check_placement_guest(id, generation)?;
    match backup {
        Some(backup) => backup.bring_back(vmm, id),
        None if vmm.sleep_away(id)?.is_some() => Err(VmmError::SleepReturn(
            pp_vmm::ReturnFailure::StorageUnavailable,
        )),
        None => Ok(()),
    }
}

fn reply_for(result: Result<NodeReply, VmmError>) -> NodeReply {
    match result {
        Ok(reply) => reply,
        Err(VmmError::ImageUnusable) => NodeReply::ImageUnusable,
        Err(VmmError::GuestUnavailable) => NodeReply::GuestUnavailable,
        Err(VmmError::GuestBusy) => NodeReply::GuestBusy,
        Err(VmmError::SleepUnavailable) => NodeReply::SleepUnavailable,
        Err(VmmError::SleepTooSlow { mib }) => NodeReply::SleepTooSlow { mib },
        Err(VmmError::SleepBusy) => NodeReply::SleepBusy,
        Err(VmmError::PlacementAwake) => NodeReply::PlacementAwake,
        Err(VmmError::SleepStorageBusy) => NodeReply::SleepStorageBusy,
        Err(VmmError::RoomBusy) => NodeReply::RoomBusy,
        Err(VmmError::IdleSleepRefused(reason)) => NodeReply::IdleSleepRefused(reason),
        Err(VmmError::WakeMemoryLossRequired) => NodeReply::WakeMemoryLossRequired,
        Err(VmmError::DiskStartResting { left }) => NodeReply::DiskStartResting {
            left_ms: left.as_millis().try_into().unwrap_or(u64::MAX),
        },
        Err(VmmError::BootConfirmationRequired) => NodeReply::BootConfirmationRequired,
        Err(VmmError::SleepCheckpointIncompatible) => NodeReply::SleepCheckpointIncompatible,
        Err(VmmError::SleepReturn(failure)) => NodeReply::SleepReturn(failure),
        Err(VmmError::GuestQueueFull) => NodeReply::GuestQueueFull,
        Err(VmmError::GuestQueueTimeout) => NodeReply::GuestQueueTimeout,
        Err(VmmError::NotFound(id)) => NodeReply::VmMissing(id),
        Err(VmmError::HostCapacity {
            resource,
            limit,
            current,
        }) => NodeReply::HostCapacity {
            limit,
            current,
            resource: Some(resource.into()),
        },
        Err(error) => NodeReply::Error(error.to_string()),
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TypeProfileRejection {
    ImageMissing,
    DiskBelowImage,
    Vcpu(u64),
    Memory(u64),
    Disk(u64),
    InternetDisabled,
    InternetCheckFailed,
}

fn check_type_profile(
    vmm: &dyn Vmm,
    profile: &Profile,
    check_internet: bool,
) -> Result<NodeReply, VmmError> {
    let Ok(config) = machine_config(vmm, profile) else {
        return Ok(NodeReply::TypeProfileCheck(Some(
            TypeProfileRejection::ImageMissing,
        )));
    };
    if let Some(report) = vmm.admission_capacity(&config, None)? {
        use pp_profile::{HOSTED_DISK_OVERHEAD_MIB, Resources};
        let image = std::fs::metadata(&config.image.image_ref).map_err(driver_error)?;
        if image.len() > u64::from(profile.resources.disk_mb.get()) * 1024 * 1024 {
            return Ok(NodeReply::TypeProfileCheck(Some(
                TypeProfileRejection::DiskBelowImage,
            )));
        }
        let cpu = report.capacity.cpu_millis / 1000;
        let memory = report.capacity.memory_bytes / (1024 * 1024);
        let disk =
            (report.capacity.disk_bytes / (1024 * 1024)).saturating_sub(HOSTED_DISK_OVERHEAD_MIB);
        let rejection = if u64::from(profile.resources.vcpu.get()) > cpu {
            Some(TypeProfileRejection::Vcpu(cpu))
        } else if pp_vmm::hosted_memory_mib(&profile.resources) > memory {
            let limit = (1..u32::try_from(memory).unwrap_or(u32::MAX))
                .rev()
                .find(|mib| {
                    let resources = Resources {
                        memory_mb: std::num::NonZeroU32::new(*mib).unwrap(),
                        ..profile.resources.clone()
                    };
                    pp_vmm::hosted_memory_mib(&resources) <= memory
                })
                .unwrap_or_default();
            Some(TypeProfileRejection::Memory(u64::from(limit)))
        } else if u64::from(profile.resources.disk_mb.get()) > disk {
            Some(TypeProfileRejection::Disk(disk))
        } else if report.capacity.slots == 0 {
            // Empty-host capacity uses the same NUMA and memory pressure
            // accounting as launch admission, including per-profile ceilings.
            Some(TypeProfileRejection::Memory(memory))
        } else {
            None
        };
        if let Some(rejection) = rejection {
            return Ok(NodeReply::TypeProfileCheck(Some(rejection)));
        }
    }
    let rejection = if check_internet {
        match type_internet::enabled() {
            Ok(true) => None,
            Ok(false) => Some(TypeProfileRejection::InternetDisabled),
            Err(error) => {
                tracing::warn!(%error, "could not check the managed guest access switch");
                Some(TypeProfileRejection::InternetCheckFailed)
            }
        }
    } else {
        None
    };
    Ok(NodeReply::TypeProfileCheck(rejection))
}

pub(crate) fn verify_type_assertion(
    binary: &std::path::Path,
    pins: &std::path::Path,
    approval: &serde_json::Value,
) -> bool {
    use std::{
        io::Write,
        process::{Command, Stdio},
    };
    let Ok(mut verifier) = Command::new("/usr/bin/timeout")
        .arg("3")
        .arg(binary)
        .arg("verify-fleet-approval")
        .arg("--trust")
        .arg(pins)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let written = verifier.stdin.take().is_some_and(|mut input| {
        serde_json::to_vec(approval).is_ok_and(|bytes| input.write_all(&bytes).is_ok())
    });
    verifier.wait().is_ok_and(|status| status.success()) && written
}

fn verify_local_type_assertion(approval: &serde_json::Value) -> bool {
    #[cfg(unix)]
    {
        use std::{fs, os::unix::fs::MetadataExt, path::Path};
        let pins = Path::new("/etc/paperplanes-host-ops/approval-passkeys.json");
        // Host operations writes this file atomically. Only root may replace it.
        if !fs::symlink_metadata(pins).is_ok_and(|metadata| {
            metadata.is_file() && metadata.uid() == 0 && metadata.mode() & 0o022 == 0
        }) {
            return false;
        }
        verify_type_assertion(Path::new("/usr/local/bin/pilot"), pins, approval)
    }
    #[cfg(not(unix))]
    {
        let _ = approval;
        false
    }
}

pub(crate) fn apply(
    vmm: &dyn Vmm,
    request: NodeRequest,
    check: CreateCheck<'_>,
) -> Result<NodeReply, VmmError> {
    match request {
        NodeRequest::KeepSleepingPlacement { id, kept } => {
            return Ok(NodeReply::PlacementKept {
                asleep: vmm.keep_sleeping_placement(id, kept)?,
            });
        }
        NodeRequest::PlacementBoot => return Ok(NodeReply::PlacementBoot(vmm.placement_boot_id())),
        NodeRequest::Describe => return Ok(NodeReply::Capabilities(vmm.capabilities())),
        NodeRequest::RetirementCensus
        | NodeRequest::RetirementLock { .. }
        | NodeRequest::RetirementUnlock => {
            return Err(driver_error("storage inventory needs a node process"));
        }
        NodeRequest::Diagnostics => return Ok(NodeReply::Diagnostics(vmm.diagnostics()?)),
        NodeRequest::VerifyTypeApproval { approval } => {
            return Ok(NodeReply::TypeApprovalVerified(
                verify_local_type_assertion(&approval),
            ));
        }
        NodeRequest::CheckTypeProfile {
            profile,
            check_internet,
        } => {
            return check_type_profile(vmm, &profile, check_internet);
        }
        NodeRequest::AdmissionCapacity {
            profile,
            include_image,
        } => {
            let (report, image) = match measure_admission(vmm, &profile, include_image) {
                Err(VmmError::ImageNotInstalled(_) | VmmError::ImageUnusable) if include_image => {
                    let report = vmm.capacity_without_image()?.map(|capacity| {
                        pp_api::hosted::AdmissionCapacity {
                            capacity,
                            headroom: pp_api::hosted::Resources::default(),
                        }
                    });
                    (report, ImageCheck::Failed)
                }
                result => result?,
            };
            let Some(mut report) = report else {
                return Ok(NodeReply::AdmissionCapacity(None));
            };
            if include_image && image == ImageCheck::Failed {
                report.capacity.slots = 0;
                report.headroom = pp_api::hosted::Resources::default();
            } else if image != ImageCheck::Ready {
                report.headroom.slots = 0;
            }
            return Ok(if include_image {
                NodeReply::AdmissionCapacityWithImage { report, image }
            } else {
                NodeReply::AdmissionCapacity(Some(report))
            });
        }
        NodeRequest::ImageCheck { profile } => {
            let state = match machine_config(vmm, &profile) {
                Err(VmmError::ImageNotInstalled(_) | VmmError::ImageUnusable) => ImageCheck::Failed,
                config => vmm.image_check(&config?),
            };
            return Ok(NodeReply::ImageCheck(state));
        }
        NodeRequest::Inventory => {
            return inventory(vmm, None);
        }
        NodeRequest::Create { .. } | NodeRequest::HostedCreate { .. } => {
            let (id, profile, lease_seconds) = match request {
                NodeRequest::Create { id, profile, .. } => (id, profile, None),
                NodeRequest::HostedCreate {
                    id,
                    profile,
                    lease_seconds,
                    maximum_lease_seconds,
                    ..
                } => {
                    if lease_seconds == 0 || lease_seconds > maximum_lease_seconds {
                        return Err(VmmError::InvalidState {
                            id,
                            operation: "install invalid initial lease",
                        });
                    }
                    (id, profile, Some((lease_seconds, maximum_lease_seconds)))
                }
                _ => unreachable!(),
            };
            check.check()?;
            if lease_seconds.is_some() {
                vmm.check_placement_guest(id, 1)?;
                if vmm.hosted_lease_status(id)? != LeaseStatus::Missing {
                    return Err(VmmError::AlreadyExists(id));
                }
            }
            let image = Instant::now();
            let config = match machine_config(vmm, &profile) {
                Err(VmmError::ImageNotInstalled(_)) => return Ok(NodeReply::ImageNotInstalled),
                result => result?,
            };
            CreatePhase::record_debug(id, "node_create_image_config", image.elapsed());
            if !wait_for_image(vmm, &config, lease_seconds.is_some(), check)? {
                return Ok(NodeReply::ImageUnchecked);
            }
            let started = match profile.start {
                StartMode::Cold => {
                    vmm.create_checked(id, &config, check)?;
                    vmm.start_checked(id, check)
                }
                StartMode::Warm { warmup, .. } => {
                    vmm.start_warm(id, &profile.id, &warmup, &config, check)?;
                    Ok(())
                }
                StartMode::WarmSnapshot { .. } => {
                    return Err(VmmError::Driver(
                        "use start.mode = warm for snapshot-backed starts".into(),
                    ));
                }
            };
            let ready = started.and_then(|()| {
                check.check()?;
                let Some((seconds, maximum_seconds)) = lease_seconds else {
                    return Ok(NodeReply::Ok);
                };
                let ready_at_ms = vmm.install_hosted_lease(id, seconds, maximum_seconds)?;
                check.check()?;
                Ok(NodeReply::HostedReady { ready_at_ms })
            });
            if let Err(error) = ready {
                if let Err(cleanup) = vmm.delete(id) {
                    return Err(VmmError::Driver(format!(
                        "{error}; cleanup failed: {cleanup}"
                    )));
                }
                return Err(error);
            }
            return ready;
        }
        NodeRequest::SetPaused { id, paused: true } => vmm.pause(id)?,
        NodeRequest::SetPaused { id, paused: false } => vmm.resume(id)?,
        NodeRequest::SleepSupported => return Ok(NodeReply::SleepSupported(vmm.sleep_available())),
        NodeRequest::Sleep {
            id,
            policy,
            on_wake,
            keep_memory,
        } => {
            vmm.set_on_wake(id, on_wake)?;
            vmm.set_keep_memory(id, keep_memory)?;
            vmm.sleep(id, policy)?;
        }
        NodeRequest::BeginIdleSleep => {
            return Ok(NodeReply::SleepSupported(vmm.begin_idle_sleep()));
        }
        NodeRequest::IdleSleep {
            id,
            policy,
            attempt,
            on_wake,
            keep_memory,
        } => {
            vmm.set_on_wake(id, on_wake)?;
            vmm.set_keep_memory(id, keep_memory)?;
            vmm.idle_sleep(id, policy, attempt)?;
        }
        NodeRequest::CancelIdleSleep {
            id,
            attempt,
            wait,
            deleting,
        } => {
            if wait {
                vmm.wait_idle_sleep(id, attempt, deleting)?;
            } else {
                vmm.cancel_idle_sleep(id, attempt)?;
            }
        }
        NodeRequest::Wake {
            id,
            allow_memory_loss,
            management,
            generation,
        } => {
            vmm.check_placement_guest(id, generation.unwrap_or(1))?;
            let restored = if management {
                vmm.wake_managed(id, allow_memory_loss)?
            } else {
                vmm.wake(id, allow_memory_loss)?
            };
            return Ok(NodeReply::Woke(restored));
        }
        NodeRequest::PlacementGivenUp { id, generation } => {
            return Ok(NodeReply::PlacementGivenUp(
                vmm.placement_given_up(id, generation)?,
            ));
        }
        NodeRequest::Power { id } => return Ok(NodeReply::Power(vmm.sandbox_power(id)?)),
        NodeRequest::Activity { id } => return Ok(NodeReply::Activity(vmm.sandbox_activity(id)?)),
        NodeRequest::Delete { id } => vmm.delete(id)?,
        NodeRequest::SetHostedLease { id, lease } => {
            return Ok(NodeReply::LeaseUpdated(vmm.set_hosted_lease(id, lease)?));
        }
        NodeRequest::HostedLeaseStatus { id } => {
            return Ok(NodeReply::LeaseStatus(vmm.hosted_lease_status(id)?));
        }
        NodeRequest::ConfirmHostedDiskMissing { id } => {
            return Ok(NodeReply::HostedDiskMissing(
                vmm.confirm_hosted_disk_missing(id)?,
            ));
        }
        NodeRequest::Retire { id } => vmm.retire(id)?,
        NodeRequest::SupersedePlacement { .. } | NodeRequest::PlacementFinalSnapshot { .. } => {
            unreachable!("placement retirement has its own node handler")
        }
        NodeRequest::DeletePlacement { .. } => {
            unreachable!("placement delete joins the create worker")
        }
        NodeRequest::WithdrawStart { .. } => {
            unreachable!("a withdrawal only marks the create worker")
        }
        NodeRequest::ReleaseHostedDisk { id, probe_only, .. } => {
            return Ok(NodeReply::LeaseUpdated(
                !probe_only && vmm.release_hosted_disk(id)?,
            ));
        }
        NodeRequest::Snapshot { id } => return Ok(NodeReply::Snapshot(vmm.snapshot(id)?)),
        NodeRequest::Restore { id, snapshot } => vmm.restore(id, &snapshot)?,
        NodeRequest::Backup { .. }
        | NodeRequest::RestoreDisk { .. }
        | NodeRequest::StartPlacement { .. }
        | NodeRequest::SettlePlacement { .. } => {
            return Ok(NodeReply::Backup(backup::Reply::Error(
                BackupError::Disabled,
            )));
        }
    }
    Ok(NodeReply::Ok)
}

fn start_placement(
    vmm: &dyn Vmm,
    backup: Option<&BackupService>,
    id: Uuid,
    source: PlacementSource,
    lease: pp_vmm::PlacementLease,
    profile: Profile,
    check: CreateCheck<'_>,
) -> NodeReply {
    let retained = matches!(source, PlacementSource::RetainedDisk);
    let result = (|| -> Result<NodeReply, VmmError> {
        check.check()?;
        match vmm.prepare_placement(id, lease, retained)? {
            pp_vmm::PlacementPreparation::Ready(ready_at_ms) => {
                return Ok(NodeReply::HostedReady { ready_at_ms });
            }
            pp_vmm::PlacementPreparation::Stopped => return placement_stopped(vmm, id, None),
            pp_vmm::PlacementPreparation::Failed(failure) => {
                return placement_stopped(vmm, id, Some(failure));
            }
            pp_vmm::PlacementPreparation::New => {}
        }
        let launch = (|| -> Result<(), backup::RestoreError> {
            // A failed placement uses up its generation. Nothing happened yet, so the
            // same order can come again.
            if !wait_for_image(vmm, &machine_config(vmm, &profile)?, true, check)? {
                return Err(backup::RestoreError::NotStarted(
                    "the sandbox image is still being checked",
                ));
            }
            match source {
                PlacementSource::Snapshot {
                    id: snapshot,
                    generation,
                    hosted,
                } => {
                    let backup = backup.ok_or(BackupError::Disabled)?;
                    backup.restore_with_placement(
                        vmm,
                        id,
                        snapshot,
                        Some(&hosted),
                        profile,
                        check,
                        Some(backup::PlacementRestore { generation, lease }),
                    )
                }
                PlacementSource::RetainedDisk => {
                    let config = machine_config(vmm, &profile)?;
                    let (disk, layout) = vmm.stage_retained_placement(id)?;
                    check.check()?;
                    vmm.boot_placement_disk(id, &config, disk, &layout, lease, check)?;
                    Ok(())
                }
            }
        })();
        if launch.is_ok() && check.check().is_ok() {
            return vmm
                .finish_placement(id, true)
                .map(|ready_at_ms| NodeReply::HostedReady { ready_at_ms });
        }
        if let Err(error) = &launch
            && let Some(reason) = may_start_later(error)
            && !check.is_cancelled()
        {
            vmm.retry_placement(id, lease.generation)?;
            return Ok(NodeReply::PlacementWaits { reason });
        }
        if let Err(error) = &launch {
            tracing::warn!(sandbox=%id, ?error, "placement launch did not complete");
        }
        use backup::RestoreError;
        use pp_vmm::PlacementFailure;
        let failure = match launch {
            _ if check.is_cancelled() => PlacementFailure::Withdrawn,
            Ok(()) | Err(RestoreError::TooSlow) => PlacementFailure::DeadlineExceeded,
            Err(RestoreError::NotStarted(_)) => PlacementFailure::Backup(BackupError::Busy),
            Err(RestoreError::Backup(error)) => PlacementFailure::Backup(error),
            Err(RestoreError::DiskSizeMismatch) => PlacementFailure::DiskSizeMismatch,
            Err(RestoreError::Driver(VmmError::ImageNotInstalled(_) | VmmError::ImageUnusable)) => {
                PlacementFailure::ImageUnusable
            }
            Err(RestoreError::NewerPlacementSnapshot(id)) => PlacementFailure::NewerSnapshot(id),
            Err(RestoreError::UnreadablePlacementSnapshot(id)) => {
                PlacementFailure::UnreadableSnapshot(id)
            }
            Err(RestoreError::Driver(_)) => PlacementFailure::ReadinessFailed,
        };
        vmm.fail_placement(id, lease.generation, failure)?;
        placement_stopped(vmm, id, Some(failure))
    })();
    reply_for(result)
}

/// Why a start did not work this time, if the same order can work later.
fn may_start_later(error: &backup::RestoreError) -> Option<String> {
    use backup::RestoreError;
    Some(match error {
        RestoreError::NotStarted(reason) => (*reason).into(),
        RestoreError::Backup(BackupError::Busy) => "the backup storage is busy".into(),
        RestoreError::Backup(BackupError::Unavailable) => {
            "the backup storage failed or gave no answer in time".into()
        }
        RestoreError::Backup(BackupError::Capture) => "the disk could not be written".into(),
        RestoreError::Driver(error @ (VmmError::HostCapacity { .. } | VmmError::RoomBusy)) => {
            error.to_string()
        }
        _ => return None,
    })
}

/// Whether the check of the image ended in time. A short check is worth waiting for, but the
/// answer has to arrive before the caller's deadline, so at most half of that time.
/// An image that failed is not read again for a create.
fn wait_for_image(
    vmm: &dyn Vmm,
    config: &MachineConfig,
    hosted: bool,
    check: CreateCheck<'_>,
) -> Result<bool, VmmError> {
    let wait = if hosted {
        check
            .limit(IMAGE_CHECK_WAIT)
            .map_or(Duration::ZERO, |left| left / 2)
    } else {
        // A standalone request has no hosted retry loop.
        check.limit(NODE_REQUEST_TIMEOUT)?
    };
    match wait_for_image_until(vmm, config, check, Instant::now() + wait) {
        ImageCheck::Ready => Ok(true),
        ImageCheck::Checking => Ok(false),
        ImageCheck::Failed | ImageCheck::TimedOut => Err(VmmError::ImageUnusable),
    }
}

fn wait_for_image_until(
    vmm: &dyn Vmm,
    config: &MachineConfig,
    check: CreateCheck<'_>,
    end: Instant,
) -> ImageCheck {
    loop {
        match vmm.image_check(config) {
            ImageCheck::Checking if Instant::now() < end && check.check().is_ok() => {
                std::thread::sleep(Duration::from_millis(50));
            }
            state => return state,
        }
    }
}

fn placement_stopped(
    vmm: &dyn Vmm,
    id: Uuid,
    failure: Option<pp_vmm::PlacementFailure>,
) -> Result<NodeReply, VmmError> {
    use pp_vmm::PlacementFailure::*;
    let retained = match vmm.hosted_lease_status(id)? {
        LeaseStatus::Retired { .. } => true,
        LeaseStatus::Missing if vmm.confirm_hosted_disk_missing(id)? => false,
        _ => {
            return Err(VmmError::InvalidState {
                id,
                operation: "settle placement disk",
            });
        }
    };
    let reason = match failure {
        None => None,
        Some(NewerSnapshot(snapshot_id)) if !retained => {
            return Ok(NodeReply::PlacementNewerSnapshot { snapshot_id });
        }
        Some(UnreadableSnapshot(snapshot_id)) if !retained => {
            return Ok(NodeReply::PlacementUnreadableSnapshot { snapshot_id });
        }
        Some(NewerSnapshot(snapshot_id)) => Some(format!("newer_snapshot:{snapshot_id}")),
        Some(UnreadableSnapshot(snapshot_id)) => Some(format!("unreadable_snapshot:{snapshot_id}")),
        Some(Backup(error)) => Some(error.restore_reason().into()),
        Some(DiskSizeMismatch) => Some("restore_disk_size_mismatch".into()),
        Some(ImageUnusable) => Some("image_unusable".into()),
        Some(ReadinessFailed) => Some("readiness_failed".into()),
        Some(DeadlineExceeded) => Some("deadline_exceeded".into()),
        Some(Withdrawn) => Some("order_withdrawn".into()),
    };
    Ok(NodeReply::PlacementStopped { retained, reason })
}

fn measure_admission(
    vmm: &dyn Vmm,
    profile: &Profile,
    include_image: bool,
) -> Result<(Option<pp_api::hosted::AdmissionCapacity>, ImageCheck), VmmError> {
    let config = machine_config(vmm, profile)?;
    let warm_profile =
        matches!(profile.start, StartMode::Warm { .. }).then_some(profile.id.as_str());
    let mut image = vmm.image_check(&config);
    let report = vmm.admission_capacity(&config, warm_profile)?;
    if include_image {
        // The warm estimate can touch the files again, while a cold estimate
        // never looks at them. Recheck both before publishing available slots.
        let current = machine_config(vmm, profile)?;
        if current.image.agent_protocol != config.image.agent_protocol {
            return Err(VmmError::ImageUnusable);
        }
        let latest = vmm.image_check(&current);
        if latest != ImageCheck::Ready {
            image = latest;
        }
    }
    Ok((report, image))
}

pub(crate) fn machine_config(vmm: &dyn Vmm, profile: &Profile) -> Result<MachineConfig, VmmError> {
    profile.validate().map_err(driver_error)?;
    Ok(MachineConfig {
        placement: Some(profile.into()),
        image: vmm.prepare_image(&profile.guest)?,
        resources: profile.resources.clone(),
        max_per_node: Some(profile.admission.max_per_node),
        egress: profile.egress.clone(),
        readiness: profile.readiness.clone(),
    })
}

fn driver_error(error: impl std::fmt::Display) -> VmmError {
    VmmError::Driver(error.to_string())
}

#[cfg(test)]
pub(crate) mod lifecycle_tests;

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::{io::Read, os::unix::net::UnixListener, thread};

    #[test]
    fn older_node_capacity_reply_has_no_resource() {
        let reply = serde_json::from_str::<NodeReply>(
            r#"{"result":"host_capacity","value":{"limit":118,"current":118}}"#,
        )
        .unwrap();
        assert!(matches!(
            reply,
            NodeReply::HostCapacity {
                limit: 118,
                current: 118,
                resource: None,
            }
        ));
    }

    #[tokio::test]
    async fn a_resting_sandbox_says_when_the_next_disk_start_is_allowed() {
        let resting = |left| {
            let reply = reply_for(Err(VmmError::DiskStartResting { left }));
            serde_json::to_value(Envelope::new(reply)).unwrap()
        };
        let mut older = resting(Duration::ZERO);
        older["message"] = serde_json::json!({"result": "cold_wake_exhausted"});
        for (wire, seconds) in [
            (resting(Duration::from_millis(59_001)), "60"),
            (resting(Duration::from_secs(900)), "900"),
            (resting(Duration::ZERO), "1"),
            // A node that runs the version before has no pause to tell.
            (older, "60"),
        ] {
            let wire = serde_json::from_value(wire).unwrap();
            let Err(error) = NodeClient::decode_reply(wire) else {
                panic!("a failed start was accepted");
            };
            let response = axum::response::IntoResponse::into_response(
                crate::http_error::HttpError::from(crate::runtime::RuntimeError::Driver(error)),
            );
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(response.headers()["retry-after"], seconds);
        }
    }

    #[tokio::test]
    async fn a_sandbox_too_large_to_sleep_tells_the_client_why() {
        let reply = Envelope::new(reply_for(Err(VmmError::SleepTooSlow { mib: 16_400 })));
        let wire = serde_json::from_slice(&serde_json::to_vec(&reply).unwrap()).unwrap();
        let Err(error) = NodeClient::decode_reply(wire) else {
            panic!("a refused sleep was accepted");
        };
        let response = axum::response::IntoResponse::into_response(
            crate::http_error::HttpError::from(crate::runtime::RuntimeError::Driver(error)),
        );
        assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED);
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body = String::from_utf8_lossy(&body);
        assert!(body.contains("up to 16400 MiB"), "{body}");
    }

    #[test]
    fn slow_checkpoint_storage_reaches_the_client_as_retryable() {
        let reply = Envelope::new(reply_for(Err(VmmError::SleepStorageBusy)));
        let wire = serde_json::from_slice(&serde_json::to_vec(&reply).unwrap()).unwrap();
        let Err(error) = NodeClient::decode_reply(wire) else {
            panic!("storage pressure was accepted");
        };
        assert!(matches!(error, VmmError::SleepStorageBusy));
        let response = axum::response::IntoResponse::into_response(
            crate::http_error::HttpError::from(crate::runtime::RuntimeError::Driver(error)),
        );
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(response.headers().contains_key("retry-after"));
    }

    #[test]
    fn node_capacity_reply_decodes_the_reported_resource() {
        let reply = serde_json::from_value::<NodeReply>(serde_json::json!({
            "result": "host_capacity",
            "value": {"limit": 118, "current": 118, "resource": "file descriptors"}
        }))
        .unwrap();
        assert!(matches!(
            reply,
            NodeReply::HostCapacity {
                limit: 118,
                current: 118,
                resource: Some(resource),
            } if resource == "file descriptors"
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn node_client_reuses_a_verified_socket_and_reconnects_when_it_closes() {
        use axum::serve::ListenerExt;
        use std::sync::atomic::AtomicUsize;
        use tokio::{net::UnixListener, sync::oneshot, task::spawn_blocking};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node.sock");
        let uid = unsafe { libc::geteuid() };
        let token = "synthetic-test-token";
        let mut client = NodeClient::new(path.clone(), uid, token.into()).unwrap();

        for _ in 0..2 {
            let accepts = Arc::new(AtomicUsize::new(0));
            let connections = accepts.clone();
            let listener = UnixListener::bind(&path).unwrap().tap_io(move |_| {
                connections.fetch_add(1, Ordering::Relaxed);
            });
            let (stop, shutdown) = oneshot::channel::<()>();
            let server = tokio::spawn(async move {
                axum::serve(
                    listener,
                    node_router(
                        pp_vmm::FakeVmm::default(),
                        RuntimeToken::new(token).unwrap(),
                    ),
                )
                .with_graceful_shutdown(async {
                    let _ = shutdown.await;
                })
                .await
                .unwrap();
            });
            client = spawn_blocking(move || {
                for _ in 0..2 {
                    assert!(matches!(
                        client.call(NodeRequest::Describe).unwrap(),
                        NodeReply::Capabilities(_)
                    ));
                }
                client
            })
            .await
            .unwrap();
            assert_eq!(accepts.load(Ordering::Relaxed), 1);
            stop.send(()).unwrap();
            tokio::time::timeout(Duration::from_secs(3), server)
                .await
                .unwrap()
                .unwrap();
            std::fs::remove_file(&path).unwrap();
        }
    }

    #[test]
    fn node_client_writes_nothing_when_peer_uid_does_not_match() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node.sock");
        let socket = UnixListener::bind(&path).unwrap();
        let fixture = thread::spawn(move || {
            let (mut stream, _) = socket.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            assert_eq!(stream.read(&mut [0]).unwrap(), 0);
        });
        let wrong_uid = unsafe { libc::geteuid() }.wrapping_add(1);
        let client = NodeClient::new(path, wrong_uid, "synthetic-test-token".into()).unwrap();
        let error = client.call(NodeRequest::Describe).err().unwrap();
        assert!(
            error.to_string().contains("unexpected node socket UID"),
            "{error}"
        );
        fixture.join().unwrap();
    }
}
