//! Sleep and wake through the customer data API, with a real proof for every request.
use super::*;
use crate::node::lifecycle_tests::{
    IdleSleepFixture, IdleTestRuntime, idle_enrollment, try_create_idle_hosted_bound,
};

struct Client {
    fixture: IdleTestRuntime,
    app: Router,
    target: wire::Target,
    token: String,
    key: jws::SessionSigner,
    jwk: wire::PublicJwk,
}

struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    body: Value,
}

impl Client {
    async fn new() -> Self {
        let fixture = IdleTestRuntime::new(None, false).await;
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
        let seconds = now_ms().unwrap() / 1000;
        let token = verifier
            .session
            .sign(
                &wire::SessionHeader {
                    alg: "ES256".into(),
                    typ: jws::SESSION.into(),
                    kid: verifier.session_kid.clone(),
                },
                &wire::TokenClaims {
                    iss: ORIGIN.into(),
                    aud: jws::AUDIENCE.into(),
                    account_id: target.account_id.clone(),
                    host_id: target.host_id.clone(),
                    sub: target.sandbox_id,
                    generation: target.generation,
                    operations: binding.operations,
                    cnf: wire::Confirmation {
                        jkt: binding.client_key_thumbprint,
                    },
                    grant_id: binding.grant_id,
                    jti: Uuid::new_v4().to_string(),
                    iat: seconds,
                    nbf: seconds,
                    exp: seconds + 60,
                },
            )
            .unwrap();
        let app = data_router(DataState {
            host: HostedState {
                app: fixture.state.clone(),
                enrollment: Arc::new(idle_enrollment(&fixture.profile_id)),
                lifecycle: RuntimeToken::new("lifecycle").unwrap(),
                customer_delete: RuntimeToken::new("delete").unwrap(),
                placements: false,
            },
            verifier,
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
            app,
            target,
            token,
            key,
            jwk,
        }
    }

    fn send(&self, action: &str) -> tokio::task::JoinHandle<Answer> {
        let route = format!("{PREFIX}{}/{action}", self.target.sandbox_id);
        let proof = sign_proof(
            &self.key,
            &self.jwk,
            "POST",
            &format!("https://host.example{route}"),
            now_ms().unwrap() / 1000,
            Some(&self.token),
            None,
        );
        let request = Request::post(route)
            .header(header::AUTHORIZATION, format!("DPoP {}", self.token))
            .header(DPOP, proof)
            .body(Body::empty())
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
