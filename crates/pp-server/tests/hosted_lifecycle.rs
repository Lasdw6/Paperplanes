use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use pp_api::hosted::{self as wire, CreateOutcome, DeleteOutcome, PatchOutcome, RejectionReason};
use pp_server::{HostedLifecycle, HostedManagementCredentials, RuntimeToken, hosted_lifecycle};
use pp_store::{HostedAdmission, HostedLimits, PreparedReservation, Store, StoreError};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    num::NonZeroU32,
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tower::ServiceExt;

const MANAGEMENT: &str = "test-lifecycle";
const DELETE: &str = "test-customer-delete";
const STANDALONE: &str = "test-standalone";

#[tokio::test]
async fn hosted_drain_fences_standalone_creates_across_restart() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("runtime.sqlite");
    let app = open(&db, 2).await;
    let set_drain = |draining| wire::SetDrain {
        account_id: "acme".into(),
        host_id: "host-1".into(),
        budget: budget(),
        mutation_id: format!("drain-{draining}"),
        draining,
    };
    assert_eq!(
        request(
            &app.management,
            "PUT",
            "/hosted/v1/drain",
            MANAGEMENT,
            set_drain(true)
        )
        .await
        .status(),
        StatusCode::OK
    );
    drop(app);
    let app = open(&db, 2).await;
    let create = || {
        request(
            &app.standalone,
            "POST",
            "/v0/sandboxes",
            STANDALONE,
            json!({"profile_id": "agent"}),
        )
    };
    assert_eq!(create().await.status(), StatusCode::CONFLICT);
    assert_eq!(
        request(
            &app.management,
            "PUT",
            "/hosted/v1/drain",
            MANAGEMENT,
            set_drain(false)
        )
        .await
        .status(),
        StatusCode::OK
    );
    assert_eq!(create().await.status(), StatusCode::CREATED);
}

async fn open_store(path: &Path) -> Store {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match Store::open(path, "local") {
                Ok(store) => break store,
                Err(StoreError::Locked(_)) => tokio::time::sleep(Duration::from_millis(10)).await,
                Err(error) => panic!("could not open test store: {error}"),
            }
        }
    })
    .await
    .expect("the previous runtime releases its store lock")
}

async fn open(path: &Path, max: u32) -> HostedLifecycle {
    open_with_disk_limit(path, max, 500 * 1024).await
}

async fn open_with_disk_limit(path: &Path, max: u32, disk_limit_mib: u32) -> HostedLifecycle {
    hosted_router(open_store(path).await, max, disk_limit_mib)
}

fn hosted_router(store: Store, max: u32, disk_limit_mib: u32) -> HostedLifecycle {
    hosted_router_with_reclaim(store, max, disk_limit_mib, false)
}

fn hosted_router_with_reclaim(
    store: Store,
    max: u32,
    disk_limit_mib: u32,
    reclaim: bool,
) -> HostedLifecycle {
    let mut profiles = pp_profile::built_in_profiles().unwrap();
    if reclaim {
        let agent = profiles
            .iter_mut()
            .find(|profile| profile.id == "agent")
            .unwrap();
        agent.admission.max_per_node = agent
            .admission
            .max_per_node
            .max(NonZeroU32::new(max).unwrap());
    }
    hosted_lifecycle(
        store,
        RuntimeToken::new(STANDALONE).unwrap(),
        &profiles,
        None,
        NonZeroU32::new(max).unwrap(),
        {
        let mut enrollment: pp_server::HostedEnrollment = serde_json::from_value(json!({
            "account_id": "acme", "host_id": "host-1", "data_origin": "https://host.example",
            "trust_root_id": "root-1", "retained_disk_limit_mib": disk_limit_mib,
            "profiles": {
                "agent": {"revision": "rev-1", "lease": {"default_seconds": 60, "maximum_seconds": 120}},
                "legacy-cpu": {"revision": "rev-1", "lease": {"default_seconds": 60, "maximum_seconds": 120}}
            }
        })).unwrap();
        enrollment.reclaim_finished_sandboxes = reclaim;
        enrollment
        },
        HostedManagementCredentials {
            lifecycle: RuntimeToken::new(MANAGEMENT).unwrap(),
            customer_delete: RuntimeToken::new(DELETE).unwrap(),
        },
    ).unwrap()
}

fn fixture() -> wire::Create {
    let samples: Value = serde_json::from_str(include_str!(
        "../../../contracts/runtime-api/hosted-v1/conformance.json"
    ))
    .unwrap();
    let mut input: wire::Create =
        serde_json::from_value(samples["cases"]["lost_reply"][0]["request"]["value"].clone())
            .unwrap();
    input.timeout_seconds = None;
    input.budget = budget();
    input
}

fn budget() -> wire::Budget {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    wire::Budget {
        deadline_ms: now + 30_000,
        remaining_ms: 30_000,
    }
}

async fn request(
    app: &Router,
    method: &str,
    path: &str,
    token: &str,
    body: impl Serialize,
) -> axum::response::Response {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("Authorization", format!("Bearer {token}"))
        .header("Content-Type", "application/json")
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    app.clone().oneshot(request).await.unwrap()
}

async fn posted<T: DeserializeOwned>(
    app: &Router,
    path: &str,
    token: &str,
    body: impl Serialize,
) -> T {
    read(request(app, "POST", path, token, body).await).await
}

