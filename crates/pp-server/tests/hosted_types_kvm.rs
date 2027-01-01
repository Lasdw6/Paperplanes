#![cfg(target_os = "linux")]

use axum::{
    Router,
    body::{Body, to_bytes},
    http::Request,
};
use pp_api::{ExecRequest, ExecResult, WarmPoolStatus};
use pp_guest::{Reply, Request as GuestRequest};
use pp_server::{
    HostedLifecycle, HostedManagementCredentials, NodeClient, RuntimeToken, hosted_lifecycle,
    node_router_shared,
};
use pp_store::Store;
use pp_vmm::{
    Vmm,
    firecracker::{DiskBudget, Firecracker, HostLimits},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    env, fs,
    num::{NonZeroU16, NonZeroU32, NonZeroUsize},
    os::unix::fs::MetadataExt,
    path::PathBuf,
    process::Command,
    sync::Arc,
    time::{Duration, Instant},
};
use tower::ServiceExt;
use uuid::Uuid;

const LIFECYCLE: &str = "kvm-types-lifecycle";
const NODE: &str = "kvm-types-node";
const MIB: u64 = 1024 * 1024;
const INTERNET_PROBE: &str = "timeout 5 bash -c 'true >/dev/tcp/1.1.1.1/443'";
const SWITCH: &str = "/usr/local/sbin/paperplanes-sandbox-internet";

fn fixtures() -> Value {
    serde_json::from_str(include_str!(
        "../../../contracts/runtime-api/sandbox-types/v1/hosted-types.fixtures.json"
    ))
    .unwrap()
}

struct Fixture {
    app: HostedLifecycle,
    vmm: Arc<Firecracker>,
    node: tokio::task::JoinHandle<()>,
    jails: PathBuf,
    _work: tempfile::TempDir,
}

struct Sandbox<'a> {
    vmm: &'a Firecracker,
    jails: &'a PathBuf,
    id: Uuid,
}

impl Drop for Sandbox<'_> {
    fn drop(&mut self) {
        let _ = self.vmm.delete(self.id);
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.vmm.shutdown_warm_pool();
        self.node.abort();
    }
}

impl Fixture {
    async fn open(warm: bool) -> Self {
        let directory =
            PathBuf::from(env::var_os("PP_WARM_POOL_TEST_DIR").expect("isolated KVM fixture"));
        let jailer = PathBuf::from(env::var_os("PP_WARM_POOL_TEST_JAILER").expect("test jailer"));
        let binary =
            PathBuf::from(env::var_os("PP_WARM_POOL_TEST_FIRECRACKER").expect("test Firecracker"));
        let work = tempfile::Builder::new()
            .prefix("types-")
            .tempdir_in(&directory)
            .unwrap();
        let database = work.path().join("db");
        let state = work.path().join("state");
        let sandboxes = directory.join("s");
        let jails = sandboxes
            .join("jails")
            .join(binary.canonicalize().unwrap().file_name().unwrap());
        for directory in [&database, &state] {
            fs::create_dir(directory).unwrap();
        }
        let slots = NonZeroU32::new(4).unwrap();
        let vmm = Arc::new(
            Firecracker::open(
                &directory.join("assets"),
                &state,
                &sandboxes,
                &database,
                &jailer,
                &binary,
                HostLimits {
                    max_sandboxes: slots,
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
                        active_sandboxes: slots,
                        max_weight_vcpus: NonZeroU16::new(2).unwrap(),
                    },
                    network_setup_concurrency: NonZeroUsize::new(2).unwrap(),
                },
            )
            .unwrap(),
        );
        let node_token = RuntimeToken::new(NODE).unwrap();
        let router = node_router_shared(vmm.clone(), node_token);
        let socket = work.path().join("n.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let uid = fs::metadata(&socket).unwrap().uid();
        let node = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let mut profiles = pp_profile::built_in_profiles().unwrap();
        let agent = profiles
            .iter_mut()
            .find(|profile| profile.id == "agent")
            .unwrap();
        agent.egress.mode = pp_profile::EgressMode::Internet;
        agent.start = if warm {
            pp_profile::StartMode::Warm {
                pool_size: Some(1),
                warmup: vec![vec![
                    "/bin/sh".into(),
                    "-ec".into(),
                    "touch /root/agent-warm-pool".into(),
                ]],
            }
        } else {
            pp_profile::StartMode::Cold
        };
        if warm {
            vmm.prepare_warm_profiles(&profiles).unwrap();
        }
        let app = tokio::task::spawn_blocking(move || {
            hosted_lifecycle(
                Store::open(&database.join("runtime.sqlite"), "local").unwrap(),
                RuntimeToken::new("kvm-types-standalone").unwrap(),
                &profiles,
                Some(NodeClient::new(socket, uid, NODE.into()).unwrap()),
                slots,
                serde_json::from_value(json!({
                    "account_id": "test-account", "host_id": "test-host",
                    "data_origin": "https://test-host.example.test", "trust_root_id": "test-root",
                    "profiles": {"agent":{"revision":"enrolled-agent-r1","lease":{"default_seconds":1800,"maximum_seconds":86400}}}
                })).unwrap(),
                HostedManagementCredentials {
                    lifecycle: RuntimeToken::new(LIFECYCLE).unwrap(),
                    customer_delete: RuntimeToken::new("kvm-types-delete").unwrap(),
                },
            ).unwrap()
        }).await.unwrap();
        Self {
            vmm,
            app,
            node,
            jails,
            _work: work,
        }
    }

