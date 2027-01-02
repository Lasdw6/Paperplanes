#![cfg(target_os = "linux")]

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode},
};
use pp_api::power::SleepState;
use pp_server::{NodeClient, RuntimeToken, node_router_shared, server_router};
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
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::{Duration, Instant},
};
use tower::ServiceExt;
use uuid::Uuid;

const TOKEN: &str = "kvm-interrupted-save";

struct Node {
    api: Router,
    vmm: Arc<Firecracker>,
    server: tokio::task::JoinHandle<()>,
}

async fn open(directory: &Path) -> Node {
    let binary = PathBuf::from(env::var_os("PP_WARM_POOL_TEST_FIRECRACKER").unwrap());
    let jailer = PathBuf::from(env::var_os("PP_WARM_POOL_TEST_JAILER").unwrap());
    let database = directory.join("db");
    fs::create_dir_all(&database).unwrap();
    let slots = NonZeroU32::new(2).unwrap();
    let mut vmm = Firecracker::open(
        &directory.join("assets"),
        &directory.join("state"),
        &directory.join("s"),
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
                max_weight_vcpus: NonZeroU16::MIN,
            },
            network_setup_concurrency: NonZeroUsize::new(2).unwrap(),
        },
    )
    .unwrap();
    vmm.set_sleep_options(true, 0);
    let vmm = Arc::new(vmm);
    let socket = directory.join("n.sock");
    let _ = fs::remove_file(&socket);
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let uid = fs::metadata(&socket).unwrap().uid();
    let router = node_router_shared(vmm.clone(), RuntimeToken::new(TOKEN).unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let api = tokio::task::spawn_blocking(move || {
        let mut profiles = pp_profile::built_in_profiles().unwrap();
        for profile in &mut profiles {
            profile.start = pp_profile::StartMode::Cold;
        }
        server_router(
            Store::open(&database.join("runtime.sqlite"), "local").unwrap(),
            RuntimeToken::new(TOKEN).unwrap(),
            &profiles,
            Some(NodeClient::new(socket, uid, TOKEN.into()).unwrap()),
            slots,
        )
        .unwrap()
    })
    .await
    .unwrap();
    Node { api, vmm, server }
}

impl Node {
    async fn call(&self, method: Method, path: &str, body: Value) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", format!("Bearer {TOKEN}"))
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = self.api.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        (status, serde_json::from_slice(&body).unwrap_or_default())
    }
}

// Starts a save that takes long, then dies without any cleanup.
async fn die_in_a_save(directory: &Path) -> ! {
    let node = open(directory).await;
    let (status, sandbox) = node
        .call(Method::POST, "/v0/sandboxes", json!({"profile_id":"agent"}))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{sandbox}");
    let id: Uuid = serde_json::from_value(sandbox["id"].clone()).unwrap();
    let (status, reply) = node
        .call(
            Method::POST,
            &format!("/v0/sandboxes/{id}/exec"),
            json!({"argv":["dd", "if=/dev/urandom", "of=/dev/shm/data", "bs=1M", "count=512"]}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let device = fs::metadata(directory.join("s")).unwrap().dev();
    let group = Path::new("/sys/fs/cgroup/paperplanes-vms").join(id.to_string());
    // Firecracker then has to wait for the disk while it saves.
    let used: u64 = fs::read_to_string(group.join("memory.current"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    fs::write(group.join("memory.high"), (used + (32 << 20)).to_string()).unwrap();
    fs::write(
        group.join("io.max"),
        format!(
            "{}:{} wbps={}",
            libc::major(device),
            libc::minor(device),
            25 << 20
        ),
    )
    .unwrap();
    let image = jails(directory)
        .join(id.to_string())
        .join("root/sleep-memory");
    std::thread::spawn(move || {
        loop {
            if fs::metadata(&image).is_ok_and(|image| image.blocks() * 512 > 8 << 20) {
                std::process::exit(72);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    });
    let policy = serde_json::from_value(json!({
        "enabled": true, "idle_seconds": 60, "max_sleep_seconds": 3600, "allow_background": false, "allow_connections": true
    }))
    .unwrap();
    let vmm = node.vmm.clone();
    let result = tokio::task::spawn_blocking(move || {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let result = vmm.sleep(id, policy);
            if Instant::now() > deadline
                || !matches!(
                    result,
                    Err(pp_vmm::VmmError::SleepBusy | pp_vmm::VmmError::IdleSleepRefused(_))
                )
            {
                return result;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    })
    .await
    .unwrap();
    panic!("the node was not stopped: {result:?}");
}

fn jails(directory: &Path) -> PathBuf {
    let binary = PathBuf::from(env::var_os("PP_WARM_POOL_TEST_FIRECRACKER").unwrap());
    directory
        .join("s/jails")
        .join(binary.canonicalize().unwrap().file_name().unwrap())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Firecracker, KVM and the isolated root-owned warm pool fixture"]
async fn the_api_deletes_a_sandbox_during_an_interrupted_save() {
    let directory = PathBuf::from(env::var_os("PP_WARM_POOL_TEST_DIR").unwrap());
    if env::var_os("PP_INTERRUPT_A_SAVE").is_some() {
        die_in_a_save(&directory).await;
    }
    let status = Command::new(env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "the_api_deletes_a_sandbox_during_an_interrupted_save",
            "--nocapture",
        ])
        .env("PP_INTERRUPT_A_SAVE", "1")
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(72));

    let node = open(&directory).await;
    let _reaper = node.vmm.start_exit_reaper().unwrap();
    let (_, list) = node.call(Method::GET, "/v0/sandboxes", json!(null)).await;
    let id: Uuid =
        serde_json::from_value(list["items"][0]["id"].clone()).unwrap_or_else(|_| panic!("{list}"));
    assert_eq!(
        node.vmm.sandbox_power(id).unwrap().power,
        SleepState::Sleeping
    );
    let path = format!("/v0/sandboxes/{id}");
    let (status, reply) = node.call(Method::DELETE, &path, json!(null)).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{reply}");
    assert!(node.vmm.sandbox_power(id).is_err());
    assert!(!jails(&directory).join(id.to_string()).exists());
    let (status, _) = node.call(Method::GET, &path, json!(null)).await;
    assert_ne!(status, StatusCode::OK);
    node.server.abort();
}