async fn read<T: DeserializeOwned>(reply: axum::response::Response) -> T {
    let status = reply.status();
    let body = to_bytes(reply.into_body(), 1024 * 1024).await.unwrap();
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    serde_json::from_slice(&body).unwrap()
}

const CREATE_PATH: &str = "/hosted/v1/sandboxes";
const STATUS_PATH: &str = "/hosted/v1/create-status";
const GET_PATH: &str = "/hosted/v1/sandboxes/get";
const DELETE_PATH: &str = "/hosted/v1/sandboxes/delete";

fn ready(outcome: CreateOutcome) -> wire::Sandbox {
    match outcome {
        CreateOutcome::Ready { sandbox, .. } => *sandbox,
        other => panic!("expected ready, got {other:?}"),
    }
}

#[tokio::test]
async fn capacity_requires_lifecycle_credentials_and_measurement_support() {
    let dir = tempfile::tempdir().unwrap();
    let app = open(&dir.path().join("runtime.sqlite"), 2).await;
    for (token, expected) in [
        (MANAGEMENT, StatusCode::SERVICE_UNAVAILABLE),
        (DELETE, StatusCode::FORBIDDEN),
        (STANDALONE, StatusCode::FORBIDDEN),
    ] {
        assert_eq!(
            request(&app.management, "GET", "/hosted/v1/capacity", token, ())
                .await
                .status(),
            expected,
        );
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn measured_capacity_survives_hosted_drain_and_teardown_fence() {
    use axum::{Json, routing::post};
    use std::os::unix::fs::MetadataExt;

    let dir = tempfile::tempdir().unwrap();
    let socket_path = dir.path().join("node.sock");
    let db = dir.path().join("runtime.sqlite");
    let socket = tokio::net::UnixListener::bind(&socket_path).unwrap();
    let uid = std::fs::metadata(&socket_path).unwrap().uid();
    let mib = 1_048_576u64;
    let node = Router::new().route("/node", post(move |Json(frame): Json<Value>| async move {
        let response = match frame["message"]["operation"].as_str().unwrap() {
            "describe" => json!({"result": "capabilities", "value": {
                "pause": false, "snapshots": false, "vmm_version": "fixture", "cpu_model": "fixture"
            }}),
            "inventory" => json!({"result": "inventory", "value": {"machines": [], "untracked_jails": []}}),
            "hosted_create" => json!({"result": "host_capacity", "value": {
                "resource": "disk", "limit": 120_000, "current": 119_000
            }}),
            "delete" => json!({"result": "ok"}),
            "admission_capacity" => {
                assert_eq!(frame["message"]["profile"]["id"], "agent");
                json!({"result": "admission_capacity", "value": {
                    "capacity": {"slots": 7, "cpu_millis": 8000, "memory_bytes": 13_652 * mib, "disk_bytes": 50_000 * mib},
                    "headroom": {"slots": 7, "cpu_millis": 8000, "memory_bytes": 13_652 * mib, "disk_bytes": 48_000 * mib}
                }})
            }
            _ => panic!("unexpected node operation {frame}"),
        };
        Json(json!({"node_protocol_version": pp_api::NODE_PROTOCOL_VERSION, "message": response}))
    }));
    let server = tokio::spawn(async move {
        axum::serve(socket, node).await.unwrap();
    });
    let open = |store| {
        let socket_path = socket_path.clone();
        tokio::task::spawn_blocking(move || {
            let node = pp_server::NodeClient::new(socket_path, uid, "node-fixture".into()).unwrap();
            hosted_lifecycle(
                store, RuntimeToken::new(STANDALONE).unwrap(), &pp_profile::built_in_profiles().unwrap(),
                Some(node), NonZeroU32::new(6).unwrap(),
                serde_json::from_value(json!({
                    "account_id": "acme", "host_id": "host-1", "data_origin": "https://host.example",
                    "trust_root_id": "root-1", "retained_disk_limit_mib": 40_000,
                    "profiles": {"agent": {"revision": "rev-1", "lease": {"default_seconds": 60, "maximum_seconds": 120}}}
                })).unwrap(),
                HostedManagementCredentials {
                    lifecycle: RuntimeToken::new(MANAGEMENT).unwrap(),
                    customer_delete: RuntimeToken::new(DELETE).unwrap(),
                },
            ).unwrap().management
        })
    };

    async fn capacity(app: &Router) -> Value {
        let response = request(app, "GET", "/hosted/v1/capacity", MANAGEMENT, ()).await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    let app = open(open_store(&db).await).await.unwrap();
    let totals = json!({"slots": 6, "cpu_millis": 8000, "memory_bytes": 13_652 * mib, "disk_bytes": 40_000 * mib});
    assert_eq!(
        capacity(&app).await,
        json!({"capacity": totals, "headroom": totals})
    );
    let create = unique_create("node-disk-pressure");
    let rejection: CreateOutcome = posted(&app, CREATE_PATH, MANAGEMENT, &create).await;
    assert!(matches!(
        rejection,
        CreateOutcome::Rejected {
            reason: RejectionReason::Capacity,
            ..
        }
    ));
    assert_eq!(
        posted::<CreateOutcome>(&app, CREATE_PATH, MANAGEMENT, create).await,
        rejection
    );
    let response = request(
        &app,
        "PUT",
        "/hosted/v1/drain",
        MANAGEMENT,
        wire::SetDrain {
            account_id: "acme".into(),
            host_id: "host-1".into(),
            budget: budget(),
            mutation_id: "drain".into(),
            draining: true,
        },
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut draining = totals.clone();
    draining["slots"] = json!(0);
    assert_eq!(
        capacity(&app).await,
        json!({"capacity": totals, "headroom": draining})
    );
    let response = request(
        &app,
        "PUT",
        "/hosted/v1/drain",
        MANAGEMENT,
        wire::SetDrain {
            account_id: "acme".into(),
            host_id: "host-1".into(),
            budget: budget(),
            mutation_id: "resume".into(),
            draining: false,
        },
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    drop(app);

    let mut store = open_store(&db).await;
    store
        .acquire_teardown_fence(
            "capacity-test",
            30_000,
            budget().deadline_ms - 30_000,
            b"fixture-token",
        )
        .unwrap();
    let app = open(store).await.unwrap();
    assert_eq!(
        capacity(&app).await,
        json!({"capacity": totals, "headroom": draining})
    );
    server.abort();
}

#[tokio::test]
async fn invalid_vcpus_do_not_create_a_hosted_attempt_or_claim_capacity() {
    let mut store = Store::in_memory("local").unwrap();
    let mut legacy = pp_profile::built_in_profiles().unwrap().remove(0);
    legacy.id = "legacy-cpu".into();
    legacy.resources.vcpu = 33.try_into().unwrap();
    let disk_limit = legacy.resources.disk_mb.get();
    store
        .register_catalog(
            &[legacy],
            &pp_api::Node {
                id: "local-fake".into(),
                state: pp_api::NodeState::Ready,
                protocol_version: pp_api::NODE_PROTOCOL_VERSION.into(),
            },
        )
        .unwrap();
    let routers = hosted_router(store, 1, disk_limit);
    let app = &routers.management;
    let mut create = fixture();
    let mut override_body = serde_json::to_value(&create).unwrap();
    override_body["vcpu"] = json!(1.5);
    let response = request(app, "POST", CREATE_PATH, MANAGEMENT, override_body).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    create.profile_id = "legacy-cpu".into();
    let response = request(app, "POST", CREATE_PATH, MANAGEMENT, &create).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = to_bytes(response.into_body(), 1024).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({"code": "invalid_request", "message": pp_profile::INVALID_VCPU_MESSAGE})
    );
    let outcome: CreateOutcome = posted(
        app,
        STATUS_PATH,
        MANAGEMENT,
        wire::CreateStatus {
            attempt: create.attempt.clone(),
            fence_if_missing: false,
        },
    )
    .await;
    assert!(matches!(outcome, CreateOutcome::Unknown { .. }));

    create.profile_id = "agent".into();
    let sandbox = ready(posted(app, CREATE_PATH, MANAGEMENT, create).await);
    assert_eq!(sandbox.profile_id, "agent");
}

#[tokio::test]
async fn lost_reply_duplicate_and_restart_keep_one_identity_and_fence_rejections() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("runtime.sqlite");
    let routers = open(&db, 1).await;
    let app = &routers.management;
    let mut create = fixture();
    let replay = create.clone();
    let (lost_reply, retry) = tokio::join!(
        request(app, "POST", CREATE_PATH, MANAGEMENT, &create),
        posted::<CreateOutcome>(app, CREATE_PATH, MANAGEMENT, &replay),
    );
    assert_eq!(lost_reply.status(), StatusCode::OK);
    drop(lost_reply);
    let status = wire::CreateStatus {
        attempt: create.attempt.clone(),
        fence_if_missing: false,
    };
    let original = ready(posted(app, STATUS_PATH, MANAGEMENT, &status).await);
    if let CreateOutcome::Ready { .. } = retry {
        assert_eq!(ready(retry), original);
    } else {
        assert!(matches!(retry, CreateOutcome::Pending { .. }));
    }
    create.budget.remaining_ms = 1;
    assert_eq!(
        ready(posted(app, CREATE_PATH, MANAGEMENT, &create).await),
        original
    );
    create.metadata.insert("pipeline".into(), "changed".into());
    assert!(matches!(
        posted(app, CREATE_PATH, MANAGEMENT, &create).await,
        CreateOutcome::Rejected {
            reason: RejectionReason::IdempotencyConflict,
            ..
        }
    ));
    create.attempt.attempt_key = "capacity".into();
    create.attempt.operation_id = "capacity".into();
    create.budget = budget();
    assert!(matches!(
        posted(app, CREATE_PATH, MANAGEMENT, &create).await,
        CreateOutcome::Rejected {
            reason: RejectionReason::Capacity,
            ..
        }
    ));

    drop(routers);
    let app = open(&db, 1).await.management;
    assert_eq!(
        ready(posted(&app, STATUS_PATH, MANAGEMENT, &status).await).target,
        original.target
    );
    let recovered: wire::Sandbox = posted(
        &app,
        GET_PATH,
        MANAGEMENT,
        wire::Get {
            target: original.target,
        },
    )
    .await;
    assert_eq!(recovered.state, wire::SandboxState::Stopped);
    assert_eq!(recovered.revision, 2);
    assert!(matches!(
        posted(&app, CREATE_PATH, MANAGEMENT, &create).await,
        CreateOutcome::Rejected {
            reason: RejectionReason::Capacity,
            ..
        }
    ));
    create.attempt.attempt_key = "replacement".into();
    assert_ne!(
        ready(posted(&app, CREATE_PATH, MANAGEMENT, create).await).target,
        recovered.target
    );
}

#[tokio::test]
async fn a_missing_attempt_can_be_fenced_and_late_create_cannot_admit_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("runtime.sqlite");
    let app = open(&db, 1).await.management;
    let mut create = fixture();
    let mut status = wire::CreateStatus {
        attempt: create.attempt.clone(),
        fence_if_missing: false,
    };
    assert!(matches!(
        posted(&app, STATUS_PATH, MANAGEMENT, &status).await,
        CreateOutcome::Unknown { .. }
    ));
    status.fence_if_missing = true;
    let fence = posted::<CreateOutcome>(&app, STATUS_PATH, MANAGEMENT, &status).await;
    assert!(matches!(fence, CreateOutcome::FencedNoEffect { .. }));
    drop(app);

    let app = open(&db, 1).await.management;
    status.fence_if_missing = false;
    assert_eq!(
        posted::<CreateOutcome>(&app, STATUS_PATH, MANAGEMENT, status).await,
        fence
    );
    create.budget = budget();
    assert_eq!(
        posted::<CreateOutcome>(&app, CREATE_PATH, MANAGEMENT, &create).await,
        fence
    );
    create.attempt.operation_id = "different-operation".into();
    assert!(matches!(
        posted(&app, CREATE_PATH, MANAGEMENT, &create).await,
        CreateOutcome::Rejected {
            reason: RejectionReason::IdempotencyConflict,
            ..
        }
    ));
    create.attempt.attempt_key = "different-attempt".into();
    let original = ready(posted(&app, CREATE_PATH, MANAGEMENT, &create).await);
    assert_eq!(
        ready(
            posted(
                &app,
                STATUS_PATH,
                MANAGEMENT,
                wire::CreateStatus {
                    attempt: create.attempt,
                    fence_if_missing: true,
                }
            )
            .await
        )
        .target,
        original.target,
    );
}

#[tokio::test]
async fn lease_changes_expiry_and_scoped_deletes_replay_once() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("runtime.sqlite");
    let routers = open(&db, 1).await;
    let app = &routers.management;
    let mut create = fixture();
    create.timeout_seconds = Some(1);
    let original = ready(posted(app, CREATE_PATH, MANAGEMENT, &create).await);
    let target = original.target.clone();
    let ready_at = time::OffsetDateTime::parse(
        &original.lease.ready_at,
        &time::format_description::well_known::Rfc3339,
    )
    .unwrap();
    let expires = time::OffsetDateTime::parse(
        &original.lease.expires_at,
        &time::format_description::well_known::Rfc3339,
    )
    .unwrap();
    assert_eq!(expires - ready_at, time::Duration::seconds(1));
    let mut patch = wire::Patch {
        target: target.clone(),
        budget: budget(),
        mutation_id: "edit".into(),
        expected_revision: 1,
        metadata: Some([("pipeline".into(), "updated".into())].into()),
        expires_at: Some(original.lease.expires_at.clone()),
    };
    let apply = |patch: wire::Patch| async {
        read::<PatchOutcome>(request(app, "PATCH", CREATE_PATH, MANAGEMENT, patch).await).await
    };
    let result = apply(patch.clone()).await;
    assert!(matches!(&result, PatchOutcome::Applied { sandbox, .. } if sandbox.revision == 2));
    assert_eq!(apply(patch.clone()).await, result);
    patch.mutation_id = "new-edit".into();
    assert!(
        matches!(apply(patch.clone()).await, PatchOutcome::Rejected { reason, .. } if reason == "revision_mismatch")
    );
    let v0_exec = format!("/v0/sandboxes/{}/exec", target.sandbox_id);
    assert_eq!(
        request(
            &routers.standalone,
            "POST",
            &v0_exec,
            STANDALONE,
            json!({"argv": ["true"]})
        )
        .await
        .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        request(
            &routers.standalone,
            "POST",
            CREATE_PATH,
            STANDALONE,
            &create
        )
        .await
        .status(),
        StatusCode::NOT_FOUND
    );

    tokio::time::sleep(Duration::from_millis(1300)).await;
    let expired: wire::Sandbox = posted(
        app,
        GET_PATH,
        MANAGEMENT,
        wire::Get {
            target: target.clone(),
        },
    )
    .await;
    assert_eq!(expired.state, wire::SandboxState::Expired);
    assert_eq!(expired.revision, 3);
    patch.mutation_id = "late-edit".into();
    patch.expected_revision = 3;
    assert!(
        matches!(apply(patch).await, PatchOutcome::Rejected { reason, .. } if reason == "invalid_state")
    );
    create.attempt.attempt_key = "after-expiry".into();
    let replacement = ready(posted(app, CREATE_PATH, MANAGEMENT, create).await);

    let mut delete = wire::Delete {
        target,
        budget: budget(),
        operation_id: "delete".into(),
        originating_key_id: "key-1".into(),
    };
    assert_eq!(
        request(app, "POST", DELETE_PATH, MANAGEMENT, &delete)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    let mut foreign = delete.clone();
    foreign.target.account_id = "other-account".into();
    assert!(
        matches!(posted(app, DELETE_PATH, DELETE, foreign).await, DeleteOutcome::Rejected { reason, .. } if reason == "not_found")
    );
    let result: DeleteOutcome = posted(app, DELETE_PATH, DELETE, &delete).await;
    assert!(matches!(result, DeleteOutcome::Absent { .. }));
    assert_eq!(
        posted::<DeleteOutcome>(app, DELETE_PATH, DELETE, &delete).await,
        result
    );
    delete.target = replacement.target;
    assert!(matches!(posted(app, DELETE_PATH, DELETE, delete).await,
        DeleteOutcome::Rejected { reason, .. } if reason == "operation_conflict"));
}

#[tokio::test]
async fn pending_delete_checks_the_retry_deadline_and_keeps_its_receipt() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("runtime.sqlite");
    let sandbox = ready(
        posted(
            &open(&db, 1).await.management,
            CREATE_PATH,
            MANAGEMENT,
            fixture(),
        )
        .await,
    );
    let mut delete = wire::Delete {
        target: sandbox.target,
        budget: wire::Budget {
            deadline_ms: 0,
            remaining_ms: 0,
        },
        operation_id: "pending-delete".into(),
        originating_key_id: "key-1".into(),
    };
    let fingerprint = Sha256::digest(serde_json::to_vec(&delete).unwrap());
    let store = open_store(&db).await;
    assert!(
        store
            .begin_hosted_delete(pp_store::HostedMutation {
                account_id: &delete.target.account_id,
                host_id: &delete.target.host_id,
                purpose: "delete",
                resource: "",
                id: &delete.operation_id,
                fingerprint: &fingerprint,
            })
            .unwrap()
    );
    drop(store);

    let app = open(&db, 1).await.management;
    delete.budget = wire::Budget {
        deadline_ms: 1,
        remaining_ms: 1,
    };
    let outcome: DeleteOutcome = posted(&app, DELETE_PATH, DELETE, &delete).await;
    assert!(
        matches!(outcome, DeleteOutcome::Rejected { reason, .. } if reason == "deadline_exceeded")
    );
    delete.budget = budget();
    let outcome: DeleteOutcome = posted(&app, DELETE_PATH, DELETE, &delete).await;
    assert!(matches!(outcome, DeleteOutcome::Absent { .. }));
    delete.budget = wire::Budget {
        deadline_ms: 1,
        remaining_ms: 1,
    };
    assert_eq!(
        posted::<DeleteOutcome>(&app, DELETE_PATH, DELETE, delete).await,
        outcome
    );
}

#[tokio::test]
async fn customer_delete_hides_a_protected_hosted_record() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("runtime.sqlite");
    let create = fixture();
    let mut sandbox = ready(
        posted(
            &open(&db, 1).await.management,
            CREATE_PATH,
            MANAGEMENT,
            &create,
        )
        .await,
    );
    // Simulate a protected sandbox discovered in the local store. The hosted
    // patch route itself will never accept this label.
    let mut store = open_store(&db).await;
    let target = sandbox.target.clone();
    let mut record = store.hosted_record(&target).unwrap().unwrap();
    sandbox.metadata.insert("ppr.ignore".into(), "false".into());
    record.sandbox = sandbox;
    store
        .save_hosted_patch(
            pp_store::HostedMutation {
                account_id: &target.account_id,
                host_id: &target.host_id,
                purpose: "operator-test",
                resource: "local",
                id: "mark-protected",
                fingerprint: b"protected",
            },
            &json!({}),
            Some(&record),
        )
        .unwrap();
    drop(store);
    let routers = open(&db, 1).await;
    let delete = wire::Delete {
        target: target.clone(),
        budget: budget(),
        operation_id: "protected".into(),
        originating_key_id: "key-1".into(),
    };
    let outcome: DeleteOutcome = posted(&routers.management, DELETE_PATH, DELETE, delete).await;
    assert!(matches!(outcome, DeleteOutcome::Rejected { reason, .. } if reason == "not_found"));
    let path = format!("/v0/sandboxes/{}", target.sandbox_id);
    assert_eq!(
        request(&routers.standalone, "GET", &path, STANDALONE, json!({}))
            .await
            .status(),
        StatusCode::OK
    );
}

