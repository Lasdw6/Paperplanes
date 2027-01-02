//! Sleep and wake through the customer data API, with a real proof for every request.
use super::*;
use crate::node::lifecycle_tests::{
    FixtureSleepSupport, IdleSleepFixture, IdleTestRuntime, idle_enrollment,
    try_create_idle_hosted_bound,
};

struct Client {
    fixture: IdleTestRuntime,
    host: HostedState,
    verifier: Arc<Verifier>,
    app: Router,
    target: wire::Target,
    token: String,
    key: jws::SessionSigner,
    jwk: wire::PublicJwk,
}

fn session_token(verifier: &Verifier, target: &wire::Target, jkt: &str) -> String {
    let seconds = now_ms().unwrap() / 1000;
    let header = wire::SessionHeader {
        alg: "ES256".into(),
        typ: jws::SESSION.into(),
        kid: verifier.session_kid.clone(),
    };
    let claims = wire::TokenClaims {
        iss: ORIGIN.into(),
        aud: jws::AUDIENCE.into(),
        account_id: target.account_id.clone(),
        host_id: target.host_id.clone(),
        sub: target.sandbox_id,
        generation: target.generation,
        operations: vec![wire::DataOperation::Exec],
        cnf: wire::Confirmation { jkt: jkt.into() },
        grant_id: "grant-1".into(),
        jti: Uuid::new_v4().to_string(),
        iat: seconds,
        nbf: seconds,
        exp: seconds + 60,
    };
    verifier.session.sign(&header, &claims).unwrap()
}

struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    body: Value,
}

impl Client {
    async fn new() -> Self {
        Self::with_backups(None).await
    }

    async fn with_backups(policy: Option<crate::backup::Policy>) -> Self {
        Self::with_runtime(IdleTestRuntime::new(policy, false).await).await
    }

    async fn with_runtime(fixture: IdleTestRuntime) -> Self {
        let (_, key, jwk) = new_key();
        let binding = wire::BindingRequest {
            grant_id: "grant-1".into(),
            originating_key_id: "key-1".into(),
            client_key_thumbprint: jws::thumbprint(&jwk),
            operations: vec![wire::DataOperation::Exec],
            customer_intent: None,
        };
        let wire::CreateOutcome::Ready { sandbox, .. } = try_create_idle_hosted_bound(
            Arc::clone(&fixture.state.runtime),
            fixture.profile_id.clone(),
            "power".into(),
            None,
            Some(binding.clone()),
        )
        .await
        else {
            panic!("expected a hosted sandbox");
        };
        let target = sandbox.target;
        let store = fixture.state.runtime.store().unwrap();
        store
            .pin_hosted_data(&target.account_id, &target.host_id, b"fixture")
            .unwrap();
        drop(store);
        let verifier = Arc::new(Verifier::new(trust(new_key().2)).unwrap());
        let token = session_token(&verifier, &target, &binding.client_key_thumbprint);
        let host = HostedState {
            app: fixture.state.clone(),
            enrollment: Arc::new(idle_enrollment(&fixture.profile_id)),
            lifecycle: RuntimeToken::new("lifecycle").unwrap(),
            customer_delete: RuntimeToken::new("delete").unwrap(),
            placements: false,
            elastic: None,
        };
        let app = data_router(DataState {
            host: host.clone(),
            verifier: Arc::clone(&verifier),
            active: Arc::default(),
            wake_holds: Arc::default(),
            upload_bodies: Arc::default(),
            sleep_requests: Arc::default(),
            credentials: Arc::new(HostedDataCredentials {
                trust_admin: RuntimeToken::new("signers").unwrap(),
                local_operator: RuntimeToken::new("operator").unwrap(),
            }),
        });
        Self {
            fixture,
            host,
            verifier,
            app,
            target,
            token,
            key,
            jwk,
        }
    }

    fn send(&self, action: &str) -> tokio::task::JoinHandle<Answer> {
        self.request("POST", action, Body::empty())
    }

    fn request(
        &self,
        method: &'static str,
        action: &str,
        body: Body,
    ) -> tokio::task::JoinHandle<Answer> {
        let route = format!("{PREFIX}{}/{action}", self.target.sandbox_id);
        let proof = sign_proof(
            &self.key,
            &self.jwk,
            method,
            &format!("https://host.example{route}"),
            now_ms().unwrap() / 1000,
            Some(&self.token),
            None,
        );
        let request = Request::builder()
            .method(method)
            .uri(route)
            .header(header::AUTHORIZATION, format!("DPoP {}", self.token))
            .header(DPOP, proof)
            .header(header::CONTENT_TYPE, "application/json")
            .body(body)
            .unwrap();
        let app = self.app.clone();
        tokio::spawn(async move {
            let response = app.oneshot(request).await.unwrap();
            let (parts, body) = response.into_parts();
            let body = axum::body::to_bytes(body, 4096).await.unwrap();
            Answer {
                status: parts.status,
                headers: parts.headers,
                body: serde_json::from_slice(&body).unwrap(),
            }
        })
    }

