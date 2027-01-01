//! Closing, emptying and retiring a server with real sandboxes. The node runs
//! in its own process so a test can kill it at any point.
#![cfg(target_os = "linux")]

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use pp_api::elastic::{self, Admission, BlockReason, ReceiptResult};
use pp_server::{
    BackupService, DataTrust, ElasticSwitch, HostedDataCredentials, HostedManagementCredentials,
    HostedOptions, NodeClient, RuntimeToken, hosted_routers_with_elastic, node_router_with_backup,
};
use pp_store::Store;
use pp_vmm::firecracker::{DiskBudget, Firecracker, HostLimits};
use ring::{
    rand::SystemRandom,
    signature::{ECDSA_P256_SHA256_FIXED, ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair},
};
use serde_json::{Value, json};
use std::{
    env, fs,
    num::{NonZeroU16, NonZeroU32, NonZeroUsize},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::{Child, Command},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tower::ServiceExt;
use uuid::Uuid;

const NODE: &str = "kvm-elastic-node";
const SLOTS: NonZeroU32 = NonZeroU32::new(10).unwrap();
const STATUS: &str = "/hosted/v1/elastic";

/// What a node reports for a sandbox that it has.
const ON_DISK: [BlockReason; 5] = [
    BlockReason::Awake,
    BlockReason::Sleeping,
    BlockReason::Stopped,
    BlockReason::Deleting,
    BlockReason::LocalDisk,
];

fn required(name: &str) -> PathBuf {
    PathBuf::from(env::var_os(name).unwrap_or_else(|| panic!("{name} is not set")))
}

/// The node process. Tests start it through this same test binary.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "started by the other tests in this file"]
async fn node_process() {
    let Some(work) = env::var_os("PP_ELASTIC_NODE_WORK").map(PathBuf::from) else {
        return;
    };
    tracing_subscriber::fmt().with_ansi(false).init();
    let directory = required("PP_WARM_POOL_TEST_DIR");
    let binary = required("PP_WARM_POOL_TEST_FIRECRACKER");
    let volume = directory.join("s");
    pp_vmm::firecracker::fence_node_startup_networks(&volume, &binary, SLOTS.get()).unwrap();
    let mut vmm = Firecracker::open(
        &directory.join("assets"),
        &work.join("state"),
        &volume,
        &work.join("db"),
        &required("PP_WARM_POOL_TEST_JAILER"),
        &binary,
        HostLimits {
            max_sandboxes: SLOTS,
            oversubscription: Default::default(),
            memory_reserve_mib: 0,
            disk_reserve_mib: 0,
            disk_budget: DiskBudget {
                bandwidth_mib_per_sec: NonZeroU32::new(500).unwrap(),
                read_mib_per_sec: None,
                write_mib_per_sec: None,
                read_iops: None,
                write_iops: None,
                burst_credit_mib: 3072,
                peak_mib_per_sec: None,
                ops_per_sec: None,
                active_sandboxes: SLOTS,
                max_weight_vcpus: NonZeroU16::MIN,
            },
            network_setup_concurrency: NonZeroUsize::new(2).unwrap(),
        },
    )
    .unwrap();
    vmm.set_sleep_options(true, 1);
    let vmm = Arc::new(vmm);
    let _reaper = vmm.start_exit_reaper().unwrap();
    vmm.prepare_warm_profiles(&profiles(&work)).unwrap();
    // Only the tests that start a local S3 server set these variables.
    let mib = 1024 * 1024;
    let backup = BackupService::load(&work.join("state"), 1000 * mib, 1000 * mib).await;
    let router = node_router_with_backup(vmm, RuntimeToken::new(NODE).unwrap(), backup);
    let socket = work.join("n.sock");
    let _ = fs::remove_file(&socket);
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    axum::serve(listener, router).await.unwrap();
}

fn profiles(work: &Path) -> Vec<pp_profile::Profile> {
    serde_json::from_slice(&fs::read(work.join("profiles.json")).unwrap()).unwrap()
}

/// The previous runtime's background work can hold the lock for a moment.
fn open_store(path: &Path) -> Store {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match Store::open(path, "local") {
            Ok(store) => return store,
            Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            Err(error) => panic!("{error}"),
        }
    }
}

struct Key(EcdsaKeyPair, Vec<u8>);

impl Key {
    fn new() -> Self {
        let random = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &random)
            .unwrap()
            .as_ref()
            .to_vec();
        let key =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &pkcs8, &random).unwrap();
        Self(key, pkcs8)
    }

    fn jwk(&self) -> pp_api::hosted::PublicJwk {
        let point = self.0.public_key().as_ref();
        pp_api::hosted::PublicJwk {
            kty: "EC".into(),
            crv: "P-256".into(),
            x: B64.encode(&point[1..33]),
            y: B64.encode(&point[33..]),
        }
    }

    fn sign(&self, typ: &str, kid: &str, claims: &Value) -> String {
        let head = json!({"alg": "ES256", "typ": typ, "kid": kid}).to_string();
        let input = format!("{}.{}", B64.encode(head), B64.encode(claims.to_string()));
        let signature = self.0.sign(&SystemRandom::new(), input.as_bytes()).unwrap();
        format!("{input}.{}", B64.encode(signature.as_ref()))
    }
}

/// Sends one request and returns the whole answer, or nothing if the
/// connection ended first.
async fn exchange(
    mut stream: impl AsyncRead + AsyncWrite + Unpin,
    method: &str,
    path: &str,
    bearer: &str,
    body: &[u8],
) -> Option<(StatusCode, Vec<u8>)> {
    let head = format!(
        "{method} {path} HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\
         authorization: {bearer}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await.ok()?;
    stream.write_all(body).await.ok()?;
    let mut answer = Vec::new();
    stream.read_to_end(&mut answer).await.ok()?;
    let end = answer.windows(4).position(|part| part == b"\r\n\r\n")?;
    let head = String::from_utf8_lossy(&answer[..end]).to_lowercase();
    let status = head.split(' ').nth(1)?.parse::<u16>().ok()?;
    let length = head
        .lines()
        .find_map(|line| line.strip_prefix("content-length: "))?;
    let body = answer.split_off(end + 4);
    (length.parse() == Ok(body.len())).then(|| (StatusCode::from_u16(status).unwrap(), body))
}

/// What happens to the next request that asks the node to stop taking work.
#[derive(Clone, Copy, Debug)]
enum Fault {
    /// The node dies before it reads the request.
    KillBefore,
    /// The node stops taking work, and the runtime never hears of it.
    LoseReply,
    /// The node dies after its answer, and before the runtime commits.
    KillAfter,
}

/// Passes requests from the runtime to the real node, and stops at the step
/// between the node's answer and the runtime's commit.
#[derive(Default)]
struct Relay {
    fault: Mutex<Option<Fault>>,
    node: Mutex<u32>,
    placement: bool,
}

impl Relay {
    fn kill(&self) {
        let node = self.node.lock().unwrap().to_string();
        assert!(
            Command::new("kill")
                .args(["-9", &node])
                .status()
                .unwrap()
                .success()
        );
    }

    fn listen(self: &Arc<Self>, work: &Path) {
        let listener = tokio::net::UnixListener::bind(work.join("relay.sock")).unwrap();
        let (relay, socket) = (Arc::clone(self), work.join("n.sock"));
        let app = Router::new().fallback(move |request: Request<Body>| {
            let (relay, socket) = (Arc::clone(&relay), socket.clone());
            async move {
                let bearer = request.headers()["authorization"]
                    .to_str()
                    .unwrap()
                    .to_owned();
                let path = request.uri().path().to_owned();
                let body = to_bytes(request.into_body(), usize::MAX).await.unwrap();
                let operation = if relay.placement {
                    "start_placement"
                } else {
                    "retirement_lock"
                };
                let matches = serde_json::from_slice::<Value>(&body)
                    .is_ok_and(|body| body["message"]["operation"] == operation);
                let fault = matches
                    .then(|| relay.fault.lock().unwrap().take())
                    .flatten();
                if matches!(fault, Some(Fault::KillBefore)) {
                    relay.kill();
                }
                let answer = match tokio::net::UnixStream::connect(&socket).await {
                    Ok(stream) => exchange(stream, "POST", &path, &bearer, &body).await,
                    Err(_) => None,
                };
                if matches!(fault, Some(Fault::KillAfter)) {
                    relay.kill();
                }
                match (fault, answer) {
                    (Some(Fault::LoseReply), answer) => {
                        assert!(answer.is_some());
                        (StatusCode::BAD_GATEWAY, Vec::new())
                    }
                    (_, answer) => answer.unwrap_or((StatusCode::BAD_GATEWAY, Vec::new())),
                }
            }
        });
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    }
}

struct Server {
    app: Router,
    standalone: Router,
    node: Child,
    /// The runtime reaches the node through this when a test sets it.
    relay: Option<Arc<Relay>>,
    root: Key,
    signer: Key,
    session: Key,
    deadline_ms: Option<u64>,
    operations: u32,
    directory: PathBuf,
    work: tempfile::TempDir,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.node.kill();
        let _ = self.node.wait();
        // A failed test leaves its VMs to the outer process namespace.
    }
}