#[tokio::test]
async fn retired_disks_keep_their_quota_until_authorized_deletion() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("runtime.sqlite");
    let disk_mib = pp_profile::built_in_profiles()
        .unwrap()
        .into_iter()
        .find(|profile| profile.id == "agent")
        .unwrap()
        .resources
        .disk_mb
        .get();
    let app = open_with_disk_limit(&db, 2, disk_mib).await.management;
    let mut create = fixture();
    create.timeout_seconds = Some(1);
    let original = ready(posted(&app, CREATE_PATH, MANAGEMENT, &create).await);
    assert_eq!(
        ready(posted(&app, CREATE_PATH, MANAGEMENT, &create).await),
        original
    );

    let mut foreign = create.clone();
    foreign.attempt.account_id = "other-account".into();
    let lookup = wire::CreateStatus {
        attempt: foreign.attempt.clone(),
        fence_if_missing: false,
    };
    assert!(matches!(
        posted(&app, STATUS_PATH, MANAGEMENT, lookup).await,
        CreateOutcome::Unknown { .. }
    ));
    assert_eq!(
        request(&app, "POST", CREATE_PATH, MANAGEMENT, foreign)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );

    tokio::time::sleep(Duration::from_millis(1100)).await;
    let expired: wire::Sandbox = posted(
        &app,
        GET_PATH,
        MANAGEMENT,
        wire::Get {
            target: original.target.clone(),
        },
    )
    .await;
    assert_eq!(expired.state, wire::SandboxState::Expired);
    drop(app);
    let store = open_store(&db).await;
    let usage = store
        .hosted_capacity_usage("acme", "host-1", "local-fake", "agent")
        .unwrap();
    assert_eq!(
        (usage.active, usage.profile_active, usage.disk_mib),
        (0, 0, u64::from(disk_mib))
    );
    let app = hosted_router(store, 2, disk_mib).management;
    create.attempt.attempt_key = "quota-check".into();
    create.attempt.operation_id = "quota-check".into();
    create.budget = budget();
    assert!(matches!(
        posted(&app, CREATE_PATH, MANAGEMENT, &create).await,
        CreateOutcome::Rejected {
            reason: RejectionReason::Capacity,
            ..
        }
    ));

    assert!(matches!(
        posted(
            &app,
            DELETE_PATH,
            DELETE,
            wire::Delete {
                target: original.target,
                budget: budget(),
                operation_id: "delete-retained".into(),
                originating_key_id: "key-1".into(),
            }
        )
        .await,
        DeleteOutcome::Absent { .. }
    ));
    create.attempt.attempt_key = "quota-released".into();
    create.attempt.operation_id = "quota-released".into();
    assert!(matches!(
        posted(&app, CREATE_PATH, MANAGEMENT, create).await,
        CreateOutcome::Ready { .. }
    ));
}