    async fn sleep(&self, boot: u64) {
        let slept = self.send("sleep").await.unwrap();
        assert_eq!(slept.status, StatusCode::OK, "{}", slept.body);
        assert_eq!(slept.body, json!({"state":"asleep","boot":boot}));
    }

    fn lose_memory(&self) {
        let id = self.target.sandbox_id;
        self.fixture.control.lost_memory.lock().unwrap().insert(id);
    }

    fn hold_wake(
        &self,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        std::sync::mpsc::Sender<()>,
    ) {
        IdleSleepFixture::hold_next(&self.fixture.control.wake_gate, self.target.sandbox_id)
    }
}

/// The wake order that a control plane sends for the owner.
async fn order_wake(host: HostedState, target: wire::Target) -> Answer {
    let body = json!({"target":target,"allow_memory_loss":true});
    order(host, "wake", "lifecycle", body).await
}

/// The delete order that a control plane sends for the owner.
async fn order_delete(host: HostedState, target: wire::Target, budget_ms: u64) -> Answer {
    let body = json!({
        "target": target, "operation_id": "delete-1", "originating_key_id": "key-1",
        "budget": {"deadline_ms": now_ms().unwrap() + budget_ms, "remaining_ms": budget_ms},
    });
    order(host, "delete", "delete", body).await
}

