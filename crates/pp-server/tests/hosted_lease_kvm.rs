#![cfg(target_os = "linux")]

use pp_server::{
    HostedManagementCredentials, NodeClient, RuntimeToken, hosted_lifecycle, serve_api,
};
use pp_store::Store;
use std::{env, fs, num::NonZeroU32, path::PathBuf};

/// Child API process for bench/reliability/test-hosted-leases.mjs. The base
/// lifecycle branch can exercise the real management routes before the data CLI exists.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "launched by the isolated Firecracker lease acceptance test"]
async fn serve_lifecycle_kvm() {
    let directory = PathBuf::from(env::var_os("PP_LEASE_KVM_DIR").expect("test fixture directory"));
    let mut profiles = Vec::new();
    for entry in fs::read_dir(directory.join("profiles")).unwrap() {
        profiles.push(serde_json::from_slice(&fs::read(entry.unwrap().path()).unwrap()).unwrap());
    }
    let node = NodeClient::new(
        directory.join("proxy.sock"),
        0,
        fs::read_to_string(directory.join("node.token")).unwrap(),
    )
    .unwrap();
    let routers = hosted_lifecycle(
        Store::open(&directory.join("runtime.sqlite"), "local").unwrap(),
        RuntimeToken::new("kvm-standalone").unwrap(),
        &profiles,
        Some(node),
        NonZeroU32::MIN,
        serde_json::from_slice(&fs::read(directory.join("enrollment.json")).unwrap()).unwrap(),
        HostedManagementCredentials {
            lifecycle: RuntimeToken::new("kvm-lifecycle").unwrap(),
            customer_delete: RuntimeToken::new("kvm-delete").unwrap(),
        },
    )
    .unwrap();
    let management = tokio::net::TcpListener::bind("127.0.0.1:18081")
        .await
        .unwrap();
    let standalone = tokio::net::TcpListener::bind("127.0.0.1:18080")
        .await
        .unwrap();
    tokio::try_join!(
        serve_api(management, routers.management, std::future::pending()),
        serve_api(standalone, routers.standalone, std::future::pending()),
    )
    .unwrap();
}