#[tokio::test]
async fn recovery_fences_an_unfinished_hosted_reservation() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("runtime.sqlite");
    drop(open(&db, 1).await);
    let create = fixture();
    // Simulate a crash after reserving the key and slot, before the readiness commit.
    let mut store = open_store(&db).await;
    let pending = PreparedReservation::new(&pp_api::Sandbox {
        id: uuid::Uuid::new_v4(),
        profile_id: "agent".into(),
        template_id: "agent".into(),
        node_id: "local-fake".into(),
        state: pp_api::SandboxState::Running,
        labels: Default::default(),
        created_at_ms: create.budget.deadline_ms - 30_000,
    })
    .unwrap();
    assert!(matches!(
        store
            .admit_hosted(
                &create.attempt,
                &[1],
                &pending,
                HostedLimits {
                    max_per_node: 1,
                    max_sandboxes: 1,
                    disk_mib: 1,
                    max_disk_mib: 1,
                    reclaim_finished: false,
                },
                || Ok(None)
            )
            .unwrap(),
        HostedAdmission::Launch
    ));
    drop(store);
    let status = wire::CreateStatus {
        attempt: create.attempt,
        fence_if_missing: false,
    };
    let app = open(&db, 1).await.management;
    let released: CreateOutcome = posted(&app, STATUS_PATH, MANAGEMENT, &status).await;
    assert!(matches!(
        &released,
        CreateOutcome::Failed { attempt, reason, released_at: Some(timestamp) }
            if attempt == &status.attempt && reason == "interrupted_create" && timestamp.ends_with('Z')
    ));
    drop(app);
    let app = open(&db, 1).await.management;
    let after_restart: CreateOutcome = posted(&app, STATUS_PATH, MANAGEMENT, status).await;
    assert_eq!(released, after_restart);
    let mut fresh = fixture();
    fresh.attempt.attempt_key = "fresh-after-crash".into();
    assert!(matches!(
        posted(&app, CREATE_PATH, MANAGEMENT, fresh).await,
        CreateOutcome::Ready { .. }
    ));
}