async fn order(host: HostedState, action: &str, credential: &str, body: Value) -> Answer {
    let request = Request::builder()
        .method("POST")
        .uri(format!("/hosted/v1/sandboxes/{action}"))
        .header(header::AUTHORIZATION, format!("Bearer {credential}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = management_router(host).oneshot(request).await.unwrap();
    let (parts, body) = response.into_parts();
    let body = axum::body::to_bytes(body, 4096).await.unwrap();
    Answer {
        status: parts.status,
        headers: parts.headers,
        body: serde_json::from_slice(&body).unwrap(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wake_order_waits_for_the_backup_after_an_automatic_sleep() {
    let client = Client::with_backups(Some(crate::backup::Policy {
        on_pause: true,
        retention_days: std::num::NonZeroU16::new(7),
        hosted: true,
        ..Default::default()
    }))
    .await;
    let id = client.target.sandbox_id;
    let control = &client.fixture.control;
    for ends_in_time in [true, false] {
        let (started, release) = control.hold_backup();
        let sleep = client.fixture.run(client.fixture.claim().await);
        tokio::time::timeout(Duration::from_secs(2), started)
            .await
            .unwrap()
            .unwrap();
        assert!(control.parked.lock().unwrap().contains_key(&id));
        let order = tokio::spawn(order_wake(client.host.clone(), client.target.clone()));
        if ends_in_time {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let waited = !order.is_finished();
            release.send(()).unwrap();
            let answer = order.await.unwrap();
            assert!(waited, "answered during the backup: {}", answer.body);
            assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
            assert_eq!(answer.body["memory_restored"], true);
        } else {
            let answer = order.await.unwrap();
            assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(answer.body["code"], "lifecycle_busy");
            assert!(answer.headers.contains_key(header::RETRY_AFTER));
            assert!(control.parked.lock().unwrap().contains_key(&id));
            release.send(()).unwrap();
        }
        sleep.await.unwrap();
    }
    let answer = order_wake(client.host.clone(), client.target.clone()).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    assert!(!control.parked.lock().unwrap().contains_key(&id));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_delete_order_is_refused_clearly_until_it_is_accepted() {
    use std::sync::atomic::Ordering;

    let client = Client::with_backups(Some(crate::backup::Policy {
        on_pause: true,
        retention_days: std::num::NonZeroU16::new(7),
        hosted: true,
        ..Default::default()
    }))
    .await;
    let id = client.target.sandbox_id;
    let control = &client.fixture.control;
    let runtime = &client.fixture.state.runtime;
    let delete = |budget_ms| order_delete(client.host.clone(), client.target.clone(), budget_ms);
    let exists = || {
        let store = runtime.read_store().unwrap();
        store.hosted_record(&client.target).unwrap().is_some()
    };

    // During the backup after an automatic sleep nothing is deleted, and the answer
    // comes before the caller stops listening.
    let (started, release) = control.hold_backup();
    let sleep = client.fixture.run(client.fixture.claim().await);
    tokio::time::timeout(Duration::from_secs(2), started)
        .await
        .unwrap()
        .unwrap();
    let answer = tokio::time::timeout(Duration::from_secs(4), delete(4_000))
        .await
        .expect("the answer came after the deadline of the order");
    assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(answer.body["code"], "lifecycle_busy");
    let message = answer.body["message"].as_str().unwrap();
    assert!(message.starts_with("the sandbox is busy"), "{message}");
    assert!(answer.headers.contains_key(header::RETRY_AFTER));
    assert!(exists());
    release.send(()).unwrap();
    sleep.await.unwrap();

    // From here on the server has accepted the delete. It never again says that the
    // order was not carried out, also when the sandbox is busy before the next try.
    control.delete_busy.store(true, Ordering::Release);
    let answer = delete(10_000).await;
    assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(answer.body["code"], "service_unavailable");
    let lock = runtime.sandbox_lock(id, "test").unwrap();
    let guard = lock.lock().unwrap();
    let answer =
        tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(delete(400)));
    drop(guard);
    assert_eq!(answer.status, StatusCode::CONFLICT, "{}", answer.body);
    assert_eq!(answer.body["code"], "conflict");

    control.delete_busy.store(false, Ordering::Release);
    let answer = delete(10_000).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    assert_eq!(answer.body["state"], "absent");
    assert_eq!(answer.body["operation_id"], "delete-1");
}

fn check_wake(answer: &Answer, boot: u64, started_from_disk: bool, lost_before: bool) {
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    assert_eq!(
        answer.body,
        json!({"state":"awake","boot":boot,"started_from_disk":started_from_disk})
    );
    assert_eq!(answer.headers["paperplanes-boot"], boot.to_string());
    // The header keeps reporting the loss for the whole boot.
    assert_eq!(
        answer.headers.contains_key("paperplanes-wake-reason"),
        lost_before
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wake_reports_only_what_it_did() {
    let client = Client::new().await;
    check_wake(&client.send("wake").await.unwrap(), 1, false, false);
    client.sleep(1).await;
    check_wake(&client.send("wake").await.unwrap(), 1, false, false);

    client.sleep(1).await;
    client.lose_memory();
    check_wake(&client.send("wake").await.unwrap(), 2, true, true);
    // Already awake, so this one did nothing.
    check_wake(&client.send("wake").await.unwrap(), 2, false, true);
    // This one used saved memory, on a boot that once started from disk.
    client.sleep(2).await;
    check_wake(&client.send("wake").await.unwrap(), 2, false, true);

    // A request that joins a wake reports how that wake went.
    for lost in [true, false] {
        let boot = client.send("sleep").await.unwrap().body["boot"]
            .as_u64()
            .unwrap();
        if lost {
            client.lose_memory();
        }
        let (started, release) = client.hold_wake();
        let first = client.send("wake");
        tokio::time::timeout(Duration::from_secs(2), started)
            .await
            .unwrap()
            .unwrap();
        let second = client.send("wake");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!first.is_finished() && !second.is_finished());
        release.send(()).unwrap();
        for answer in [first.await.unwrap(), second.await.unwrap()] {
            check_wake(&answer, boot + u64::from(lost), lost, true);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_request_waits_for_room_on_a_full_server() {
    use std::sync::atomic::Ordering;

    let client = Client::new().await;
    let full = &client.fixture.control.full;
    let id = client.target.sandbox_id;
    client.sleep(1).await;
    full.store(true, Ordering::Release);
    let runtime = Arc::clone(&client.fixture.state.runtime);
    let refused = tokio::task::spawn_blocking(move || runtime.wake_for_request(id, 1))
        .await
        .unwrap();
    assert!(matches!(refused, Err(RuntimeError::WakeCapacity)));

    let exec = Body::from(json!({"argv":["true"]}).to_string());
    let wake = client.send("wake");
    let exec = client.request("POST", "exec", exec);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!wake.is_finished() && !exec.is_finished());
    full.store(false, Ordering::Release);
    check_wake(&wake.await.unwrap(), 1, false, false);
    // This one got as far as the guest, which cannot run commands here.
    let exec = exec.await.unwrap();
    assert_eq!(exec.body["code"], "result_unavailable");
    assert!(!exec.headers.contains_key("x-paperplanes-queue-reason"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sandbox_that_cannot_come_back_is_not_a_full_queue() {
    use pp_vmm::ReturnFailure::{Claimed, Damaged, StorageUnavailable};

    let client = Client::new().await;
    client.sleep(1).await;
    let exec = || Body::from(json!({"argv":["true"]}).to_string());
    for (failure, status, code) in [
        (Damaged, StatusCode::CONFLICT, "conflict"),
        (Claimed, StatusCode::CONFLICT, "conflict"),
        (
            StorageUnavailable,
            StatusCode::SERVICE_UNAVAILABLE,
            "backup_unavailable",
        ),
    ] {
        *client.fixture.control.not_back.lock().unwrap() = Some(failure);
        for request in [client.send("wake"), client.request("POST", "exec", exec())] {
            let answer = request.await.unwrap();
            assert_eq!(answer.status, status, "{}", answer.body);
            assert_eq!(answer.body["code"], code);
            assert!(!answer.headers.contains_key("x-paperplanes-queue-reason"));
        }
        // The Console asks here.
        let order = json!({"target": client.target});
        let answer = manage(&client.host, "wake", order).await;
        assert_eq!((answer.0, &answer.1["code"]), (status, &json!(code)));
    }
    *client.fixture.control.not_back.lock().unwrap() = None;
    check_wake(&client.send("wake").await.unwrap(), 1, false, false);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sleep_finishes_after_its_client_leaves() {
    let client = Client::new().await;
    let id = client.target.sandbox_id;
    let control = Arc::clone(&client.fixture.control);
    let (started, release) = IdleSleepFixture::hold_next(&control.explicit_sleep_gate, id);
    let first = client.send("sleep");
    tokio::time::timeout(Duration::from_secs(2), started)
        .await
        .unwrap()
        .unwrap();
    first.abort();
    assert!(first.await.is_err_and(|error| error.is_cancelled()));
    let retry = client.send("sleep");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!retry.is_finished());
    release.send(()).unwrap();
    let slept = retry.await.unwrap();
    assert_eq!(slept.status, StatusCode::OK, "{}", slept.body);
    assert_eq!(slept.body, json!({"state":"asleep","boot":1}));
    // One save served both requests.
    let parked = control.parked.lock().unwrap()[&id];
    client.sleep(1).await;
    assert_eq!(control.parked.lock().unwrap()[&id], parked);
    assert_eq!(
        *control.events.lock().unwrap(),
        [(id, "explicit_sleep_finished")]
    );
    check_wake(&client.send("wake").await.unwrap(), 1, false, false);
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sleep_and_wake_wait_for_the_boot_confirmation() {
    let client = Client::new().await;
    client.sleep(1).await;
    let confirm = |boot| {
        let runtime = Arc::clone(&client.fixture.state.runtime);
        let target = client.target.clone();
        tokio::task::spawn_blocking(move || {
            let store = runtime.store().unwrap();
            store
                .require_boot_confirmation(&target.account_id, &target.host_id)
                .unwrap();
            assert!(store.confirm_placement(&target, boot).unwrap());
        })
    };
    // The record names another boot, as it does right after a host reboot.
    confirm(Uuid::new_v4()).await.unwrap();
    for action in ["sleep", "wake"] {
        let refused = client.send(action).await.unwrap();
        assert_eq!(refused.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            refused.headers["x-paperplanes-queue-reason"],
            "waiting_for_boot_confirmation"
        );
        assert!(refused.headers.contains_key(header::RETRY_AFTER));
    }
    let id = client.target.sandbox_id;
    let parked = &client.fixture.control.parked;
    assert!(parked.lock().unwrap().contains_key(&id));
    confirm(crate::machine_boot_id().unwrap()).await.unwrap();
    client.sleep(1).await;
    check_wake(&client.send("wake").await.unwrap(), 1, false, false);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_full_save_queue_is_reported_and_can_be_retried() {
    let client = Client::new().await;
    *client.fixture.control.sleep_reply.lock().unwrap() =
        Some(crate::node::NodeReply::SleepStorageBusy);
    let refused = client.send("sleep").await.unwrap();
    assert_eq!(refused.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        refused.headers["x-paperplanes-queue-reason"],
        "sleep_storage"
    );
    assert!(refused.headers.contains_key(header::RETRY_AFTER));
    assert!(client.fixture.control.parked.lock().unwrap().is_empty());
    client.sleep(1).await;
}

async fn manage(host: &HostedState, path: &str, body: Value) -> (StatusCode, Value) {
    let request = Request::post(format!("/hosted/v1/sandboxes/{path}"))
        .header(header::AUTHORIZATION, "Bearer lifecycle")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = management_router(host.clone())
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}

async fn ask(host: &HostedState, path: &str) -> Value {
    let request = Request::get(format!("/hosted/v1/{path}"))
        .header(header::AUTHORIZATION, "Bearer lifecycle")
        .body(Body::empty())
        .unwrap();
    let response = management_router(host.clone())
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK, "{path}");
    let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    serde_json::from_slice(&body).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn with_sleep_off_a_sleeping_sandbox_stays_visible_and_can_wake() {
    use std::sync::atomic::Ordering;

    let list = json!({"account_id": "acct", "host_id": "host", "limit": 10});
    for (support, on, through_its_address) in [
        (FixtureSleepSupport::Off, false, false),
        (FixtureSleepSupport::Off, false, true),
        (FixtureSleepSupport::Enabled, true, false),
    ] {
        let client =
            Client::with_runtime(IdleTestRuntime::with_support(None, false, support).await).await;
        let id = client.target.sandbox_id;
        let control = &client.fixture.control;
        control.reports_capacity.store(true, Ordering::Release);
        // It went to sleep before the switch was turned off.
        control.before_off.store(true, Ordering::Release);
        let runtime = Arc::clone(&client.fixture.state.runtime);
        tokio::task::spawn_blocking(move || runtime.sleep(id, true))
            .await
            .unwrap()
            .unwrap();
        // The server may still remember the node's answer from before that, for two seconds.
        // A real server with sleep off has known its sleeping sandboxes since it started.
        tokio::time::sleep(Duration::from_millis(2100)).await;

        let features = ask(&client.host, "features").await;
        let listed = features["capabilities"].as_array().unwrap();
        for (name, expected) in [
            ("sandbox_sleep_wake", true),
            ("sandbox_on_wake", true),
            ("sandbox_cannot_sleep", true),
            ("sandbox_sleep_enabled", on),
            ("sandbox_type_sleep", on),
            ("sandbox_sleep_storage", false),
        ] {
            assert_eq!(listed.contains(&json!(name)), expected, "{name}");
        }
        let capacity = ask(&client.host, "capacity?power=1").await;
        assert_eq!(capacity["power"]["asleep"], 1, "{capacity}");
        let (_, before) = manage(&client.host, "list?power=1", list.clone()).await;
        assert_eq!(before["items"][0]["power"], "asleep", "{before}");

        if through_its_address {
            check_wake(&client.send("wake").await.unwrap(), 1, false, false);
        } else {
            let order = json!({"target": client.target, "allow_memory_loss": false});
            let (status, woken) = manage(&client.host, "wake", order).await;
            assert_eq!(status, StatusCode::OK, "{woken}");
        }
        assert!(control.parked.lock().unwrap().is_empty());

        // The server remembers the node's answer for two seconds.
        tokio::time::sleep(Duration::from_millis(2100)).await;
        assert_eq!(ask(&client.host, "features").await, features);
        let capacity = ask(&client.host, "capacity?power=1").await;
        assert_eq!(capacity["power"]["asleep"], 0, "{capacity}");
        assert_eq!(capacity["power"]["wake_reserve"], 0, "{capacity}");
        let (_, after) = manage(&client.host, "list?power=1", list.clone()).await;
        assert_eq!(after["items"][0]["power"], "awake", "{after}");

        let (status, answer) =
            manage(&client.host, "sleep", json!({"target": client.target})).await;
        if on {
            assert_eq!(status, StatusCode::OK, "{answer}");
        } else {
            assert_eq!(status, StatusCode::CONFLICT, "{answer}");
            assert_eq!(answer["code"], "sleep_unavailable", "{answer}");
            assert!(control.parked.lock().unwrap().is_empty());
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_capacity_report_says_how_many_sleepers_take_no_room() {
    // With the switch off, some can still be there from before. Without a policy the
    // server has just started and does not know its backup settings yet.
    let off = crate::backup::Policy {
        hosted: true,
        ..Default::default()
    };
    let on = crate::backup::Policy {
        sleep_copies: true,
        sleep_release: true,
        ..off
    };
    for policy in [Some(on), Some(off), None] {
        reports_sleepers_in_storage(policy).await;
    }
}

async fn reports_sleepers_in_storage(policy: Option<crate::backup::Policy>) {
    use pp_vmm::AwayStage;
    use std::sync::atomic::Ordering;

    let client = Client::with_runtime(IdleTestRuntime::new(policy, false).await).await;
    let control = &client.fixture.control;
    control.reports_capacity.store(true, Ordering::Release);
    let feature = async || {
        let features = ask(&client.host, "features").await;
        let listed = features["capabilities"].as_array().unwrap();
        listed.contains(&json!("sandbox_sleep_storage"))
    };
    assert_eq!(feature().await, policy.is_some());

    client.sleep(1).await;
    // What the server itself says counts, also before the runtime took note of it.
    let counts = async |asleep: u32, in_storage: u32| {
        let capacity = ask(&client.host, "capacity?power=1").await;
        assert_eq!(capacity["power"]["asleep"], asleep, "{capacity}");
        assert_eq!(capacity["power"]["in_storage"], in_storage, "{capacity}");
    };
    counts(1, 0).await;
    let id = client.target.sandbox_id;
    for (stage, in_storage) in [
        (AwayStage::Leaving, 0),
        (AwayStage::Away, 0),
        (AwayStage::Removed, 1),
    ] {
        control.away.lock().unwrap().insert(id, stage);
        counts(1, in_storage).await;
    }
    // The server refuses a wake for which it has no room. The sandbox is still there.
    let runtime = &client.fixture.state.runtime;
    runtime.store().unwrap().set_disk_in_storage(id).unwrap();
    assert!(feature().await);
    let allow = |mib| runtime.limit_hosted_disk(mib);
    allow(0);
    let waker = Arc::clone(runtime);
    let refused = tokio::task::spawn_blocking(move || waker.wake_for_request(id, 1))
        .await
        .unwrap();
    assert!(matches!(refused, Err(RuntimeError::WakeCapacity)));
    counts(1, 1).await;
    allow(u32::MAX);
    check_wake(&client.send("wake").await.unwrap(), 1, false, false);
    counts(0, 0).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_the_owning_account_sees_power_and_wake_output() {
    let mut client = Client::new().await;
    let id = client.target.sandbox_id;
    client.fixture.control.wake_output.lock().unwrap().insert(
        id,
        pp_api::power::OnWakeRun {
            status: pp_api::power::OnWakeStatus::Succeeded,
            source: pp_api::power::WakeSource::Memory,
            boot: 1,
            exit_code: Some(0),
            duration_ms: Some(5),
            stdout: "private output".into(),
            stderr: String::new(),
        },
    );
    let list = |account: &str, host: &str| json!({"account_id":account,"host_id":host,"limit":10});
    let every = "list?power=1&on_wake=1";

    let (status, own) = manage(&client.host, every, list("acct", "host")).await;
    assert_eq!(status, StatusCode::OK, "{own}");
    assert_eq!(own["items"][0]["target"]["sandbox_id"], id.to_string());
    assert_eq!(own["items"][0]["power"], "awake");
    assert_eq!(own["items"][0]["on_wake"]["stdout"], "private output");
    // The owner gets the output only by asking for it.
    let (_, quiet) = manage(&client.host, "list?power=1", list("acct", "host")).await;
    assert_eq!(quiet["items"][0]["power"], "awake");
    assert!(quiet["items"][0].get("on_wake").is_none());

    // Another account's server, sharing this database.
    let mut other = client.host.clone();
    let mut enrollment = idle_enrollment(&client.fixture.profile_id);
    enrollment.account_id = "other".into();
    other.enrollment = Arc::new(enrollment);
    let (status, empty) = manage(&other, every, list("other", "host")).await;
    assert_eq!((status, &empty["items"]), (StatusCode::OK, &json!([])));

    let mut foreign = client.target.clone();
    foreign.account_id = "other".into();
    for (host, target) in [
        (&client.host, &foreign),
        (&other, &foreign),
        (&other, &client.target),
    ] {
        for path in ["get", "sleep", "wake"] {
            let (status, body) = manage(host, path, json!({"target":target})).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {body}");
        }
    }
    for (account, host) in [("other", "host"), ("acct", "elsewhere")] {
        let (status, body) = manage(&client.host, every, list(account, host)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    }

    // The standalone API does not know hosted sandboxes.
    let standalone = crate::v0_router(
        client.fixture.state.clone(),
        RuntimeToken::new("standalone").unwrap(),
    );
    let request = Request::get(format!("/v0/sandboxes/{id}/power"))
        .header(header::AUTHORIZATION, "Bearer standalone")
        .body(Body::empty())
        .unwrap();
    let response = standalone.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    // A token for another account, from the same signer and the same key.
    let jkt = jws::thumbprint(&client.jwk);
    client.token = session_token(&client.verifier, &foreign, &jkt);
    for action in ["sleep", "wake"] {
        let refused = client.send(action).await.unwrap();
        assert_eq!(refused.status, StatusCode::UNAUTHORIZED, "{}", refused.body);
    }
    assert!(client.fixture.control.parked.lock().unwrap().is_empty());
    assert!(client.fixture.control.events.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_data_api_never_wakes_a_standalone_sandbox() {
    let mut client = Client::new().await;
    let id = client.fixture.create().await;
    let runtime = Arc::clone(&client.fixture.state.runtime);
    tokio::task::spawn_blocking(move || runtime.sleep(id, false).unwrap())
        .await
        .unwrap();
    client.target.sandbox_id = id;
    client.lose_memory();
    let jkt = jws::thumbprint(&client.jwk);
    client.token = session_token(&client.verifier, &client.target, &jkt);
    for action in ["wake", "exec", "sleep"] {
        let refused = client.send(action).await.unwrap();
        assert_eq!(refused.status, StatusCode::NOT_FOUND, "{action}");
    }
    let control = &client.fixture.control;
    assert!(control.parked.lock().unwrap().contains_key(&id));
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hosted_sandbox_starts_from_disk_after_a_confirmed_reboot() {
    let client = Client::new().await;
    client.sleep(1).await;
    client.lose_memory();
    let runtime = Arc::clone(&client.fixture.state.runtime);
    let target = client.target.clone();
    let rebooted = {
        let (runtime, target) = (Arc::clone(&runtime), target.clone());
        move || {
            let store = runtime.store().unwrap();
            store
                .require_boot_confirmation(&target.account_id, &target.host_id)
                .unwrap();
            store.confirm_placement(&target, Uuid::new_v4()).unwrap();
        }
    };
    tokio::task::spawn_blocking(rebooted).await.unwrap();
    // The request is held back before the node hears about it.
    let waiting = client.send("wake").await.unwrap();
    assert_eq!(waiting.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        waiting.headers["x-paperplanes-queue-reason"],
        "waiting_for_boot_confirmation"
    );
    let parked = &client.fixture.control.parked;
    assert!(parked.lock().unwrap().contains_key(&target.sandbox_id));
    tokio::task::spawn_blocking(move || {
        let boot = crate::machine_boot_id().unwrap();
        runtime.confirm_placement(&target, boot, None).unwrap();
    })
    .await
    .unwrap();
    // No consent is needed, and the reply says what happened.
    check_wake(&client.send("wake").await.unwrap(), 2, true, true);
    check_wake(&client.send("wake").await.unwrap(), 2, false, true);
}

/// The first order arrives after the node took the new boot and before the server
/// wrote that down. The order decides then, and nothing but another order can start
/// or serve the sandbox.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_order_during_the_first_confirmation_after_a_reboot_decides() {
    use super::placement::{CONFIRM, SUPERSEDE, header, post_json, signed};
    use pp_api::placement as order;
    use std::sync::atomic::Ordering;

    for confirms in [true, false] {
        let mut client = Client::new().await;
        client.sleep(1).await;
        client.host.placements = true;
        let (_, signer, jwk) = new_key();
        let signer = Arc::new(signer);
        let target = client.target.clone();
        let id = target.sandbox_id;
        let control = Arc::clone(&client.fixture.control);
        control.placement_boot.store(true, Ordering::Release);
        let earlier = Uuid::new_v4();
        let runtime = Arc::clone(&client.fixture.state.runtime);
        {
            let mut store = runtime.store().unwrap();
            let set = wire::SignerSetClaims {
                account_id: target.account_id.clone(),
                root_id: "root".into(),
                version: 1,
                signers: vec![wire::Signer {
                    kid: "key".into(),
                    public_jwk: jwk,
                }],
            };
            store
                .install_hosted_signers(&target.host_id, &set, b"fixture", "fixture")
                .unwrap();
            store.confirm_placement(&target, earlier).unwrap();
        }
        let data = DataState {
            host: client.host.clone(),
            verifier: Arc::clone(&client.verifier),
            active: Arc::default(),
            wake_holds: Arc::default(),
            upload_bodies: Arc::default(),
            sleep_requests: Arc::default(),
            credentials: Arc::new(HostedDataCredentials {
                trust_admin: RuntimeToken::new("signers").unwrap(),
                local_operator: RuntimeToken::new("operator").unwrap(),
            }),
        };
        let management = management_router(client.host.clone()).merge(management::router(data));
        let send = {
            let (management, signer, target) =
                (management.clone(), Arc::clone(&signer), target.clone());
            move |path: &'static str, kind: &'static str, boot: Uuid, body: Value| {
                let (management, signer, target) =
                    (management.clone(), Arc::clone(&signer), target.clone());
                async move {
                    let now = now_ms().unwrap() / 1000;
                    let claims = json!({"iss":"https://paperplanes.sh", "aud":order::AUDIENCE,
                        "iat":now, "exp":now + 240, "boot_id":boot, "target":target, "order":body});
                    signed(&management, &signer, path, &header(kind), &claims).await
                }
            }
        };

        // This order was meant for the earlier boot. It changes nothing except that
        // this server now waits for its control plane.
        let late = send.clone();
        let handle = tokio::runtime::Handle::current();
        let (told, answered) = std::sync::mpsc::channel();
        *control.after_keep.lock().unwrap() = Some(Box::new(move || {
            let status = std::thread::spawn(move || {
                handle.block_on(late(CONFIRM, order::CONFIRM, earlier, json!({})))
            })
            .join()
            .unwrap()
            .0;
            told.send(status).unwrap();
        }));
        *control.operations.lock().unwrap() = Some(Vec::new());
        let confirm_all = || {
            let runtime = Arc::clone(&runtime);
            tokio::task::spawn_blocking(move || runtime.confirm_unordered_placements().unwrap())
        };
        confirm_all().await.unwrap();
        assert_eq!(answered.recv().unwrap(), StatusCode::CONFLICT);
        assert!(
            control
                .operations
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .iter()
                .any(|operation| operation == "keep_sleeping_placement"),
            "the node took the new boot"
        );
        let recorded_boot = || {
            let store = runtime.read_store().unwrap();
            store.hosted_record(&target).unwrap().unwrap().boot_id
        };
        assert_eq!(recorded_boot(), Some(earlier));
        confirm_all().await.unwrap();
        assert_eq!(recorded_boot(), Some(earlier));

        let exec = || Body::from(json!({"argv":["true"]}).to_string());
        let standalone = v0_router(
            client.fixture.state.clone(),
            RuntimeToken::new("standalone").unwrap(),
        );
        let refused_everywhere = async |allowed: &[StatusCode], reason: Option<&str>| {
            *control.operations.lock().unwrap() = Some(Vec::new());
            for (method, action, body) in [
                ("POST", "exec", exec()),
                ("GET", "files?path=/etc/hostname", Body::empty()),
                ("PUT", "files?path=/root/new", Body::from("new")),
                ("POST", "sleep", Body::empty()),
                ("POST", "wake", Body::empty()),
            ] {
                let answer = client.request(method, action, body).await.unwrap();
                assert!(
                    allowed.contains(&answer.status),
                    "{method} {action}: {} {}",
                    answer.status,
                    answer.body
                );
                assert_eq!(
                    answer
                        .headers
                        .get("x-paperplanes-queue-reason")
                        .map(|value| value.to_str().unwrap()),
                    reason,
                    "{method} {action}"
                );
            }
            let wake = json!({"target":target, "allow_memory_loss":true});
            let (answer, body) =
                post_json(&management, "/hosted/v1/sandboxes/wake", "lifecycle", wake).await;
            assert!(!answer.is_success(), "{answer} {body}");
            for action in ["wake", "resume", "pause", "exec", "sleep"] {
                let path = format!("/v0/sandboxes/{id}/{action}");
                let body = match action {
                    "wake" => json!({"allow_memory_loss":true}),
                    _ => json!({"argv":["true"]}),
                };
                let (answer, body) = post_json(&standalone, &path, "standalone", body).await;
                assert_eq!(answer, StatusCode::NOT_FOUND, "{action} {body}");
            }
            let maintained = Arc::clone(&runtime);
            tokio::task::spawn_blocking(move || {
                maintained.reconcile_node().unwrap();
                maintained.confirm_unordered_placements().unwrap();
            })
            .await
            .unwrap();
            // None of it reached the guest.
            let operations = control.operations.lock().unwrap().take().unwrap();
            for started in ["wake", "exec", "guest", "resume", "restore", "start"] {
                assert!(
                    !operations.iter().any(|one| one.contains(started)),
                    "{operations:?}"
                );
            }
            assert!(control.parked.lock().unwrap().contains_key(&id));
        };
        refused_everywhere(
            &[StatusCode::SERVICE_UNAVAILABLE],
            Some("waiting_for_boot_confirmation"),
        )
        .await;

        let boot = crate::machine_boot_id().unwrap();
        if confirms {
            let (status, body) = send(CONFIRM, order::CONFIRM, boot, json!({})).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(recorded_boot(), Some(boot));
            check_wake(&client.send("wake").await.unwrap(), 1, false, false);
        } else {
            // The sandbox is given up, but the node does not answer for its copy yet.
            // That copy still waits for its confirmation, so it never starts.
            let mut successor = target.clone();
            successor.generation += 1;
            successor.host_id = "another-host".into();
            let parked_at_ms = control.parked.lock().unwrap().get(&id).copied();
            let state = runtime::disk_state(&target, parked_at_ms);
            let body = json!({"successor":successor, "accept_disk_gap":state});
            let (status, answer) = send(SUPERSEDE, order::SUPERSEDE, boot, body.clone()).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{answer}");
            refused_everywhere(
                &[StatusCode::SERVICE_UNAVAILABLE],
                Some("waiting_for_boot_confirmation"),
            )
            .await;
            control.can_release.store(true, Ordering::Release);
            let (status, answer) = send(SUPERSEDE, order::SUPERSEDE, boot, body).await;
            assert_eq!(status, StatusCode::OK, "{answer}");
            refused_everywhere(&[StatusCode::GONE, StatusCode::NOT_FOUND], None).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sleep_order_for_a_sandbox_in_use_says_what_keeps_it_awake() {
    use super::placement::post_json;
    use std::sync::atomic::Ordering;

    let client = Client::new().await;
    let id = client.target.sandbox_id;
    let management = management_router(client.host.clone());
    let sleep = async || {
        let order = json!({"target": client.target});
        post_json(
            &management,
            "/hosted/v1/sandboxes/sleep",
            "lifecycle",
            order,
        )
        .await
    };
    let control = &client.fixture.control;
    control.in_use.store(true, Ordering::Release);
    for _ in 0..2 {
        let (status, body) = sleep().await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["code"], "sandbox_in_use", "{body}");
        assert_eq!(body["reason"], "background", "{body}");
        assert!(!control.parked.lock().unwrap().contains_key(&id));
    }
    control.in_use.store(false, Ordering::Release);
    let (status, body) = sleep().await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["power"], "asleep", "{body}");
}
