#![cfg(target_os = "linux")]

use axum::{
    Router,
    body::{Body, to_bytes},
    http::Request,
};
use pp_api::{ExecRequest, ExecResult};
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
use std::{
    env, fs,
    num::{NonZeroU16, NonZeroU32, NonZeroUsize},
    os::unix::fs::MetadataExt,
    path::PathBuf,
    sync::Arc,
};
use tower::ServiceExt;
use uuid::Uuid;

const LIFECYCLE: &str = "kvm-types-lifecycle";
const NODE: &str = "kvm-types-node";
const MIB: u64 = 1024 * 1024;

struct Fixture {
    app: HostedLifecycle,
    vmm: Arc<Firecracker>,
    node: tokio::task::JoinHandle<()>,
    _work: tempfile::TempDir,
}

struct Sandbox<'a> {
    vmm: &'a Firecracker,
    id: Uuid,
}

impl Drop for Sandbox<'_> {
    fn drop(&mut self) {
        let _ = self.vmm.delete(self.id);
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.node.abort();
    }
}

impl Fixture {
    async fn open() -> Self {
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
        let sandboxes = work.path().join("s");
        for directory in [&database, &state, &sandboxes] {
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
        agent.start = pp_profile::StartMode::Cold;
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
            _work: work,
        }
    }

    async fn browser(&self) -> Sandbox<'_> {
        let fixtures: Value = serde_json::from_str(include_str!(
            "../../../contracts/runtime-api/sandbox-types/v1/hosted-types.fixtures.json"
        ))
        .unwrap();
        let put = &fixtures["runtime_put"];
        let result = request(&self.app.management, "PUT", "/hosted/v1/types", put.clone()).await;
        assert_eq!(result["result"], "applied");
        self.create("browser", put["revision"].as_str().unwrap())
            .await
    }

    async fn create(&self, profile_id: &str, revision: &str) -> Sandbox<'_> {
        let now = pp_vmm::unix_millis().unwrap();
        let operation = Uuid::new_v4();
        let outcome = request(&self.app.management, "POST", "/hosted/v1/sandboxes", json!({
            "attempt":{"account_id":"test-account","host_id":"test-host","attempt_key":operation,
                "operation_id":operation},
            "budget":{"deadline_ms":now+30000,"remaining_ms":30000},
            "profile_id":profile_id,"profile_revision":revision,"metadata":{}
        })).await;
        assert_eq!(outcome["state"], "ready", "{outcome}");
        assert_eq!(outcome["sandbox"]["profile_id"], profile_id);
        assert_eq!(outcome["sandbox"]["profile_revision"], revision);
        Sandbox {
            vmm: &self.vmm,
            id: serde_json::from_value(outcome["sandbox"]["target"]["sandbox_id"].clone()).unwrap(),
        }
    }
}

async fn request(app: &Router, method: &str, path: &str, body: Value) -> Value {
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
    assert!(status.is_success(), "{status}: {response}");
    response
}

impl Sandbox<'_> {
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
    let fixture = Fixture::open().await;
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
    let fixture = Fixture::open().await;
    let agent = fixture.create("agent", "enrolled-agent-r1").await;
    let browser = fixture.browser().await;
    let probe = "timeout 5 bash -c 'true >/dev/tcp/1.1.1.1/443'";
    let open = agent.run(probe);
    assert_eq!(open.exit_code, 0, "open control: {}", open.stderr);
    let blocked = browser.run(probe);
    assert_ne!(blocked.exit_code, 0, "blocked type reached the Internet");
}