    async fn wait_for_agent_warm_pool(&self) {
        tokio::time::timeout(Duration::from_secs(45), async {
            loop {
                let healthy = self
                    .vmm
                    .warm_pool_health()
                    .get("agent")
                    .is_some_and(|status| status.status == WarmPoolStatus::Ready);
                if healthy
                    && self
                        .vmm
                        .diagnostics()
                        .unwrap()
                        .instances
                        .iter()
                        .any(|vm| vm.internal)
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("the open Agent warm pool did not become ready");
    }

    async fn browser(&self) -> Sandbox<'_> {
        self.put_and_create(&fixtures()["runtime_put"]).await
    }

    async fn put_and_create(&self, put: &Value) -> Sandbox<'_> {
        let result = request(&self.app.management, "PUT", "/hosted/v1/types", put.clone()).await;
        assert_eq!(result["result"], "applied");
        self.create(
            put["type_id"].as_str().unwrap(),
            put["revision"].as_str().unwrap(),
        )
        .await
    }

    async fn create(&self, profile_id: &str, revision: &str) -> Sandbox<'_> {
        // The first order on a server waits for the check of its image.
        let deadline = Instant::now() + Duration::from_secs(60);
        let outcome = loop {
            let now = pp_vmm::unix_millis().unwrap();
            let operation = Uuid::new_v4();
            let (status, outcome) = response(&self.app.management, "POST", "/hosted/v1/sandboxes", json!({
                "attempt":{"account_id":"test-account","host_id":"test-host","attempt_key":operation,
                    "operation_id":operation},
                "budget":{"deadline_ms":now+30000,"remaining_ms":30000},
                "profile_id":profile_id,"profile_revision":revision,"metadata":{}
            })).await;
            let checking = outcome["message"]
                .as_str()
                .is_some_and(|message| message.contains("still checking its sandbox image"));
            if !checking || Instant::now() > deadline {
                assert!(status.is_success(), "{status}: {outcome}");
                break outcome;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        };
        assert_eq!(outcome["state"], "ready", "{outcome}");
        assert_eq!(outcome["sandbox"]["profile_id"], profile_id);
        assert_eq!(outcome["sandbox"]["profile_revision"], revision);
        Sandbox {
            vmm: &self.vmm,
            jails: &self.jails,
            id: serde_json::from_value(outcome["sandbox"]["target"]["sandbox_id"].clone()).unwrap(),
        }
    }
}

async fn request(app: &Router, method: &str, path: &str, body: Value) -> Value {
    let (status, response) = response(app, method, path, body).await;
    assert!(status.is_success(), "{status}: {response}");
    response
}

async fn response(
    app: &Router,
    method: &str,
    path: &str,
    body: Value,
) -> (axum::http::StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header("authorization", format!("Bearer {LIFECYCLE}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let response: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 65536).await.unwrap()).unwrap();
    (status, response)
}

impl Sandbox<'_> {
    fn record(&self) -> Value {
        let vm = self
            .vmm
            .diagnostics()
            .unwrap()
            .instances
            .into_iter()
            .find(|vm| vm.sandbox_id == self.id)
            .expect("sandbox instance");
        let path = self.jails.join(vm.instance_id.to_string()).join("vm.json");
        serde_json::from_slice(&fs::read(&path).unwrap_or_else(|err| panic!("{path:?}: {err}")))
            .unwrap()
    }

    fn namespace_nft(&self, args: &[&str]) -> Vec<u8> {
        let record = self.record();
        let namespace = record["network"]["namespace"].as_str().unwrap();
        let result = Command::new("ip")
            .args(["netns", "exec", namespace, "nft"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        result.stdout
    }

    fn assert_internet_packets_are_dropped(&self) {
        // Count the probe in the actual egress chain, keeping its existing verdict.
        self.namespace_nft(&[
            "insert",
            "rule",
            "inet",
            "paperplanes",
            "egress",
            "ip",
            "daddr",
            "1.1.1.1",
            "tcp",
            "dport",
            "443",
            "counter",
            "comment",
            "\"type-test-probe\"",
        ]);
        let blocked = self.run(INTERNET_PROBE);
        assert_ne!(blocked.exit_code, 0, "blocked type reached the Internet");
        let chain: Value = serde_json::from_slice(&self.namespace_nft(&[
            "-j",
            "list",
            "chain",
            "inet",
            "paperplanes",
            "egress",
        ]))
        .unwrap();
        let seen = chain["nftables"].as_array().unwrap().iter().any(|entry| {
            entry["rule"]["comment"] == "type-test-probe"
                && entry["rule"]["expr"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|expr| {
                        expr["counter"]["packets"]
                            .as_u64()
                            .is_some_and(|packets| packets > 0)
                    })
        });
        assert!(
            seen,
            "the guest's TCP packets did not reach its egress policy: {chain}"
        );
    }

    fn run(&self, command: &str) -> ExecResult {
        let Reply::Exec(reply) = self
            .vmm
            .guest(
                self.id,
                GuestRequest::exec(ExecRequest {
                    argv: vec!["/bin/bash".into(), "-ec".into(), command.into()],
                    timeout_ms: Some(10_000),
                }),
            )
            .unwrap()
        else {
            panic!("expected a guest command result");
        };
        reply.result
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Firecracker, KVM and the isolated root-owned warm pool fixture"]
async fn resized_cold_type_has_the_expected_guest_resources() {
    let fixture = Fixture::open(false).await;
    let browser = fixture.browser().await;
    let reply = browser.run("getconf _NPROCESSORS_ONLN; awk '/^MemTotal:/ {print $2}' /proc/meminfo; df -B1 --output=size / | tail -n1; df -B1 --output=size /dev/shm | tail -n1");
    assert_eq!(reply.exit_code, 0, "{}", reply.stderr);
    let values: Vec<u64> = reply
        .stdout
        .lines()
        .map(|value| value.trim().parse().unwrap())
        .collect();
    let &[cpu, memory_kib, disk, shm] = values.as_slice() else {
        panic!("unexpected resource output: {:?}", reply.stdout);
    };
    assert_eq!(cpu, 2);
    assert!(
        (1792 * 1024..2048 * 1024).contains(&memory_kib),
        "memory: {memory_kib} KiB"
    );
    assert!(
        (7 * 1024 * MIB..=8 * 1024 * MIB).contains(&disk),
        "disk: {disk} bytes"
    );
    assert_eq!(shm, 256 * MIB);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Firecracker, KVM, a routed test host and the isolated warm pool fixture"]
async fn blocked_type_cannot_reach_internet_with_open_control_on_same_node() {
    let fixture = Fixture::open(false).await;
    let agent = fixture.create("agent", "enrolled-agent-r1").await;
    let browser = fixture.browser().await;
    let open = agent.run(INTERNET_PROBE);
    assert_eq!(open.exit_code, 0, "open control: {}", open.stderr);
    browser.assert_internet_packets_are_dropped();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires KVM, a routed test peer and the isolated warm pool fixture"]
async fn blocked_type_at_agent_size_cannot_use_the_open_agent_warm_pool() {
    let fixture = Fixture::open(true).await;
    fixture.wait_for_agent_warm_pool().await;
    let agent = fixture.create("agent", "enrolled-agent-r1").await;
    assert_eq!(agent.record()["warm_profile"], "agent");
    assert_eq!(agent.run("test -e /root/agent-warm-pool").exit_code, 0);
    assert_eq!(agent.run(INTERNET_PROBE).exit_code, 0);

    let mut put = fixtures()["runtime_put"].clone();
    let spec = fixtures()["presets"]["agent"]["spec"].clone();
    put["revision"] = json!(format!("sha256-{:x}", Sha256::digest(spec.to_string())));
    put["spec"] = spec;
    let blocked = fixture.put_and_create(&put).await;
    let agent_config = agent.record();
    let blocked_config = blocked.record();
    assert_eq!(
        blocked_config["config"]["resources"],
        agent_config["config"]["resources"]
    );
    assert_eq!(
        blocked_config["config"]["egress"]["mode"],
        "deny_by_default"
    );
    assert!(blocked_config["warm_profile"].is_null());
    assert_ne!(blocked.run("test -e /root/agent-warm-pool").exit_code, 0);
    blocked.assert_internet_packets_are_dropped();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated KVM, the installed guest-access helper and fixture passkey pins"]
async fn approved_open_type_obeys_the_real_server_switch() {
    assert_eq!(
        env::var("PP_TEST_ISOLATED_TYPE_SWITCH").as_deref(),
        Ok("1"),
        "the switch must be mounted in an isolated network and filesystem fixture"
    );
    let switch = |args: &[&str]| {
        let output = Command::new(SWITCH).args(args).output().unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    switch(&["close"]);
    let fixture = Fixture::open(false).await;
    let put = fixtures()["runtime_put_open"].clone();
    let (status, error) = response(
        &fixture.app.management,
        "PUT",
        "/hosted/v1/types",
        put.clone(),
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::FORBIDDEN, "{error}");
    assert_eq!(error["code"], "type_internet_disabled");
    switch(&["trial"]);
    switch(&["commit", "on"]);
    let open = fixture.put_and_create(&put).await;
    assert_eq!(open.run(INTERNET_PROBE).exit_code, 0);
    switch(&["close"]);
    assert_ne!(open.run(INTERNET_PROBE).exit_code, 0);
}