#[tokio::test]
async fn hosted_snapshot_operations_reject_another_account_and_credential() {
    let app = hosted_router(Store::in_memory("local").unwrap(), 1, 500 * 1024).management;
    let sandbox = uuid::Uuid::new_v4();
    let snapshot = uuid::Uuid::new_v4();
    let mut create = fixture();
    create.attempt.account_id = "another-account".into();
    create.attempt.host_id = "host-1".into();
    for (operation, body) in [
        (
            "list",
            json!({"account_id": "another-account", "host_id": "host-1", "sandbox_id": sandbox}),
        ),
        (
            "get",
            json!({"account_id": "another-account", "host_id": "host-1", "sandbox_id": sandbox, "snapshot_id": snapshot}),
        ),
        (
            "restore",
            json!({"create": create, "source": {"sandbox_id": sandbox, "snapshot_id": snapshot}}),
        ),
        (
            "list",
            json!({"account_id": "acme", "host_id": "another-host", "sandbox_id": sandbox}),
        ),
    ] {
        let path = format!("/hosted/v1/snapshots/{operation}");
        assert_eq!(
            request(&app, "POST", &path, MANAGEMENT, body)
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
    }
    assert_eq!(
        request(
            &app,
            "POST",
            "/hosted/v1/snapshots/list",
            STANDALONE,
            json!({"account_id": "acme", "host_id": "host-1", "sandbox_id": sandbox})
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
}

fn disk_mib() -> u32 {
    pp_profile::built_in_profiles()
        .unwrap()
        .into_iter()
        .find(|profile| profile.id == "agent")
        .unwrap()
        .resources
        .disk_mb
        .get()
}

fn unique_create(key: impl Into<String>) -> wire::Create {
    let mut create = fixture();
    create.attempt.attempt_key = key.into();
    create.attempt.operation_id = create.attempt.attempt_key.clone();
    create
}

async fn terminal_inventory(app: &Router, include_terminal: bool) -> wire::InventoryPage {
    posted(
        app,
        "/hosted/v1/sandboxes/list",
        MANAGEMENT,
        json!({
            "account_id": "acme", "host_id": "host-1", "limit": 100,
            "include_terminal": include_terminal,
        }),
    )
    .await
}

async fn reclaimed(app: &Router) -> Vec<wire::TerminalObservation> {
    terminal_inventory(app, true)
        .await
        .terminal
        .unwrap()
        .into_iter()
        .filter(|entry| entry.deleted_at.is_some())
        .collect()
}

#[tokio::test]
async fn refills_sixteen_crash_stopped_disks_at_the_retained_limit() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("reclaim.sqlite");
    let limit = 16 * disk_mib();
    let app = hosted_router_with_reclaim(open_store(&db).await, 16, limit, true).management;
    let mut victims = std::collections::BTreeSet::new();
    for index in 0..16 {
        let sandbox = ready(
            posted(
                &app,
                CREATE_PATH,
                MANAGEMENT,
                unique_create(format!("before-{index}")),
            )
            .await,
        );
        victims.insert(sandbox.target.sandbox_id.to_string());
    }
    drop(app);
    let app = hosted_router_with_reclaim(open_store(&db).await, 16, limit, true).management;
    assert!(reclaimed(&app).await.is_empty());
    for index in 0..16 {
        ready(
            posted(
                &app,
                CREATE_PATH,
                MANAGEMENT,
                unique_create(format!("after-{index}")),
            )
            .await,
        );
    }
    let events = reclaimed(&app).await;
    assert_eq!(events.len(), 16);
    for event in events {
        assert_eq!(event.state, wire::SandboxState::Stopped);
        assert!(victims.remove(&event.sandbox_id.to_string()));
    }
    assert!(terminal_inventory(&app, false).await.terminal.is_none());
    assert!(victims.is_empty());
    drop(app);
    let usage = open_store(&db)
        .await
        .hosted_capacity_usage("acme", "host-1", "local-fake", "agent")
        .unwrap();
    assert_eq!((usage.active, usage.disk_mib), (16, u64::from(limit)));
}

#[tokio::test]
async fn concurrent_creates_reclaim_only_eligible_disks_oldest_first() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("reclaim.sqlite");
    let limit = 5 * disk_mib();
    let app = hosted_router_with_reclaim(open_store(&db).await, 5, limit, true).management;
    let mut boxes = Vec::new();
    for key in [
        "protected",
        "old-stopped",
        "pending-delete",
        "first-expired",
        "last-expired",
    ] {
        let mut create = unique_create(key);
        if key == "first-expired" {
            create.timeout_seconds = Some(59);
        }
        boxes.push(ready(posted(&app, CREATE_PATH, MANAGEMENT, create).await));
    }
    drop(app);
    let mut store = open_store(&db).await;
    let mut protected = store.hosted_record(&boxes[0].target).unwrap().unwrap();
    protected
        .sandbox
        .metadata
        .insert("ppr.ignore".into(), "false".into());
    store
        .save_hosted_patch(
            pp_store::HostedMutation {
                account_id: "acme",
                host_id: "host-1",
                purpose: "operator-test",
                resource: "local",
                id: "mark-protected",
                fingerprint: b"protected",
            },
            &json!({}),
            Some(&protected),
        )
        .unwrap();
    store.mark_sandbox_dead(boxes[0].target.sandbox_id).unwrap();

    store.mark_sandbox_dead(boxes[2].target.sandbox_id).unwrap();
    store
        .begin_hosted_delete_for(
            pp_store::HostedMutation {
                account_id: "acme",
                host_id: "host-1",
                purpose: "delete",
                resource: "",
                id: "pending",
                fingerprint: b"pending",
            },
            Some(boxes[2].target.sandbox_id),
        )
        .unwrap();
    store.mark_sandbox_dead(boxes[1].target.sandbox_id).unwrap();
    tokio::time::sleep(Duration::from_millis(5)).await;
    store
        .finish_hosted_expiry(boxes[3].target.sandbox_id)
        .unwrap();
    tokio::time::sleep(Duration::from_millis(5)).await;
    store
        .finish_hosted_expiry(boxes[4].target.sandbox_id)
        .unwrap();
    let standalone = pp_api::Sandbox {
        id: uuid::Uuid::new_v4(),
        template_id: "agent".into(),
        profile_id: "agent".into(),
        node_id: "local-fake".into(),
        state: pp_api::SandboxState::Running,
        labels: Default::default(),
        created_at_ms: 0,
    };
    store
        .reserve_sandbox(&PreparedReservation::new(&standalone).unwrap(), None, 6, 6)
        .unwrap();
    store
        .write_reservations([pp_store::ReservationWrite::Ready(standalone.id)])
        .unwrap()
        .results
        .pop()
        .unwrap()
        .unwrap();
    store.publish_sandbox(standalone.id).unwrap();
    store.mark_sandbox_dead(standalone.id).unwrap();
    let app = hosted_router_with_reclaim(store, 5, limit, true).management;

    let (one, two) = tokio::join!(
        posted(
            &app,
            CREATE_PATH,
            MANAGEMENT,
            unique_create("replacement-1")
        ),
        posted(
            &app,
            CREATE_PATH,
            MANAGEMENT,
            unique_create("replacement-2")
        ),
    );
    ready(one);
    ready(two);
    let first: std::collections::BTreeSet<_> = reclaimed(&app)
        .await
        .into_iter()
        .map(|entry| entry.sandbox_id)
        .collect();
    assert_eq!(
        first,
        std::collections::BTreeSet::from([boxes[1].target.sandbox_id, boxes[3].target.sandbox_id])
    );
    ready(
        posted(
            &app,
            CREATE_PATH,
            MANAGEMENT,
            unique_create("replacement-3"),
        )
        .await,
    );
    assert!(matches!(
        posted(
            &app,
            CREATE_PATH,
            MANAGEMENT,
            unique_create("replacement-4")
        )
        .await,
        CreateOutcome::Rejected {
            reason: RejectionReason::Capacity,
            ..
        }
    ));
    let victims = reclaimed(&app).await;
    assert_eq!(victims.len(), 3);
    assert!(
        victims
            .iter()
            .any(|entry| entry.sandbox_id == boxes[4].target.sandbox_id)
    );
    drop(app);
    let store = open_store(&db).await;
    assert!(!store.sandbox(standalone.id).unwrap().unwrap().1);
    for box_index in [0, 2] {
        assert!(
            !store
                .sandbox(boxes[box_index].target.sandbox_id)
                .unwrap()
                .unwrap()
                .1
        );
    }
}

#[tokio::test]
async fn restart_completes_journaled_reclaim_and_replays_the_same_receipt() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("reclaim.sqlite");
    let app = hosted_router_with_reclaim(open_store(&db).await, 2, disk_mib(), true).management;
    let original = ready(posted(&app, CREATE_PATH, MANAGEMENT, unique_create("victim")).await);
    drop(app);
    let mut store = open_store(&db).await;
    let id = original.target.sandbox_id;
    store.finish_hosted_expiry(id).unwrap();
    assert!(
        store
            .begin_hosted_reclaim("acme", "host-1", "local-fake", id, None)
            .unwrap()
    );
    assert_eq!(store.pending_hosted_reclaims().unwrap(), [(id, None)]);
    assert!(!store.sandbox(id).unwrap().unwrap().1);
    // The backend instance and its disk are gone; SQLite committed only the intent.
    drop(store);
    let app = hosted_router(open_store(&db).await, 2, disk_mib()).management;
    let receipt = reclaimed(&app).await;
    assert_eq!(receipt.len(), 1);
    assert_eq!(receipt[0].sandbox_id, id);
    ready(posted(&app, CREATE_PATH, MANAGEMENT, unique_create("replacement")).await);
    drop(app);
    let app = hosted_router(open_store(&db).await, 2, disk_mib()).management;
    assert_eq!(reclaimed(&app).await, receipt);
    assert!(terminal_inventory(&app, false).await.terminal.is_none());
}