#[derive(Clone)]
struct Client(Router);

impl Client {
    async fn call(&self, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
        let bearer = match path {
            "/hosted/v1/sandboxes/delete" => "delete",
            "/hosted/v1/signer-set" => "signers",
            path if path.starts_with("/v0/") => "standalone",
            _ => "lifecycle",
        };
        let response = self
            .0
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .header("authorization", format!("Bearer {bearer}"))
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// Like a real client, tries again while the node still checks its image after a start.
    async fn create(&self, seconds: u32) -> Value {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let operation = Uuid::new_v4();
            let (_, answer) = self
                .call(
                    "POST",
                    "/hosted/v1/sandboxes",
                    json!({"attempt": {"account_id": "account", "host_id": "host",
                            "attempt_key": operation, "operation_id": operation},
                        "budget": budget(60_000), "profile_id": "agent", "profile_revision": "rev-1",
                        "metadata": {}, "timeout_seconds": seconds}),
                )
                .await;
            let checking = answer["message"]
                .as_str()
                .is_some_and(|message| message.contains("still checking its sandbox image"));
            if !checking || Instant::now() > deadline {
                return answer;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    async fn ready(&self) -> Value {
        self.ready_for(1800).await
    }

    async fn ready_for(&self, seconds: u32) -> Value {
        let created = self.create(seconds).await;
        assert_eq!(created["state"], "ready", "{created}");
        created["sandbox"]["target"].clone()
    }

    async fn sleep(&self, target: &Value) -> (StatusCode, Value) {
        self.call(
            "POST",
            "/hosted/v1/sandboxes/sleep",
            json!({"target": target}),
        )
        .await
    }

    async fn asleep(&self, target: &Value) {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let (status, body) = self.sleep(target).await;
            if status == StatusCode::OK {
                return;
            }
            assert!(Instant::now() < deadline, "sleep: {status} {body}");
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    async fn wake(&self, target: &Value) -> (StatusCode, Value) {
        self.call(
            "POST",
            "/hosted/v1/sandboxes/wake",
            json!({"target": target}),
        )
        .await
    }

    async fn delete(&self, target: &Value) -> (StatusCode, Value) {
        self.call(
            "POST",
            "/hosted/v1/sandboxes/delete",
            json!({"target": target, "operation_id": format!("delete-{}", Uuid::new_v4()),
                "originating_key_id": "signer", "budget": budget(30_000)}),
        )
        .await
    }

    async fn deleted(&self, target: &Value) {
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            let (status, body) = self.delete(target).await;
            if status == StatusCode::OK && body["state"] == "absent" {
                return;
            }
            assert!(Instant::now() < deadline, "delete: {status} {body}");
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    async fn extend(&self, target: &Value, expires_at: &str) -> (StatusCode, Value) {
        let (_, sandbox) = self
            .call(
                "POST",
                "/hosted/v1/sandboxes/get",
                json!({"target": target}),
            )
            .await;
        self.call(
            "PATCH",
            "/hosted/v1/sandboxes",
            json!({"target": target, "budget": budget(10_000),
                "mutation_id": format!("extend-{}", Uuid::new_v4()),
                "expected_revision": sandbox["revision"], "expires_at": expires_at}),
        )
        .await
    }

    async fn snapshot(
        &self,
        action: &str,
        target: &Value,
        id: Option<&Value>,
    ) -> (StatusCode, Value) {
        let mut query = json!({"account_id": "account", "host_id": "host",
            "sandbox_id": target["sandbox_id"]});
        if let Some(id) = id {
            query["snapshot_id"] = id.clone();
        }
        self.call("POST", &format!("/hosted/v1/snapshots/{action}"), query)
            .await
    }

    /// Starts a backup and returns its ID once the node has accepted it.
    /// The node uploads one at a time and refuses others until it is done.
    async fn capture(&self, target: &Value) -> Value {
        let deadline = Instant::now() + Duration::from_secs(300);
        loop {
            let (status, body) = self.snapshot("capture", target, None).await;
            if status == StatusCode::OK {
                return body["id"].clone();
            }
            assert!(Instant::now() < deadline, "capture: {status} {body}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    async fn status(&self) -> elastic::Status {
        let (status, body) = self.call("GET", STATUS, json!({})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        serde_json::from_value(body).unwrap()
    }

    /// Asks for a receipt of the current epoch and verifies it like a caller.
    async fn receipt(&self) -> elastic::Receipt {
        let status = self.status().await;
        let nonce = Uuid::new_v4().to_string();
        let (code, body) = self
            .call(
                "POST",
                "/hosted/v1/elastic/inventory",
                json!({"account_id": "account", "host_id": "host", "boot_id": status.boot_id,
                    "epoch": status.state.epoch, "nonce": nonce, "budget": budget(20_000)}),
            )
            .await;
        assert_eq!(code, StatusCode::OK, "{body}");
        let token = body["receipt"].as_str().unwrap();
        let (input, signature) = token.rsplit_once('.').unwrap();
        let mut key = vec![4];
        key.extend(B64.decode(&status.receipt_key.public_jwk.x).unwrap());
        key.extend(B64.decode(&status.receipt_key.public_jwk.y).unwrap());
        ring::signature::UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, key)
            .verify(input.as_bytes(), &B64.decode(signature).unwrap())
            .unwrap();
        let claims = B64.decode(input.split_once('.').unwrap().1).unwrap();
        let receipt: elastic::Receipt = serde_json::from_slice(&claims).unwrap();
        assert_eq!(receipt.nonce, nonce);
        assert_eq!(receipt.runtime_instance, status.runtime_instance);
        assert_eq!(
            receipt.result == ReceiptResult::Empty,
            receipt.blockers.is_empty()
        );
        receipt
    }
}

fn enrollment() -> Value {
    json!({
        "account_id": "account", "host_id": "host",
        "data_origin": "https://host.example.test", "trust_root_id": "root",
        "profiles": {"agent": {"revision": "rev-1",
            "lease": {"default_seconds": 1800, "maximum_seconds": 86400}}}
    })
}

fn budget(ms: u64) -> Value {
    json!({"deadline_ms": pp_vmm::unix_millis().unwrap() + ms, "remaining_ms": ms})
}

fn reasons(receipt: &elastic::Receipt) -> Vec<BlockReason> {
    receipt.blockers.iter().map(|item| item.reason).collect()
}

impl Server {
    async fn start(warm: bool) -> Self {
        let directory = required("PP_WARM_POOL_TEST_DIR");
        let work = tempfile::Builder::new()
            .prefix("el-")
            .tempdir_in(&directory)
            .unwrap();
        for name in ["db", "state"] {
            fs::create_dir(work.path().join(name)).unwrap();
        }
        let mut agent = pp_profile::built_in_profiles()
            .unwrap()
            .into_iter()
            .find(|profile| profile.id == "agent")
            .unwrap();
        agent.resources.memory_mb = 256_u32.try_into().unwrap();
        agent.admission.max_per_node = SLOTS;
        agent.start = if warm {
            pp_profile::StartMode::Warm {
                pool_size: Some(1),
                warmup: vec![vec!["/bin/true".into()]],
            }
        } else {
            pp_profile::StartMode::Cold
        };
        fs::write(
            work.path().join("profiles.json"),
            serde_json::to_vec(&[agent]).unwrap(),
        )
        .unwrap();
        let node = Self::spawn_node(work.path());
        let mut server = Self {
            app: Router::new(),
            standalone: Router::new(),
            node,
            relay: None,
            root: Key::new(),
            signer: Key::new(),
            session: Key::new(),
            deadline_ms: None,
            operations: 0,
            directory,
            work,
        };
        server.wait_for_node().await;
        server.restart_runtime().await;
        let set = server.root.sign(
            "pp-signers+jwt",
            "root",
            &json!({"account_id": "account", "root_id": "root", "version": 1,
                "signers": [{"kid": "signer", "public_jwk": server.signer.jwk()}]}),
        );
        let client = server.client();
        let (status, body) = client
            .call(
                "PUT",
                "/hosted/v1/signer-set",
                json!({"account_id": "account", "host_id": "host", "signed_set": set}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = client
            .call(
                "PUT",
                "/hosted/v1/sleep-policy",
                json!({"account_id": "account", "host_id": "host", "profile_id": "agent",
                    "policy": {"enabled": true, "idle_seconds": 3600, "allow_background": true,
                        "allow_connections": false, "max_sleep_seconds": 86400}}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        server
    }

    fn spawn_node(work: &Path) -> Child {
        Command::new(env::current_exe().unwrap())
            .args(["--ignored", "--exact", "node_process", "--nocapture"])
            .env("PP_ELASTIC_NODE_WORK", work)
            .spawn()
            .unwrap()
    }

    async fn wait_for_node(&mut self) {
        let socket = self.work.path().join("n.sock");
        let deadline = Instant::now() + Duration::from_secs(120);
        while tokio::net::UnixStream::connect(&socket).await.is_err() {
            assert!(
                self.node.try_wait().unwrap().is_none(),
                "the node process stopped"
            );
            assert!(Instant::now() < deadline, "the node did not start");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn kill_node(&mut self) {
        self.node.kill().unwrap();
        self.node.wait().unwrap();
    }

    /// A network command that the killed node was running keeps the host lock until it
    /// ends, and a new node is refused until then. systemd tries again every 2 seconds.
    /// This starts the node in the first moment in which it can work.
    async fn start_node(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(30);
        let host = fs::File::open("/run/paperplanes-host").unwrap();
        while host.try_lock().is_err() {
            assert!(Instant::now() < deadline, "the host lock stayed taken");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        drop(host);
        self.node = Self::spawn_node(self.work.path());
        if let Some(relay) = &self.relay {
            *relay.node.lock().unwrap() = self.node.id();
        }
        self.wait_for_node().await;
    }

    async fn restart_runtime(&mut self) {
        (self.app, self.standalone) = (Router::new(), Router::new());
        let work = self.work.path().to_path_buf();
        let trust = DataTrust {
            bootstrap_issuer: "https://paperplanes.sh".into(),
            root: self.root.jwk(),
            session_issuer: "https://host.example.test".into(),
            session_kid: "local-session".into(),
            session_key_pkcs8: self.session.1.clone(),
        };
        let switch = ElasticSwitch {
            enabled: true,
            lease_deadline_ms: self.deadline_ms,
        };
        let socket = if self.relay.is_some() {
            "relay.sock"
        } else {
            "n.sock"
        };
        let routers = tokio::task::spawn_blocking(move || {
            let store = open_store(&work.join("runtime.sqlite"));
            let socket = work.join(socket);
            let uid = fs::metadata(&socket).unwrap().uid();
            hosted_routers_with_elastic(
                store,
                RuntimeToken::new("standalone").unwrap(),
                &profiles(&work),
                Some(NodeClient::new(socket, uid, NODE.into()).unwrap()),
                SLOTS,
                HostedOptions {
                    enrollment: serde_json::from_value(enrollment()).unwrap(),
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
        .unwrap();
        self.app = routers.management;
        self.standalone = routers.standalone;
    }

    /// Only an operator can protect a sandbox, so this edits the record while
    /// the runtime is stopped. The runtime hides protected records, so removing
    /// the label starts from the record returned here.
    async fn set_protected(
        &mut self,
        target: &Value,
        saved: Option<pp_store::HostedRecord>,
    ) -> pp_store::HostedRecord {
        (self.app, self.standalone) = (Router::new(), Router::new());
        let path = self.work.path().join("runtime.sqlite");
        let target: pp_api::hosted::Target = serde_json::from_value(target.clone()).unwrap();
        let record = tokio::task::spawn_blocking(move || {
            let mut store = open_store(&path);
            let protect = saved.is_none();
            let mut record =
                saved.unwrap_or_else(|| store.hosted_record(&target).unwrap().unwrap());
            let metadata = &mut record.sandbox.metadata;
            if protect {
                metadata.insert("ppr.ignore".into(), "true".into());
            } else {
                metadata.remove("ppr.ignore");
            }
            let mutation = pp_store::HostedMutation {
                account_id: "account",
                host_id: "host",
                purpose: "test",
                resource: &target.sandbox_id.to_string(),
                id: if protect { "protect" } else { "release" },
                fingerprint: b"test",
            };
            store
                .save_hosted_patch(mutation, &json!({}), Some(&record))
                .unwrap();
            record
        })
        .await
        .unwrap();
        self.restart_runtime().await;
        record
    }

    fn client(&self) -> Client {
        Client(self.app.clone())
    }

    async fn order(&mut self, action: &str, mut order: Value) -> elastic::Outcome {
        self.operations += 1;
        order["operation_id"] = json!(format!("{action}-{}", self.operations));
        let client = self.client();
        let now = pp_vmm::unix_millis().unwrap() / 1000;
        let signed = self.signer.sign(
            &format!("pp-elastic-{action}+jwt"),
            "signer",
            &json!({"iss": "https://paperplanes.sh", "aud": elastic::ORDER_AUDIENCE, "iat": now,
                "exp": now + 240, "account_id": "account", "host_id": "host",
                "boot_id": client.status().await.boot_id, "order": order}),
        );
        let (status, body) = client
            .call(
                "POST",
                &format!("{STATUS}/{action}"),
                json!({"signed_order": signed, "budget": budget(30_000)}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{action}: {body}");
        serde_json::from_value(body).unwrap()
    }

    async fn set(&mut self, action: &str) -> elastic::Outcome {
        let epoch = self.client().status().await.state.epoch;
        self.order(action, json!({"epoch": epoch})).await
    }

    async fn open(&mut self) {
        let outcome = self.set("open").await;
        assert!(
            matches!(&outcome, elastic::Outcome::Applied { state, .. }
                if state.admission == Admission::Open),
            "{outcome:?}"
        );
    }

    async fn close(&mut self) {
        let outcome = self.set("close").await;
        assert!(
            matches!(&outcome, elastic::Outcome::Applied { state, .. }
                if state.admission == Admission::Closed),
            "{outcome:?}"
        );
    }

    async fn retire(&mut self, receipt: &elastic::Receipt) -> elastic::Outcome {
        self.order(
            "retire",
            json!({"epoch": receipt.epoch,
                "receipt": {"nonce": receipt.nonce, "sequence": receipt.sequence}}),
        )
        .await
    }

    async fn refuses_to_retire(&mut self, receipt: &elastic::Receipt, expected: elastic::Refusal) {
        let outcome = self.retire(receipt).await;
        assert!(
            matches!(&outcome, elastic::Outcome::Refused { reason, .. } if *reason == expected),
            "{outcome:?}"
        );
    }

    /// Asks the node itself, so that no check in the runtime comes first.
    async fn ask_node(&self, message: Value) -> Value {
        let stream = tokio::net::UnixStream::connect(self.work.path().join("n.sock"))
            .await
            .unwrap();
        let body = json!({"node_protocol_version": pp_api::NODE_PROTOCOL_VERSION,
            "message": message});
        let bearer = format!("Bearer {NODE}");
        let (status, body) = exchange(
            stream,
            "POST",
            "/node",
            &bearer,
            body.to_string().as_bytes(),
        )
        .await
        .unwrap();
        assert_eq!(status, StatusCode::OK);
        serde_json::from_slice::<Value>(&body).unwrap()["message"].clone()
    }

    async fn node_takes_work(&self) -> bool {
        let wake = json!({"operation": "wake", "id": Uuid::new_v4(), "allow_memory_loss": false});
        let answer = self.ask_node(wake).await.to_string();
        !answer.contains("being retired")
    }

    /// The node's own list of backups that have not ended.
    fn accepted_backups(&self) -> Vec<PathBuf> {
        fs::read_dir(self.work.path().join("state/backup-checks/accepted")).map_or_else(
            |_| Vec::new(),
            |entries| entries.map(|entry| entry.unwrap().path()).collect(),
        )
    }

    /// Everything on the volume that could belong to a sandbox, found without
    /// the code under test. A test without a warm pool expects none at the end.
    fn sandbox_files(&self) -> Vec<PathBuf> {
        let volume = self.directory.join("s");
        let list = |directory: PathBuf| -> Vec<PathBuf> {
            fs::read_dir(directory).map_or_else(
                |_| Vec::new(),
                |entries| entries.map(|entry| entry.unwrap().path()).collect(),
            )
        };
        let mut found = list(volume.join("retained"));
        found.extend(list(volume.join("snapshots")));
        for build in list(volume.join("jails")) {
            found.extend(list(build));
        }
        found
    }

    /// A receipt taken at any moment must never call a server empty while a
    /// sandbox still has files on it.
    async fn checked_receipt(&self) -> elastic::Receipt {
        let before = self.sandbox_files();
        let receipt = self.client().receipt().await;
        if receipt.blockers.is_empty() {
            let after = self.sandbox_files();
            assert!(
                after.is_empty(),
                "an empty receipt with files on disk: before {before:?}, after {after:?}"
            );
            assert_eq!(self.accepted_backups(), Vec::<PathBuf>::new());
        }
        receipt
    }

    /// The census says `sleeping` already while the memory is being saved.
    fn memory_saved(&self) -> bool {
        self.sandbox_files().iter().any(|path| {
            fs::read(path.join("sleep.json"))
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                .is_some_and(|journal| journal["phase"] == "asleep")
        })
    }

    async fn becomes_empty(&self) -> elastic::Receipt {
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            let receipt = self.checked_receipt().await;
            if receipt.blockers.is_empty() {
                return receipt;
            }
            assert!(
                Instant::now() < deadline,
                "still blocked by {:?}; files {:?}",
                receipt.blockers,
                self.sandbox_files()
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// Every sandbox the catalog still lists, in any state.
    async fn listed(&self) -> Vec<Value> {
        let (status, body) = self
            .client()
            .call(
                "POST",
                "/hosted/v1/sandboxes/list",
                json!({"account_id": "account", "host_id": "host", "limit": 100}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["items"]
            .as_array()
            .unwrap_or_else(|| panic!("{body}"))
            .iter()
            .filter(|sandbox| sandbox["state"] != "deleted")
            .map(|sandbox| sandbox["target"].clone())
            .collect()
    }

    async fn delete_all(&self) {
        for target in self.listed().await {
            self.client().deleted(&target).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Firecracker, KVM and the isolated root-owned warm pool fixture"]
async fn closing_races_with_creates_wakes_and_deletes() {
    let mut server = Server::start(false).await;
    let status = server.client().status().await;
    assert_eq!(status.state.admission, Admission::Verifying);
    assert_eq!(server.client().create(60).await["reason"], "draining");
    server.open().await;

    for round in 0..3_u64 {
        let client = server.client();
        let (sleeper, doomed) = tokio::join!(client.ready(), client.ready());
        client.asleep(&sleeper).await;
        let creates: Vec<_> = (0..3)
            .map(|index| {
                let client = client.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(index * 40 * round)).await;
                    client.create(1800).await
                })
            })
            .collect();
        let wake = tokio::spawn({
            let (client, sleeper) = (client.clone(), sleeper.clone());
            async move { client.wake(&sleeper).await }
        });
        let delete = tokio::spawn({
            let (client, doomed) = (client.clone(), doomed.clone());
            async move { client.deleted(&doomed).await }
        });
        tokio::time::sleep(Duration::from_millis(30 * round)).await;
        server.close().await;
        while !(wake.is_finished()
            && delete.is_finished()
            && creates.iter().all(|c| c.is_finished()))
        {
            // The sleeping sandbox is never deleted, so nothing may say empty.
            assert!(!reasons(&server.checked_receipt().await).is_empty());
        }
        let (status, woken) = wake.await.unwrap();
        assert_eq!(status, StatusCode::OK, "{woken}");
        assert_eq!(woken["memory_restored"], true, "{woken}");
        delete.await.unwrap();
        let mut accepted = 1;
        let mut full = false;
        for create in creates {
            let outcome = create.await.unwrap();
            match (outcome["state"].as_str(), outcome["reason"].as_str()) {
                (Some("ready"), _) => accepted += 1,
                // Refused before anything was made. A slow disk can use up the budget.
                (Some("rejected"), Some("draining" | "deadline_exceeded")) => {}
                (Some("rejected"), Some("capacity")) => full = true,
                _ => panic!("{outcome}"),
            }
        }
        // A small test disk holds the first two sandboxes and one of the creates.
        assert!(!full || accepted > 1);
        assert_eq!(server.listed().await.len(), accepted);
        assert_eq!(client.create(60).await["reason"], "draining");

        // Existing sandboxes can still sleep and wake while the server is closed.
        client.asleep(&sleeper).await;
        assert!(reasons(&server.checked_receipt().await).contains(&BlockReason::Sleeping));
        assert_eq!(client.wake(&sleeper).await.0, StatusCode::OK);
        assert!(reasons(&server.checked_receipt().await).contains(&BlockReason::Awake));
        if round < 2 {
            server.delete_all().await;
            server.open().await;
        }
    }

    let blocked = server.checked_receipt().await;
    server
        .refuses_to_retire(&blocked, elastic::Refusal::ReceiptStale)
        .await;
    server.delete_all().await;
    let empty = server.becomes_empty().await;
    let outcome = server.retire(&empty).await;
    assert!(
        matches!(&outcome, elastic::Outcome::Applied { state, .. }
            if state.admission == Admission::Retiring),
        "{outcome:?}"
    );
    server.kill_node();
    server.start_node().await;
    server.restart_runtime().await;
    let outcome = server.set("open").await;
    assert!(
        matches!(
            outcome,
            elastic::Outcome::Refused {
                reason: elastic::Refusal::Retiring,
                ..
            }
        ),
        "{outcome:?}"
    );
    assert_eq!(server.client().create(60).await["reason"], "draining");
    assert!(server.checked_receipt().await.blockers.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Firecracker, KVM and the isolated root-owned warm pool fixture"]
async fn killing_the_node_at_any_step_never_hides_a_sandbox() {
    let mut server = Server::start(false).await;
    server.open().await;
    for step in ["create", "sleep", "wake", "delete"] {
        for delay_ms in [0, 15, 60, 200, 600] {
            let client = server.client();
            let target = if step == "create" {
                Value::Null
            } else {
                client.ready().await
            };
            if step == "wake" {
                client.asleep(&target).await;
            }
            let running = tokio::spawn({
                let (client, target) = (client.clone(), target.clone());
                async move {
                    match step {
                        "create" => client.create(1800).await,
                        "sleep" => client.sleep(&target).await.1,
                        "wake" => client.wake(&target).await.1,
                        _ => client.delete(&target).await.1,
                    }
                }
            });
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            server.kill_node();
            server.close().await;
            let down = server.checked_receipt().await;
            assert_eq!(down.node_instance, None);
            assert!(reasons(&down).contains(&BlockReason::InventoryUnavailable));
            let answer = running.await.unwrap();
            drop(client);

            server.start_node().await;
            let before = server.sandbox_files();
            let receipt = server.checked_receipt().await;
            let after = server.sandbox_files();
            let has_files = before.iter().any(|path| after.contains(path));
            eprintln!(
                "{step} killed after {delay_ms} ms: {answer}; files {has_files}; {:?}",
                receipt.blockers
            );
            // The API's own record also blocks here, with its lease. The node has to
            // name what is on its disk as well.
            assert!(
                !has_files
                    || reasons(&receipt)
                        .iter()
                        .any(|reason| ON_DISK.contains(reason)),
                "the node did not report {after:?}: {:?}",
                receipt.blockers
            );
            if delay_ms == 60 {
                server.restart_runtime().await;
                server.checked_receipt().await;
            }
            server.delete_all().await;
            server.becomes_empty().await;
            server.open().await;
        }
    }
}

/// A network command that hangs keeps the host lock, so no new node can start. Even
/// a server that has nothing must then count as unknown and not as empty.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Firecracker, KVM and the isolated root-owned warm pool fixture"]
async fn a_server_is_unknown_while_a_left_over_command_blocks_its_node() {
    let mut server = Server::start(false).await;
    server.open().await;
    server.close().await;
    let empty = server.becomes_empty().await;
    server.kill_node();

    // `flock` keeps the lock like a command that the killed node had started.
    let mut hanging = Command::new("flock")
        .args(["--no-fork", "/run/paperplanes-host", "sleep", "600"])
        .spawn()
        .unwrap();
    let host = fs::File::open("/run/paperplanes-host").unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while host.try_lock().is_ok() {
        host.unlock().unwrap();
        assert!(
            Instant::now() < deadline,
            "the command did not take the lock"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    for _ in 0..3 {
        let refused = Command::new(env::current_exe().unwrap())
            .args(["--ignored", "--exact", "node_process", "--nocapture"])
            .env("PP_ELASTIC_NODE_WORK", server.work.path())
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&refused.stderr);
        assert!(!refused.status.success());
        assert!(
            said.contains("another node holds the host network lock"),
            "{said}"
        );
    }

    let unknown = [BlockReason::InventoryUnavailable];
    assert_eq!(reasons(&server.checked_receipt().await), unknown);
    // systemd keeps the socket open without a node. A request then gets no answer.
    let socket = server.work.path().join("n.sock");
    fs::remove_file(&socket).unwrap();
    let silent = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    assert_eq!(reasons(&server.checked_receipt().await), unknown);
    let refused = server.retire(&empty).await;
    assert!(
        matches!(refused, elastic::Outcome::Refused { .. }),
        "{refused:?}"
    );
    drop(silent);
    fs::remove_file(&socket).unwrap();

    hanging.kill().unwrap();
    hanging.wait().unwrap();
    server.start_node().await;
    server.becomes_empty().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Firecracker, KVM and the isolated root-owned warm pool fixture"]
async fn receipts_do_not_outlive_a_restart_or_an_epoch() {
    use elastic::Refusal::ReceiptStale;

    let mut server = Server::start(false).await;
    server.open().await;
    server.close().await;
    let before_node = server.becomes_empty().await;
    server.kill_node();
    server.start_node().await;
    server.refuses_to_retire(&before_node, ReceiptStale).await;

    let before_runtime = server.becomes_empty().await;
    server.restart_runtime().await;
    server
        .refuses_to_retire(&before_runtime, ReceiptStale)
        .await;

    let before_epoch = server.becomes_empty().await;
    server.open().await;
    let target = server.client().ready().await;
    server.close().await;
    server
        .refuses_to_retire(&before_epoch, elastic::Refusal::EpochChanged)
        .await;
    let forged = elastic::Receipt {
        epoch: server.client().status().await.state.epoch,
        ..before_epoch
    };
    server.refuses_to_retire(&forged, ReceiptStale).await;

    server.client().deleted(&target).await;
    let older = server.becomes_empty().await;
    let newest = server.becomes_empty().await;
    server.refuses_to_retire(&older, ReceiptStale).await;
    assert!(matches!(
        server.retire(&newest).await,
        elastic::Outcome::Applied { .. }
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Firecracker, KVM and the isolated root-owned warm pool fixture"]
async fn kept_and_protected_sandboxes_block_and_no_lease_passes_the_deadline() {
    let mut server = Server::start(false).await;
    server.open().await;
    let client = server.client();
    let releases = env::var("PP_HOSTED_RECLAIM_FINISHED").as_deref() == Ok("1");
    assert_eq!(
        client.status().await.disk_at_lease_end,
        if releases {
            elastic::DiskAtLeaseEnd::Deleted
        } else {
            elastic::DiskAtLeaseEnd::Kept
        }
    );
    let expiring = client.ready_for(5).await;
    let protected = client.ready().await;
    drop(client);
    let record = server.set_protected(&protected, None).await;
    let client = server.client();
    server.close().await;

    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let receipt = server.checked_receipt().await;
        let found = reasons(&receipt);
        assert!(found.contains(&BlockReason::Protected), "{found:?}");
        let ended = receipt
            .blockers
            .iter()
            .any(|item| item.reason == BlockReason::Awake && item.count == 1);
        if ended && found.contains(&BlockReason::ExpiredDisk) != releases {
            break;
        }
        assert!(Instant::now() < deadline, "{found:?}");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    if !releases {
        let found = reasons(&server.checked_receipt().await);
        assert!(found.contains(&BlockReason::LocalDisk), "{found:?}");
    }

    let status = client.status().await;
    server.deadline_ms = Some(pp_vmm::unix_millis().unwrap() + 120_000);
    drop(client);
    server.restart_runtime().await;
    let client = server.client();
    assert_eq!(client.status().await.state.epoch, status.state.epoch);
    server.open().await;
    assert_eq!(client.create(1800).await["reason"], "invalid_lease");
    let short = client.ready_for(10).await;
    let (_, refused) = client.extend(&short, "2099-01-01T00:00:00Z").await;
    assert_eq!(refused["reason"], "invalid_lease", "{refused}");
    server.close().await;

    drop(client);
    server.set_protected(&protected, Some(record)).await;
    let client = server.client();
    for target in [&short, &protected, &expiring] {
        client.deleted(target).await;
    }
    let empty = server.becomes_empty().await;
    assert!(matches!(
        server.retire(&empty).await,
        elastic::Outcome::Applied { .. }
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Firecracker, KVM and the isolated root-owned warm pool fixture"]
async fn unused_pool_machines_do_not_block_and_unknown_files_do() {
    let mut server = Server::start(true).await;
    server.open().await;
    let target = server.client().ready().await;
    server.close().await;
    assert!(reasons(&server.client().receipt().await).contains(&BlockReason::Awake));
    server.client().deleted(&target).await;

    // Pool machines come and go without a sandbox. Files alone prove nothing here.
    let empties = async |server: &Server| {
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            let receipt = server.client().receipt().await;
            if receipt.blockers.is_empty() && !server.sandbox_files().is_empty() {
                return receipt;
            }
            assert!(Instant::now() < deadline, "{:?}", receipt.blockers);
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    };
    empties(&server).await;
    server.kill_node();
    server.start_node().await;
    empties(&server).await;

    let stray = server.directory.join("s/retained/copy-of-a-disk");
    fs::write(&stray, "customer data").unwrap();
    assert_eq!(
        reasons(&server.client().receipt().await),
        [BlockReason::Unclassified]
    );
    fs::remove_file(&stray).unwrap();
    let empty = empties(&server).await;
    assert!(matches!(
        server.retire(&empty).await,
        elastic::Outcome::Applied { .. }
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Firecracker, KVM and the isolated root-owned warm pool fixture"]
async fn a_node_or_reply_lost_before_the_commit_leaves_a_clean_retry() {
    use elastic::{Outcome, Refusal};

    let mut server = Server::start(false).await;
    let relay = Arc::new(Relay::default());
    *relay.node.lock().unwrap() = server.node.id();
    relay.listen(server.work.path());
    server.relay = Some(Arc::clone(&relay));
    server.restart_runtime().await;
    server.open().await;
    let target = server.client().ready().await;
    server.client().deleted(&target).await;
    server.close().await;
    let unavailable = |outcome: Outcome| {
        let Outcome::Refused {
            reason, blockers, ..
        } = outcome
        else {
            panic!("retired without the node");
        };
        assert_eq!(reason, Refusal::NotEmpty);
        assert!(
            blockers
                .iter()
                .any(|item| item.reason == BlockReason::InventoryUnavailable),
            "{blockers:?}"
        );
    };

    let receipt = server.becomes_empty().await;
    *relay.fault.lock().unwrap() = Some(Fault::KillBefore);
    unavailable(server.retire(&receipt).await);
    assert_eq!(
        server.client().status().await.state.admission,
        Admission::Closed
    );
    server.kill_node();
    server.start_node().await;
    server
        .refuses_to_retire(&receipt, Refusal::ReceiptStale)
        .await;
    assert!(server.node_takes_work().await);

    // The node keeps its lock, which must not outlive a new opening.
    let receipt = server.becomes_empty().await;
    *relay.fault.lock().unwrap() = Some(Fault::LoseReply);
    unavailable(server.retire(&receipt).await);
    assert!(!server.node_takes_work().await);
    server.restart_runtime().await;
    assert!(!server.node_takes_work().await);
    server.open().await;
    assert!(server.node_takes_work().await);
    let target = server.client().ready().await;
    server.client().asleep(&target).await;
    assert_eq!(server.client().wake(&target).await.0, StatusCode::OK);
    server.client().deleted(&target).await;
    server.close().await;

    let receipt = server.becomes_empty().await;
    *relay.fault.lock().unwrap() = Some(Fault::KillAfter);
    let outcome = server.retire(&receipt).await;
    assert!(
        matches!(&outcome, Outcome::Applied { state, .. }
            if state.admission == Admission::Retiring),
        "{outcome:?}"
    );
    server.kill_node();
    let down = server.checked_receipt().await;
    assert!(reasons(&down).contains(&BlockReason::InventoryUnavailable));
    server.start_node().await;
    let last = server.checked_receipt().await;
    assert_eq!(last.admission, Admission::Retiring);
    assert!(last.blockers.is_empty(), "{:?}", last.blockers);
    assert!(!server.node_takes_work().await);
    assert!(server.sandbox_files().is_empty());
}

/// A sleeping sandbox is work that only this server has, like a running one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Firecracker, KVM and the isolated root-owned warm pool fixture"]
async fn a_sandbox_that_falls_asleep_while_the_server_closes_still_blocks() {
    let mut server = Server::start(false).await;
    server.open().await;
    for round in 0..4_u64 {
        let client = server.client();
        // In the last round the saved memory expires, and only the disk is left.
        let expires = round == 3;
        let (status, body) = client
            .call(
                "PUT",
                "/hosted/v1/sleep-policy",
                json!({"account_id": "account", "host_id": "host", "profile_id": "agent",
                    "policy": {"enabled": true, "idle_seconds": 1, "allow_background": true,
                        "allow_connections": false,
                        "max_sleep_seconds": if expires { 2 } else { 86400 }}}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let target = client.ready().await;
        // Nobody sends a sleep order. The server closes before, while or after
        // the sandbox falls asleep by itself.
        tokio::time::sleep(Duration::from_millis(900 * round)).await;
        server.close().await;
        let census = json!({"operation": "retirement_census"});
        let deadline = Instant::now() + Duration::from_secs(120);
        let (mut awake, mut asleep) = (0, 0);
        while asleep < 20 || !server.memory_saved() {
            // The node alone has to see it. The runtime's catalog is a second check.
            let node = server.ask_node(census.clone()).await.to_string();
            assert!(
                node.contains("\"awake\"") || node.contains("\"sleeping\""),
                "{node}"
            );
            let receipt = server.checked_receipt().await;
            let found = reasons(&receipt);
            if found.contains(&BlockReason::Sleeping) {
                asleep += 1;
            } else {
                assert!(found.contains(&BlockReason::Awake), "{found:?}");
                awake += 1;
            }
            if (awake + asleep) % 10 == 0 {
                server
                    .refuses_to_retire(&receipt, elastic::Refusal::ReceiptStale)
                    .await;
            }
            assert!(Instant::now() < deadline, "never fell asleep: {found:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        eprintln!("round {round}: {awake} receipts awake, then asleep");
        drop(client);

        // It stays here through a restart and can only wake here, also now.
        server.kill_node();
        server.start_node().await;
        server.restart_runtime().await;
        if expires {
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut last = Vec::new();
        loop {
            let found = reasons(&server.checked_receipt().await);
            assert!(!found.is_empty(), "empty after {last:?}");
            if found != last {
                eprintln!("round {round}: after the restart {found:?}");
            }
            if found.contains(&BlockReason::Sleeping) {
                break;
            }
            assert!(Instant::now() < deadline, "no longer asleep: {found:?}");
            last = found;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let client = server.client();
        let (status, woken) = client
            .call(
                "POST",
                "/hosted/v1/sandboxes/wake",
                json!({"target": target, "allow_memory_loss": expires}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{woken}");
        assert_eq!(woken["memory_restored"], !expires, "{woken}");
        assert!(!reasons(&server.checked_receipt().await).is_empty());
        client.deleted(&target).await;
        server.becomes_empty().await;
        server.open().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Firecracker, KVM and the isolated root-owned warm pool fixture"]
async fn sleepers_that_were_set_aside_or_slept_through_a_reboot_block() {
    let mut server = Server::start(false).await;
    server.open().await;
    let client = server.client();
    let (rebooted, damaged, unreadable) =
        tokio::join!(client.ready(), client.ready(), client.ready());
    for target in [&rebooted, &damaged, &unreadable] {
        client.asleep(target).await;
    }
    server.close().await;
    server.kill_node();

    let jail = |target: &Value| {
        let found = server.sandbox_files().into_iter().find(|path| {
            fs::read(path.join("sleep.json"))
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                .is_some_and(|journal| journal["id"] == target["sandbox_id"])
        });
        found.unwrap_or_else(|| panic!("no sleep journal for {target}"))
    };
    // The saved boot ID stands in for a reboot of the machine.
    let directory = jail(&rebooted);
    for (file, field) in [
        ("sleep.json", "/compatibility/boot_id"),
        ("retain.json", "/boot_deadline/boot_id"),
    ] {
        let path = directory.join(file);
        let mut record: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        *record.pointer_mut(field).unwrap() = json!(Uuid::from_u128(1));
        fs::write(&path, record.to_string()).unwrap();
    }
    fs::write(jail(&damaged).join("sleep.json"), "{").unwrap();
    let directory = jail(&unreadable);
    for file in ["sleep.json", "retain.json"] {
        fs::write(directory.join(file), "{").unwrap();
    }

    server.start_node().await;
    let set_aside = server
        .sandbox_files()
        .into_iter()
        .filter(|path| path.to_string_lossy().contains(".quarantined-"))
        .collect::<Vec<_>>();
    assert_eq!(set_aside.len(), 1);
    let receipt = server.checked_receipt().await;
    eprintln!("after the restart: {:?}", receipt.blockers);
    let count = |receipt: &elastic::Receipt, reason| {
        receipt
            .blockers
            .iter()
            .find(|item| item.reason == reason)
            .map_or(0, |item| item.count)
    };
    assert_eq!(count(&receipt, BlockReason::Quarantined), 1);
    assert_eq!(count(&receipt, BlockReason::Sleeping), 1);
    assert!(count(&receipt, BlockReason::Stopped) + count(&receipt, BlockReason::LocalDisk) > 0);
    drop(client);
    server.restart_runtime().await;
    assert!(reasons(&server.checked_receipt().await).contains(&BlockReason::Quarantined));

    // Deleting the sandboxes does not clear what was set aside.
    for target in [&rebooted, &damaged] {
        server.client().deleted(target).await;
    }
    let _ = server.client().delete(&unreadable).await;
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let receipt = server.checked_receipt().await;
        assert_eq!(count(&receipt, BlockReason::Quarantined), 1);
        if count(&receipt, BlockReason::Sleeping) == 0 {
            server
                .refuses_to_retire(&receipt, elastic::Refusal::ReceiptStale)
                .await;
            break;
        }
        assert!(Instant::now() < deadline, "{:?}", receipt.blockers);
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(set_aside[0].exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires KVM, the warm pool fixture and a local S3-compatible server"]
async fn backups_race_closing_checking_and_retiring() {
    let mut server = Server::start(false).await;
    server.open().await;
    let mut ended = Vec::new();
    for round in 0..3_u64 {
        let client = server.client();
        assert!(server.node_takes_work().await);
        let (first, second) = tokio::join!(client.ready(), client.ready());
        // The first upload outlives its sandbox. The others start while the
        // server closes and the inventories run.
        ended.push((first.clone(), client.capture(&first).await));
        let delete = tokio::spawn({
            let (client, first) = (client.clone(), first.clone());
            async move { client.deleted(&first).await }
        });
        let busy = tokio::spawn({
            let (client, second) = (client.clone(), second.clone());
            async move {
                tokio::time::sleep(Duration::from_millis(150 * round)).await;
                let mut accepted = Vec::new();
                for _ in 0..3 {
                    accepted.push((second.clone(), client.capture(&second).await));
                }
                client.deleted(&second).await;
                accepted
            }
        });
        tokio::time::sleep(Duration::from_millis(100 * round)).await;
        server.close().await;

        let deadline = Instant::now() + Duration::from_secs(900);
        let (mut receipts, mut with_backup) = (0, 0);
        loop {
            let gone = delete.is_finished() && busy.is_finished();
            let receipt = server.checked_receipt().await;
            receipts += 1;
            let found = reasons(&receipt);
            with_backup += u32::from(found.contains(&BlockReason::BackupUnfinished));
            if !receipt.blockers.is_empty() {
                server
                    .refuses_to_retire(&receipt, elastic::Refusal::ReceiptStale)
                    .await;
            } else {
                assert!(gone, "empty before the last sandbox was deleted");
                break;
            }
            assert!(Instant::now() < deadline, "{:?}", receipt.blockers);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        delete.await.unwrap();
        ended.extend(busy.await.unwrap());
        eprintln!("round {round}: {receipts} receipts, {with_backup} with an unfinished backup");
        assert!(with_backup > 0, "no upload was running during an inventory");
        if round < 2 {
            server.open().await;
        }
    }
    let receipt = server.becomes_empty().await;
    assert!(matches!(
        server.retire(&receipt).await,
        elastic::Outcome::Applied { .. }
    ));
    assert!(!server.node_takes_work().await);
    // Nothing was forgotten: every accepted backup can be read from storage,
    // also by a node that never saw the upload.
    server.kill_node();
    server.start_node().await;
    for (target, id) in &ended {
        let (status, snapshot) = server.client().snapshot("get", target, Some(id)).await;
        assert_eq!(status, StatusCode::OK, "{snapshot}");
        assert_eq!(snapshot["status"], "complete", "{snapshot}");
    }
    assert!(server.checked_receipt().await.blockers.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires KVM, the warm pool fixture and a local S3-compatible server"]
async fn a_backup_lost_with_the_node_blocks_until_it_is_given_up() {
    let mut server = Server::start(false).await;
    server.open().await;
    let client = server.client();
    let target = client.ready().await;
    let backup = client.capture(&target).await;
    client.deleted(&target).await;
    server.close().await;
    let running = server.accepted_backups();
    assert!(!running.is_empty(), "the upload ended before the node died");
    server.kill_node();
    server.start_node().await;

    // Its sandbox is gone from the catalog and from the disk. Only the record
    // says that a backup was promised.
    let (status, unknown) = client.snapshot("get", &target, Some(&backup)).await;
    eprintln!("before it is given up: {status} {unknown}");
    let receipt = server.checked_receipt().await;
    assert!(
        reasons(&receipt).contains(&BlockReason::BackupUnfinished),
        "{:?}",
        receipt.blockers
    );
    drop(client);
    server.restart_runtime().await;
    let receipt = server.becomes_empty().await;
    let (status, ended) = server
        .client()
        .snapshot("get", &target, Some(&backup))
        .await;
    assert_eq!(status, StatusCode::OK, "{ended}");
    assert_eq!(ended["status"], "failed", "{ended}");
    assert!(matches!(
        server.retire(&receipt).await,
        elastic::Outcome::Applied { .. }
    ));
}

/// The released binary of an earlier version, on this server's database.
struct OldRuntime(Child);

impl Drop for OldRuntime {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl OldRuntime {
    async fn start(server: &Server) -> (Self, Client) {
        let directory = server.work.path().join("old");
        fs::create_dir_all(directory.join("profiles")).unwrap();
        let write = |name: &str, bytes: &[u8]| fs::write(directory.join(name), bytes).unwrap();
        for name in ["standalone", "lifecycle", "delete", "signers", "operator"] {
            let digest = ring::digest::digest(&ring::digest::SHA256, name.as_bytes());
            let hash: String = digest.as_ref().iter().map(|b| format!("{b:02x}")).collect();
            let token = json!([{"sha256": hash, "scope": "admin"}]).to_string();
            write(name, token.as_bytes());
        }
        write("node", NODE.as_bytes());
        write("session", &server.session.1);
        let profiles = profiles(server.work.path());
        write(
            "profiles/agent.json",
            &serde_json::to_vec(&profiles[0]).unwrap(),
        );
        let config = json!({
            "management_bind": "127.0.0.1:18081", "data_bind": "127.0.0.1:18082",
            "enrollment": enrollment(), "bootstrap_issuer": "https://paperplanes.sh",
            "root_public_jwk": server.root.jwk(), "session_issuer": "https://host.example.test",
            "session_kid": "local-session", "session_key_file": "session",
            "lifecycle_token_file": "lifecycle", "customer_delete_token_file": "delete",
            "trust_admin_token_file": "signers", "local_operator_token_file": "operator"
        });
        write("hosted.json", config.to_string().as_bytes());
        let mut old = Self(
            Command::new(required("PP_TEST_OLD_RUNTIME"))
                .args(["server", "--bind", "127.0.0.1:18080", "--node-uid", "0"])
                .args(["--max-sandboxes", &SLOTS.to_string()])
                .arg("--database")
                .arg(server.work.path().join("runtime.sqlite"))
                .arg("--token-file")
                .arg(directory.join("standalone"))
                .arg("--hosted-config")
                .arg(directory.join("hosted.json"))
                .arg("--profiles-dir")
                .arg(directory.join("profiles"))
                .arg("--node-socket")
                .arg(server.work.path().join("n.sock"))
                .arg("--node-token-file")
                .arg(directory.join("node"))
                .spawn()
                .unwrap(),
        );
        let deadline = Instant::now() + Duration::from_secs(60);
        while tokio::net::TcpStream::connect("127.0.0.1:18081")
            .await
            .is_err()
        {
            assert!(old.0.try_wait().unwrap().is_none(), "it did not start");
            assert!(Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let app = Router::new().fallback(|request: Request<Body>| async move {
            let bearer = request.headers()["authorization"]
                .to_str()
                .unwrap()
                .to_owned();
            let (method, path) = (request.method().to_string(), request.uri().to_string());
            let body = to_bytes(request.into_body(), usize::MAX).await.unwrap();
            let stream = tokio::net::TcpStream::connect("127.0.0.1:18081")
                .await
                .unwrap();
            exchange(stream, &method, &path, &bearer, &body)
                .await
                .unwrap()
        });
        (old, Client(app))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires KVM, the warm pool fixture and the binary of an earlier release"]
async fn an_earlier_release_keeps_a_closed_server_closed_and_its_deadline() {
    let mut server = Server::start(false).await;
    let deadline_ms = pp_vmm::unix_millis().unwrap() + 3_600_000;
    server.deadline_ms = Some(deadline_ms);
    server.restart_runtime().await;
    server.open().await;
    let (kept, doomed) = {
        let client = server.client();
        tokio::join!(client.ready(), client.ready())
    };
    server.close().await;
    let closed = server.client().status().await.state;
    (server.app, server.standalone) = (Router::new(), Router::new());
    tokio::time::sleep(Duration::from_millis(500)).await;

    let (old, client) = OldRuntime::start(&server).await;
    // It does not know the feature, and the database refuses for it.
    let (status, _) = client.call("GET", STATUS, json!({})).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let created = client.create(1800).await;
    eprintln!("a create on the earlier release: {created}");
    assert_ne!(created["state"], "ready", "{created}");
    // Sandboxes that are already here keep working.
    client.asleep(&kept).await;
    assert_eq!(client.wake(&kept).await.0, StatusCode::OK);
    // Within the limit of the type, so only the database can refuse it.
    let (status, late) = client.extend(&kept, &rfc3339(deadline_ms + 600_000)).await;
    eprintln!("a late extension on the earlier release: {status} {late}");
    assert_ne!(late["state"], "applied", "{late}");
    let (_, sandbox) = client
        .call("POST", "/hosted/v1/sandboxes/get", json!({"target": kept}))
        .await;
    let expires = sandbox["lease"]["expires_at"].as_str().unwrap();
    assert!(*expires < *rfc3339(deadline_ms), "{sandbox}");
    let (status, extended) = client.extend(&kept, &rfc3339(deadline_ms - 600_000)).await;
    eprintln!("an extension in time on the earlier release: {status} {extended}");
    assert_eq!(status, StatusCode::OK, "{extended}");
    client.deleted(&doomed).await;
    drop((old, client));

    server.restart_runtime().await;
    assert_eq!(server.client().status().await.state, closed);
    assert_eq!(server.listed().await, vec![kept.clone()]);
    assert!(reasons(&server.checked_receipt().await).contains(&BlockReason::Awake));
    assert_eq!(server.client().create(60).await["reason"], "draining");
    server.client().deleted(&kept).await;
    let receipt = server.becomes_empty().await;
    assert!(matches!(
        server.retire(&receipt).await,
        elastic::Outcome::Applied { .. }
    ));

    // Retirement holds as well.
    (server.app, server.standalone) = (Router::new(), Router::new());
    tokio::time::sleep(Duration::from_millis(500)).await;
    let (_old, client) = OldRuntime::start(&server).await;
    assert_ne!(client.create(1800).await["state"], "ready");
}

fn rfc3339(ms: u64) -> String {
    let output = Command::new("date")
        .args([
            "-u",
            "-d",
            &format!("@{}", ms / 1000),
            "+%Y-%m-%dT%H:%M:%SZ",
        ])
        .output()
        .unwrap();
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// Limits how fast this test, its node and their VMs read the sandbox disk.
/// The next start of the node then checks its image for a while.
fn read_limit(directory: &Path, mib_per_second: Option<u64>) {
    let device = fs::metadata(directory.join("s")).unwrap().dev();
    let (major, minor) = (libc::major(device), libc::minor(device));
    let group = fs::read_to_string("/proc/self/cgroup").unwrap();
    let group = group.trim().trim_start_matches("0::");
    let rate = mib_per_second.map_or("max".into(), |mib| (mib << 20).to_string());
    fs::write(
        format!("/sys/fs/cgroup{group}/io.max"),
        format!("{major}:{minor} rbps={rate}"),
    )
    .unwrap();
}

/// The next start reads the image from the disk and not from memory.
fn forget_image(image: &Path) {
    use std::os::fd::AsRawFd;
    let file = fs::File::open(image).unwrap();
    file.sync_all().unwrap();
    // SAFETY: the descriptor is open, and a length of zero means the whole file.
    let code = unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
    assert_eq!(code, 0);
}

fn base_image(directory: &Path) -> PathBuf {
    let mut images = fs::read_dir(directory.join("s/base-images")).unwrap();
    images.next().unwrap().unwrap().path()
}

impl Client {
    async fn image(&self) -> (Value, u64) {
        let (status, body) = self
            .call("GET", "/hosted/v1/capacity?image=1", json!({}))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        (
            body["image"].clone(),
            body["headroom"]["slots"].as_u64().unwrap(),
        )
    }

    async fn create_once(&self) -> (StatusCode, Value) {
        let operation = Uuid::new_v4();
        self.call(
            "POST",
            "/hosted/v1/sandboxes",
            json!({"attempt": {"account_id": "account", "host_id": "host",
                    "attempt_key": operation, "operation_id": operation},
                "budget": budget(14_000), "profile_id": "agent", "profile_revision": "rev-1",
                "metadata": {}, "timeout_seconds": 1800}),
        )
        .await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Firecracker, KVM and the isolated root-owned warm pool fixture"]
async fn a_slow_image_check_delays_creates_and_nothing_else() {
    let mut server = Server::start(false).await;
    server.open().await;
    let client = server.client();
    let (sleeping, unwanted) = (client.ready().await, client.ready().await);
    client.asleep(&sleeping).await;
    assert_eq!(client.image().await.0, "ready");

    server.kill_node();
    forget_image(&base_image(&server.directory));
    read_limit(&server.directory, Some(40));
    server.start_node().await;
    assert_eq!(client.image().await, (json!("checking"), 0));
    let started = Instant::now();

    let everything_else = tokio::spawn({
        let client = client.clone();
        async move {
            client.deleted(&unwanted).await;
            for _ in 0..2 {
                let (status, body) = client.wake(&sleeping).await;
                assert_eq!(status, StatusCode::OK, "{body}");
                client.asleep(&sleeping).await;
            }
            assert_eq!(client.image().await.0, "checking", "it ended too early");
            eprintln!("wake, delete and sleep took {:?}", started.elapsed());
        }
    });
    // Nobody repeats a standalone create, so it waits for the whole check.
    let standalone = Client(server.standalone.clone());
    let waiting = tokio::spawn({
        let standalone = standalone.clone();
        async move {
            let body = json!({"profile_id": "agent"});
            let answer = standalone.call("POST", "/v0/sandboxes", body).await;
            (started.elapsed(), answer)
        }
    });
    let mut creates = Vec::new();
    loop {
        creates.push(tokio::spawn({
            let client = client.clone();
            async move { (started.elapsed(), client.create_once().await) }
        }));
        tokio::time::sleep(Duration::from_secs(1)).await;
        let (image, slots) = client.image().await;
        if image == "ready" {
            assert!(slots > 0);
            break;
        }
        assert_eq!((image, slots), (json!("checking"), 0));
        assert!(started.elapsed() < Duration::from_secs(120));
    }
    eprintln!("the check ended after {:?}", started.elapsed());
    read_limit(&server.directory, None);
    everything_else.await.unwrap();
    let (waited, (status, body)) = waiting.await.unwrap();
    eprintln!("standalone create took {waited:?}: {status} {body}");
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let path = format!("/v0/sandboxes/{}", body["id"].as_str().unwrap());
    let (status, body) = standalone.call("DELETE", &path, json!({})).await;
    assert!(status.is_success(), "{status} {body}");

    let (mut refused, mut ready) = (0, 0);
    for create in creates {
        let (sent, (status, body)) = create.await.unwrap();
        eprintln!("create after {sent:?}: {status} {body}");
        if status == StatusCode::SERVICE_UNAVAILABLE {
            assert_eq!(body["code"], "lifecycle_busy");
            refused += 1;
        } else {
            assert_eq!(body["state"], "ready", "{body}");
            ready += 1;
        }
    }
    assert!(refused > 0 && ready > 0, "{refused} refused, {ready} ready");
    client.ready().await;
    server.delete_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Firecracker, KVM and the isolated root-owned warm pool fixture"]
async fn a_damaged_image_is_reported_until_it_is_repaired() {
    use std::os::unix::fs::FileExt;

    let mut server = Server::start(false).await;
    server.open().await;
    let client = server.client();
    // A plain restart of the node stops running sandboxes and keeps sleeping ones.
    let kept = client.ready().await;
    client.asleep(&kept).await;
    server.kill_node();

    let image = base_image(&server.directory);
    // Root may write to it although it is read-only.
    let file = fs::File::options()
        .read(true)
        .write(true)
        .open(&image)
        .unwrap();
    let (mut byte, place) = ([0], file.metadata().unwrap().len() / 2);
    file.read_exact_at(&mut byte, place).unwrap();
    file.write_all_at(&[!byte[0]], place).unwrap();
    forget_image(&image);
    server.start_node().await;
    let started = Instant::now();
    while client.image().await == (json!("checking"), 0) {
        assert!(started.elapsed() < Duration::from_secs(120));
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert_eq!(client.image().await, (json!("failed"), 0));
    let (status, body) = client.create_once().await;
    eprintln!("create on a damaged image: {status} {body}");
    assert_eq!(
        (status, &body["state"], &body["reason"]),
        (StatusCode::OK, &json!("failed"), &json!("image_unusable")),
        "{body}"
    );
    assert!(body["released_at"].is_string(), "{body}");
    let standalone = Client(server.standalone.clone());
    let (status, body) = standalone
        .call("POST", "/v0/sandboxes", json!({"profile_id": "agent"}))
        .await;
    eprintln!("standalone create on a damaged image: {status} {body}");
    assert_eq!(
        (status, &body["error"]["code"]),
        (StatusCode::SERVICE_UNAVAILABLE, &json!("image_unusable")),
        "{body}"
    );
    assert_eq!(client.image().await, (json!("failed"), 0));
    let (status, body) = client.wake(&kept).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    file.write_all_at(&byte, place).unwrap();
    file.sync_all().unwrap();
    loop {
        let (image, slots) = client.image().await;
        if image == "ready" {
            assert!(slots > 0);
            break;
        }
        // It must not offer itself before a check has passed.
        assert_eq!((image, slots), (json!("failed"), 0));
        assert!(started.elapsed() < Duration::from_secs(600));
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    eprintln!("usable again after {:?}", started.elapsed());
    client.ready().await;
    server.delete_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires KVM and the isolated warm pool XFS fixture"]
async fn hosted_bad_image_failures_keep_their_reason_after_a_lost_node_reply() {
    use std::os::unix::fs::{FileExt, PermissionsExt};
    use time::{Duration as TimeSpan, OffsetDateTime, format_description::well_known::Rfc3339};

    let directory = required("PP_WARM_POOL_TEST_DIR");
    let mut images = fs::read_dir(directory.join("s/base-images"))
        .unwrap()
        .map(|entry| entry.unwrap())
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("agent-rootfs-")
        });
    let image = images.next().unwrap();
    assert!(images.next().is_none());
    assert!(image.file_type().unwrap().is_file());
    let image = image.path();
    fs::set_permissions(&image, fs::Permissions::from_mode(0o644)).unwrap();
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&image)
        .unwrap();
    let mut byte = [0];
    file.read_exact_at(&mut byte, 0).unwrap();
    byte[0] ^= 1;
    file.write_all_at(&byte, 0).unwrap();
    file.sync_all().unwrap();
    fs::set_permissions(&image, fs::Permissions::from_mode(0o444)).unwrap();
    drop(file);

    let mut server = Server::start(false).await;
    server.open().await;
    let check_failure = |answer: &Value| {
        assert_eq!(answer["state"], "failed", "{answer}");
        assert_eq!(answer["reason"], "image_unusable", "{answer}");
        assert_eq!(
            answer["message"],
            "The server cannot use this sandbox image."
        );
    };
    let check_saved = |client: Client, answer: Value| async move {
        let (status, saved) = client
            .call(
                "POST",
                "/hosted/v1/create-status",
                json!({"attempt": answer["attempt"]}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{saved}");
        assert_eq!(saved, answer);
    };
    let client = server.client();
    let created = client.create(120).await;
    check_failure(&created);
    check_saved(client.clone(), created).await;

    let operation = Uuid::new_v4();
    let restore = json!({
        "create": {"attempt": {"account_id":"account", "host_id":"host",
            "attempt_key":operation, "operation_id":operation}, "budget":budget(60_000),
            "profile_id":"agent", "profile_revision":"rev-1", "metadata":{}},
        "source":{"sandbox_id":Uuid::new_v4(), "snapshot_id":Uuid::new_v4()}
    });
    let (status, restored) = client
        .call("POST", "/hosted/v1/snapshots/restore", restore)
        .await;
    assert_eq!(status, StatusCode::OK, "{restored}");
    check_failure(&restored);
    check_saved(client.clone(), restored).await;
    drop(client);

    let signed_order = || {
        let sandbox = Uuid::new_v4();
        let operation = Uuid::new_v4();
        let boot_id = fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
        let now = OffsetDateTime::now_utc();
        server.signer.sign(pp_api::placement::PLACE, "signer", &json!({
            "iss":"https://paperplanes.sh", "aud":pp_api::placement::AUDIENCE,
            "iat":now.unix_timestamp(), "exp":now.unix_timestamp()+240, "boot_id":boot_id.trim(),
            "target":{"account_id":"account", "host_id":"host", "sandbox_id":sandbox, "generation":2},
            "order":{"operation_id":operation, "profile_id":"agent", "profile_revision":"rev-1",
                "source":{"kind":"snapshot", "snapshot_id":Uuid::new_v4(), "generation":1},
                "predecessor":{"account_id":"account", "host_id":"source", "sandbox_id":sandbox,
                    "generation":1},
                "fence":{"kind":"runtime_released", "evidence_id":"evidence"},
                "revision_floor":3,
                "lease_expires_at":(now+TimeSpan::seconds(120)).format(&Rfc3339).unwrap(),
                "lease_maximum_at":(now+TimeSpan::seconds(240)).format(&Rfc3339).unwrap(),
                "metadata":{}}
        }))
    };
    let first_order = signed_order();
    let replay_order = signed_order();
    let place = |client: Client, signed_order: String| async move {
        let (status, answer) = client
            .call(
                "POST",
                "/hosted/v1/placements",
                json!({"signed_order":signed_order, "budget":budget(60_000)}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        answer
    };
    let moved = place(server.client(), first_order).await;
    check_failure(&moved);
    check_saved(server.client(), moved).await;

    let relay = Arc::new(Relay {
        placement: true,
        ..Relay::default()
    });
    *relay.fault.lock().unwrap() = Some(Fault::LoseReply);
    relay.listen(server.work.path());
    server.relay = Some(Arc::clone(&relay));
    server.restart_runtime().await;
    let pending = place(server.client(), replay_order.clone()).await;
    assert_eq!(pending["state"], "pending", "{pending}");
    assert!(relay.fault.lock().unwrap().is_none());
    server.kill_node();
    server.start_node().await;
    server.restart_runtime().await;
    let replay = place(server.client(), replay_order).await;
    assert_eq!(replay["attempt"], pending["attempt"]);
    check_failure(&replay);
    check_saved(server.client(), replay).await;
}