#[tokio::test]
async fn insufficient_total_reclaim_keeps_every_finished_disk() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("reclaim.sqlite");
    let app = hosted_router_with_reclaim(open_store(&db).await, 3, 2 * disk_mib(), true).management;
    let eligible = ready(posted(&app, CREATE_PATH, MANAGEMENT, unique_create("eligible")).await);
    let owed = ready(posted(&app, CREATE_PATH, MANAGEMENT, unique_create("owed")).await);
    drop(app);
    let mut store = open_store(&db).await;
    store
        .finish_hosted_expiry(eligible.target.sandbox_id)
        .unwrap();
    store
        .require_hosted_stop_backup(owed.target.sandbox_id)
        .unwrap();
    store.finish_hosted_expiry(owed.target.sandbox_id).unwrap();

    let app = hosted_router_with_reclaim(store, 3, disk_mib(), true).management;
    assert!(matches!(
        posted(
            &app,
            CREATE_PATH,
            MANAGEMENT,
            unique_create("requires-both")
        )
        .await,
        CreateOutcome::Rejected {
            reason: RejectionReason::Capacity,
            ..
        }
    ));
    assert!(reclaimed(&app).await.is_empty());
    assert_eq!(terminal_inventory(&app, false).await.items.len(), 2);
}

#[tokio::test]
async fn an_owed_backup_blocks_reclaim_even_without_a_backup_service() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("reclaim.sqlite");
    let app = hosted_router_with_reclaim(open_store(&db).await, 2, disk_mib(), true).management;
    let victim = ready(
        posted(
            &app,
            CREATE_PATH,
            MANAGEMENT,
            unique_create("victim-owing-backup"),
        )
        .await,
    );
    drop(app);
    let mut store = open_store(&db).await;
    store
        .require_hosted_stop_backup(victim.target.sandbox_id)
        .unwrap();
    store
        .finish_hosted_expiry(victim.target.sandbox_id)
        .unwrap();
    let app = hosted_router_with_reclaim(store, 2, disk_mib(), true).management;
    assert!(matches!(
        posted(
            &app,
            CREATE_PATH,
            MANAGEMENT,
            unique_create("backup-blocks-create")
        )
        .await,
        CreateOutcome::Rejected {
            reason: RejectionReason::Capacity,
            ..
        }
    ));
    assert!(reclaimed(&app).await.is_empty());
}
