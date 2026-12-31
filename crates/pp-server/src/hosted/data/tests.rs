#[cfg(target_os = "linux")]
mod placement;
mod power;

use super::*;
use axum::body::Body;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use pp_store::{HostedAdmission, HostedRecord, JournalUpdate, PreparedReservation, ProofUse};
use ring::{rand::SystemRandom, signature};
use serde_json::{Value, json};
use tower::ServiceExt;

const FIXTURES: &str =
    include_str!("../../../../../contracts/runtime-api/hosted-v1/conformance.json");
const ORIGIN: &str = "https://h1.sandboxes.example.net";
const EPOCH: u64 = 1_796_320_800;

fn sample<T: DeserializeOwned>(fixtures: &Value, kind: &str) -> T {
    serde_json::from_value(
        fixtures["samples"]
            .as_array()
            .unwrap()
            .iter()
            .find(|sample| sample["schema"] == kind)
            .unwrap()["value"]
            .clone(),
    )
    .unwrap()
}

fn new_key() -> (Vec<u8>, jws::SessionSigner, wire::PublicJwk) {
    let pkcs8 = signature::EcdsaKeyPair::generate_pkcs8(
        &signature::ECDSA_P256_SHA256_FIXED_SIGNING,
        &SystemRandom::new(),
    )
    .unwrap();
    let key = jws::SessionSigner::from_pkcs8(pkcs8.as_ref()).unwrap();
    let point = key.public();
    let jwk = wire::PublicJwk {
        kty: "EC".into(),
        crv: "P-256".into(),
        x: URL_SAFE_NO_PAD.encode(&point[1..33]),
        y: URL_SAFE_NO_PAD.encode(&point[33..]),
    };
    (pkcs8.as_ref().to_vec(), key, jwk)
}

fn trust(root: wire::PublicJwk) -> DataTrust {
    DataTrust {
        bootstrap_issuer: "https://paperplanes.sh".into(),
        root,
        session_issuer: ORIGIN.into(),
        session_kid: "local-session".into(),
        session_key_pkcs8: new_key().0,
    }
}

#[test]
fn pending_lease_shortening_fences_data_before_the_acknowledgement() {
    let fixtures: Value = serde_json::from_str(FIXTURES).unwrap();
    let grant: wire::ContinuationGrant = sample(&fixtures, "ContinuationGrant");
    let now = EPOCH * 1000;
    let mut store = Store::in_memory("local").unwrap();
    seed(&mut store, &fixtures, &grant.target, None, now);
    let mut sandbox = store.hosted_record(&grant.target).unwrap().unwrap().sandbox;
    sandbox.revision += 1;
    sandbox.lease.expires_at = from_ms(now + 1000).unwrap();
    store
        .stage_hosted_lease(&pp_store::HostedLeaseChange {
            sandbox,
            expires_at_ms: now + 1000,
            mutation_id: "shorten".into(),
            fingerprint: [1; 32],
        })
        .unwrap();
    assert_eq!(
        live_record(&store, &grant.target, now)
            .unwrap()
            .expires_at_ms,
        now + 1000
    );
    assert_eq!(
        live_record(&store, &grant.target, now + 1000)
            .err()
            .unwrap()
            .1,
        "lease_expired"
    );
    store
        .revoke_hosted(
            &grant.target.account_id,
            &grant.target.host_id,
            "grant",
            &grant.grant_id,
            &from_ms(now).unwrap(),
            None,
        )
        .unwrap();
    assert_eq!(
        renewal_grant(&store, &grant.target, &grant.grant_id, now)
            .unwrap_err()
            .1,
        "grant_revoked"
    );
}

fn seed(store: &mut Store, fixture: &Value, target: &wire::Target, jkt: Option<String>, now: u64) {
    store
        .pin_hosted_enrollment(&target.account_id, &target.host_id, ORIGIN)
        .unwrap();
    store
        .pin_hosted_data(&target.account_id, &target.host_id, b"fixture")
        .unwrap();
    store
        .register_catalog(
            &pp_profile::built_in_profiles().unwrap(),
            &pp_api::Node {
                id: "fixture".into(),
                state: pp_api::NodeState::Ready,
                protocol_version: pp_api::NODE_PROTOCOL_VERSION.into(),
            },
        )
        .unwrap();
    let attempt = wire::Attempt {
        account_id: target.account_id.clone(),
        host_id: target.host_id.clone(),
        attempt_key: "fixture".into(),
        operation_id: "fixture".into(),
    };
    let prepared = PreparedReservation::new(&pp_api::Sandbox {
        id: target.sandbox_id,
        profile_id: "agent".into(),
        template_id: "agent".into(),
        node_id: "fixture".into(),
        state: pp_api::SandboxState::Running,
        labels: Default::default(),
        created_at_ms: now,
    })
    .unwrap();
    assert!(matches!(
        store
            .admit_hosted(
                &attempt,
                b"fixture",
                &prepared,
                pp_store::HostedLimits {
                    max_per_node: 10,
                    max_sandboxes: 10,
                    disk_mib: 1,
                    max_disk_mib: 10,
                },
                || Ok(None)
            )
            .unwrap(),
        HostedAdmission::Launch
    ));
    let mut sandbox: wire::Sandbox = serde_json::from_value(
        fixture["cases"]["lost_reply"][2]["response"]["value"]["sandbox"].clone(),
    )
    .unwrap();
    sandbox.target = target.clone();
    let mut grant: wire::ContinuationGrant = sample(fixture, "ContinuationGrant");
    grant.target = target.clone();
    if let Some(jkt) = jkt {
        grant.client_key_thumbprint = jkt;
    }
    let expires_at_ms = runtime::hosted::parse_ms(&sandbox.lease.expires_at).unwrap();
    store
        .publish_hosted(
            &attempt,
            &HostedRecord {
                boot_id: crate::machine_boot_id(),
                sandbox,
                grant: Some(grant),
                expires_at_ms,
            },
        )
        .unwrap();
}

fn install(store: &mut Store, target: &wire::Target, jwk: wire::PublicJwk) {
    let set = wire::SignerSetClaims {
        account_id: target.account_id.clone(),
        root_id: "root-1".into(),
        version: 1,
        signers: vec![wire::Signer {
            kid: "signer-1".into(),
            public_jwk: jwk,
        }],
    };
    assert!(matches!(
        store
            .install_hosted_signers(&target.host_id, &set, b"fixture", "time")
            .unwrap(),
        JournalUpdate::Applied(_)
    ));
}

#[test]
fn phase_zero_access_fixtures_use_the_production_verifier_and_replay_store() {
    let fixtures: Value = serde_json::from_str(FIXTURES).unwrap();
    let signed = &fixtures["signed_examples"];
    let root = serde_json::from_value(signed["public_keys"]["root-1"].clone()).unwrap();
    let signer: wire::PublicJwk =
        serde_json::from_value(signed["public_keys"]["signer-1"].clone()).unwrap();
    let verifier = Verifier::new(trust(root)).unwrap();
    for case in fixtures["access_cases"].as_array().unwrap() {
        let input = &case["request"];
        let target: wire::Target = serde_json::from_value(input["target"].clone()).unwrap();
        let now = input["now"].as_u64().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.sqlite");
        let mut store = Store::open(&path, "local").unwrap();
        seed(&mut store, &fixtures, &target, None, now * 1000);
        install(&mut store, &target, signer.clone());
        if input["proof_seen"] == true {
            let grant: wire::ContinuationGrant = sample(&fixtures, "ContinuationGrant");
            let proof: wire::DpopClaims = sample(&fixtures, "DpopClaims");
            assert!(
                store
                    .consume_hosted_proof(
                        &target,
                        ProofUse {
                            jkt: &grant.client_key_thumbprint,
                            jti: &proof.jti,
                            now: now as i64,
                            retain_through: (proof.iat + 60) as i64,
                        },
                        None
                    )
                    .unwrap()
            );
            drop(store);
            store = Store::open(&path, "local").unwrap();
        }
        if input["revoked"] == true {
            assert!(matches!(
                store
                    .revoke_hosted(
                        &target.account_id,
                        &target.host_id,
                        "grant",
                        "grant-1",
                        "time",
                        Some(1)
                    )
                    .unwrap(),
                JournalUpdate::Applied(_)
            ));
        }
        let outcome = verifier.authorize(
            &mut store,
            &target,
            DataProof {
                token: signed["bootstrap"].as_str().unwrap(),
                proof: signed["exec_proof"].as_str().unwrap(),
                destination: Destination {
                    method: input["htm"].as_str().unwrap(),
                    htu: input["htu"].as_str().unwrap(),
                },
                operation: serde_json::from_value(input["operation"].clone()).unwrap(),
                nonce: input["required_nonce"].as_str().or(input["nonce"].as_str()),
            },
            now * 1000,
        );
        assert_eq!(
            outcome.err().map(|failure| failure.1),
            case["code"].as_str(),
            "{}",
            case["name"]
        );
    }
}

fn sign_proof(
    client: &jws::SessionSigner,
    jwk: &wire::PublicJwk,
    method: &str,
    htu: &str,
    now: u64,
    token: Option<&str>,
    nonce: Option<&str>,
) -> String {
    client
        .sign(
            &wire::DpopHeader {
                alg: "ES256".into(),
                typ: "dpop+jwt".into(),
                jwk: jwk.clone(),
            },
            &wire::DpopClaims {
                jti: Uuid::new_v4().to_string(),
                htm: method.into(),
                htu: htu.into(),
                iat: now,
                ath: token.map(jws::digest),
                nonce: nonce.map(str::to_owned),
            },
        )
        .unwrap()
}

#[test]
fn renewal_after_bootstrap_expiry_needs_no_hosted_signer_and_uses_a_single_nonce() {
    let fixtures: Value = serde_json::from_str(FIXTURES).unwrap();
    let grant: wire::ContinuationGrant = sample(&fixtures, "ContinuationGrant");
    let (_, signer, jwk) = new_key();
    let (_, client, client_jwk) = new_key();
    let verifier = Verifier::new(trust(new_key().2)).unwrap();
    let mut store = Store::in_memory("local").unwrap();
    let now = EPOCH + 360;
    let target = grant.target;
    seed(
        &mut store,
        &fixtures,
        &target,
        Some(jws::thumbprint(&client_jwk)),
        now * 1000,
    );
    install(&mut store, &target, jwk);
    let (grant, _) = renewal_grant(&store, &target, "grant-1", now * 1000).unwrap();
    let session_path = format!("{ORIGIN}{PREFIX}{}/sessions", target.sandbox_id);
    let exec_path = format!("{ORIGIN}{PREFIX}{}/exec", target.sandbox_id);
    let expired = signer
        .sign(
            &sample::<wire::BootstrapHeader>(&fixtures, "BootstrapHeader"),
            &wire::TokenClaims {
                iss: "https://paperplanes.sh".into(),
                aud: jws::AUDIENCE.into(),
                account_id: target.account_id.clone(),
                sub: target.sandbox_id,
                host_id: target.host_id.clone(),
                generation: target.generation,
                operations: grant.operations.clone(),
                cnf: wire::Confirmation {
                    jkt: grant.client_key_thumbprint.clone(),
                },
                grant_id: "grant-1".into(),
                jti: "expired".into(),
                iat: EPOCH,
                nbf: EPOCH,
                exp: EPOCH + 300,
            },
        )
        .unwrap();
    let proof = sign_proof(
        &client,
        &client_jwk,
        "POST",
        &exec_path,
        now,
        Some(&expired),
        None,
    );
    assert_eq!(
        verifier
            .authorize(
                &mut store,
                &target,
                DataProof {
                    token: &expired,
                    proof: &proof,
                    destination: Destination {
                        method: "POST",
                        htu: &exec_path
                    },
                    operation: wire::DataOperation::Exec,
                    nonce: None,
                },
                now * 1000
            )
            .err()
            .unwrap()
            .1,
        "invalid_token"
    );
    store
        .revoke_hosted(
            &target.account_id,
            &target.host_id,
            "signer",
            "signer-1",
            "time",
            Some(1),
        )
        .unwrap();
    store
        .hosted_challenge(&target, &grant, now as i64, "nonce", (now + 60) as i64)
        .unwrap();
    let proof = sign_proof(
        &client,
        &client_jwk,
        "POST",
        &session_path,
        now,
        None,
        Some("nonce"),
    );
    let renew = |store: &mut Store| {
        verifier.session(
            store,
            &target,
            "grant-1",
            &proof,
            Destination {
                method: "POST",
                htu: &session_path,
            },
            now * 1000,
        )
    };
    let token = renew(&mut store).unwrap().access_token;
    assert_eq!(renew(&mut store).unwrap_err().1, "invalid_dpop_proof");
    let proof = sign_proof(
        &client,
        &client_jwk,
        "POST",
        &exec_path,
        now,
        Some(&token),
        None,
    );
    let exec = |store: &mut Store| {
        verifier.authorize(
            store,
            &target,
            DataProof {
                token: &token,
                proof: &proof,
                destination: Destination {
                    method: "POST",
                    htu: &exec_path,
                },
                operation: wire::DataOperation::Exec,
                nonce: None,
            },
            now * 1000,
        )
    };
    assert!(exec(&mut store).is_ok());
    store
        .revoke_hosted(
            &target.account_id,
            &target.host_id,
            "account_key",
            "key-1",
            "time",
            None,
        )
        .unwrap();
    assert_eq!(exec(&mut store).err().unwrap().1, "grant_revoked");
    assert_eq!(renew(&mut store).unwrap_err().1, "grant_revoked");
}

#[test]
fn signed_negative_payloads_reach_the_production_verifier() {
    let fixtures: Value = serde_json::from_str(FIXTURES).unwrap();
    let negatives = fixtures["invalid"].as_array().unwrap();
    let invalid = |schema: &str| {
        negatives
            .iter()
            .find(|sample| sample["schema"] == schema)
            .unwrap()["value"]
            .clone()
    };
    let grant: wire::ContinuationGrant = sample(&fixtures, "ContinuationGrant");
    let (_, signer, jwk) = new_key();
    let (_, client, client_jwk) = new_key();
    let verifier = Verifier::new(trust(new_key().2)).unwrap();
    let mut store = Store::in_memory("local").unwrap();
    let target = grant.target;
    let jkt = jws::thumbprint(&client_jwk);
    seed(
        &mut store,
        &fixtures,
        &target,
        Some(jkt.clone()),
        EPOCH * 1000,
    );
    install(&mut store, &target, jwk);
    let header: wire::BootstrapHeader = sample(&fixtures, "BootstrapHeader");
    let mut duplicate: wire::TokenClaims = serde_json::from_value(invalid("TokenClaims")).unwrap();
    duplicate.cnf.jkt = jkt;
    let file_path = format!("{ORIGIN}{PREFIX}{}/files", target.sandbox_id);
    let invalid_token = signer.sign(&header, &duplicate).unwrap();
    let proof = sign_proof(
        &client,
        &client_jwk,
        "GET",
        &file_path,
        EPOCH,
        Some(&invalid_token),
        None,
    );
    let code = |store: &mut Store, token: &str, proof: &str| {
        verifier
            .authorize(
                store,
                &target,
                DataProof {
                    token,
                    proof,
                    destination: Destination {
                        method: "GET",
                        htu: &file_path,
                    },
                    operation: wire::DataOperation::FilesRead,
                    nonce: None,
                },
                EPOCH * 1000,
            )
            .err()
            .map(|error| error.1)
    };
    assert_eq!(
        code(&mut store, &invalid_token, &proof),
        Some("invalid_token")
    );
    duplicate.operations = vec![wire::DataOperation::FilesRead];
    let valid_token = signer.sign(&header, &duplicate).unwrap();
    let mut invalid_proof: wire::DpopClaims =
        serde_json::from_value(invalid("DpopClaims")).unwrap();
    invalid_proof.ath = Some(jws::digest(&valid_token));
    let proof_header = wire::DpopHeader {
        alg: "ES256".into(),
        typ: "dpop+jwt".into(),
        jwk: client_jwk,
    };
    let proof = client.sign(&proof_header, &invalid_proof).unwrap();
    assert_eq!(
        code(&mut store, &valid_token, &proof),
        Some("invalid_dpop_proof")
    );
    invalid_proof.htu = file_path.clone();
    let proof = client.sign(&proof_header, &invalid_proof).unwrap();
    assert_eq!(code(&mut store, &valid_token, &proof), None);
}

#[test]
fn boot_confirmation_fences_data_until_the_current_boot_is_acknowledged() {
    let Some(current) = crate::machine_boot_id() else {
        return;
    };
    let fixtures: Value = serde_json::from_str(FIXTURES).unwrap();
    let grant: wire::ContinuationGrant = sample(&fixtures, "ContinuationGrant");
    let mut store = Store::in_memory("local").unwrap();
    seed(&mut store, &fixtures, &grant.target, None, EPOCH * 1000);
    assert!(
        store
            .confirm_placement(&grant.target, Uuid::new_v4())
            .unwrap()
    );
    let failure = live_record(&store, &grant.target, EPOCH * 1000)
        .err()
        .unwrap();
    assert_eq!(failure.0, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(failure.3.as_deref(), Some("waiting_for_boot_confirmation"));
    assert!(store.confirm_placement(&grant.target, current).unwrap());
    assert!(live_record(&store, &grant.target, EPOCH * 1000).is_ok());

    // After a reboot, a sandbox that ended gets a final answer, unless the control
    // plane may still have it elsewhere.
    let code = |store: &Store, now| live_record(store, &grant.target, now).err().unwrap().1;
    let ended = u64::MAX / 2;
    let earlier = Uuid::new_v4();
    store.confirm_placement(&grant.target, earlier).unwrap();
    assert_eq!(code(&store, ended), DataFailure::EXPIRED.1);
    store.mark_sandbox_dead(grant.target.sandbox_id).unwrap();
    assert_eq!(code(&store, EPOCH * 1000), DataFailure::HIDDEN.1);
    store
        .require_boot_confirmation(&grant.target.account_id, &grant.target.host_id)
        .unwrap();
    let failure = live_record(&store, &grant.target, EPOCH * 1000)
        .err()
        .unwrap();
    assert_eq!(failure.3.as_deref(), Some("waiting_for_boot_confirmation"));
}

#[test]
fn a_protected_sandbox_never_waits_for_a_boot_confirmation() {
    // No hosted request can set `ppr.ignore`: create, patch and placement refuse it. A
    // sandbox that has it anyway is hidden from this API, in every boot.
    let fixtures: Value = serde_json::from_str(FIXTURES).unwrap();
    let grant: wire::ContinuationGrant = sample(&fixtures, "ContinuationGrant");
    let mut store = Store::in_memory("local").unwrap();
    seed(&mut store, &fixtures, &grant.target, None, EPOCH * 1000);
    let mut record = store.hosted_record(&grant.target).unwrap().unwrap();
    record
        .sandbox
        .metadata
        .insert("ppr.ignore".into(), "yes".into());
    let mutation = pp_store::HostedMutation {
        account_id: &grant.target.account_id,
        host_id: &grant.target.host_id,
        purpose: "local-test",
        resource: "",
        id: "mark-protected",
        fingerprint: b"test",
    };
    store
        .save_hosted_patch(mutation, &json!({}), Some(&record))
        .unwrap();
    let code = |store: &Store| {
        let failure = live_record(store, &grant.target, EPOCH * 1000).err();
        failure.unwrap().1
    };
    assert_eq!(code(&store), DataFailure::HIDDEN.1);
    store
        .confirm_placement(&grant.target, Uuid::new_v4())
        .unwrap();
    assert_eq!(code(&store), DataFailure::HIDDEN.1);
}

#[test]
fn superseded_host_reveals_the_move_only_to_a_valid_key() {
    let fixtures: Value = serde_json::from_str(FIXTURES).unwrap();
    let grant: wire::ContinuationGrant = sample(&fixtures, "ContinuationGrant");
    let target = grant.target;
    let (_, signer, jwk) = new_key();
    let (_, client, client_jwk) = new_key();
    let verifier = Verifier::new(trust(new_key().2)).unwrap();
    let mut store = Store::in_memory("local").unwrap();
    let jkt = jws::thumbprint(&client_jwk);
    seed(
        &mut store,
        &fixtures,
        &target,
        Some(jkt.clone()),
        EPOCH * 1000,
    );
    install(&mut store, &target, jwk);
    let header: wire::BootstrapHeader = sample(&fixtures, "BootstrapHeader");
    let mut claims: wire::TokenClaims = sample(&fixtures, "TokenClaims");
    claims.cnf.jkt = jkt;
    let token = signer.sign(&header, &claims).unwrap();
    let path = format!("{ORIGIN}{PREFIX}{}/files", target.sandbox_id);
    let successor = wire::Target {
        generation: target.generation + 1,
        host_id: "successor-host".into(),
        ..target.clone()
    };
    store
        .supersede_placement(&target, &successor, None)
        .unwrap();
    let proof = sign_proof(
        &client,
        &client_jwk,
        "GET",
        &path,
        EPOCH,
        Some(&token),
        None,
    );
    let authorize = |store: &mut Store, proof| {
        verifier
            .authorize(
                store,
                &target,
                DataProof {
                    token: &token,
                    proof,
                    destination: Destination {
                        method: "GET",
                        htu: &path,
                    },
                    operation: wire::DataOperation::FilesRead,
                    nonce: None,
                },
                EPOCH * 1000,
            )
            .err()
            .unwrap()
            .1
    };
    assert_eq!(authorize(&mut store, "invalid"), "not_found");
    assert_eq!(authorize(&mut store, &proof), "sandbox_moved");
    assert_eq!(authorize(&mut store, &proof), "not_found");
}

fn test_routers() -> HostedRouters {
    hosted_routers(Store::in_memory("local").unwrap(), RuntimeToken::new("standalone").unwrap(),
        &pp_profile::built_in_profiles().unwrap(), None, NonZeroU32::MAX,
        HostedOptions {
            enrollment: serde_json::from_value(json!({
                "account_id":"acme", "host_id":"host-1", "data_origin":ORIGIN, "trust_root_id":"root-1",
                "profiles":{"agent":{"revision":"rev-1","lease":{"default_seconds":1800,"maximum_seconds":3600}}}
            })).unwrap(),
            management: HostedManagementCredentials {
                lifecycle: RuntimeToken::new("lifecycle").unwrap(), customer_delete: RuntimeToken::new("delete").unwrap(),
            },
            data: HostedDataCredentials {
                trust_admin: RuntimeToken::new("signers").unwrap(), local_operator: RuntimeToken::new("operator").unwrap(),
            },
            trust: trust(new_key().2),
        }).unwrap()
}

#[tokio::test]
async fn authenticated_guest_queue_errors_release_the_active_registration() {
    let mut fixtures: Value = serde_json::from_str(FIXTURES).unwrap();
    let now = now_ms().unwrap();
    let lease_expires_at = from_ms(now + 120_000).unwrap();
    let lease = &mut fixtures["cases"]["lost_reply"][2]["response"]["value"]["sandbox"]["lease"];
    lease["ready_at"] = json!(from_ms(now).unwrap());
    lease["expires_at"] = json!(lease_expires_at);
    lease["maximum_expires_at"] = json!(lease_expires_at);
    let grant = fixtures["samples"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|sample| sample["schema"] == "ContinuationGrant")
        .unwrap();
    grant["value"]["lease_expires_at"] = json!(lease_expires_at);
    let grant: wire::ContinuationGrant = sample(&fixtures, "ContinuationGrant");
    let target = &grant.target;
    let (_, client, jwk) = new_key();
    let thumbprint = jws::thumbprint(&jwk);
    let verifier = Arc::new(Verifier::new(trust(new_key().2)).unwrap());
    let mut store = Store::in_memory("hosted-guest-queue").unwrap();
    seed(&mut store, &fixtures, target, Some(thumbprint.clone()), now);
    let mut host = lifecycle_state(
        store,
        &pp_profile::built_in_profiles().unwrap(),
        None,
        NonZeroU32::MAX,
        serde_json::from_value(json!({
            "account_id":"acme", "host_id":"host-1", "data_origin":ORIGIN, "trust_root_id":"root-1",
            "profiles":{"agent":{"revision":"rev-1","lease":{"default_seconds":1800,"maximum_seconds":3600}}}
        })).unwrap(),
        HostedManagementCredentials {
            lifecycle: RuntimeToken::new("lifecycle").unwrap(),
            customer_delete: RuntimeToken::new("delete").unwrap(),
        },
    ).unwrap();
    host.app.guests = Arc::new(
        crate::guest_slots::GuestSlots::with_limits("test", 1, 1, Duration::from_millis(500))
            .with_sandbox_limits(4, 4),
    );
    let issue_token = |exp| {
        verifier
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
                    operations: vec![wire::DataOperation::Exec],
                    cnf: wire::Confirmation {
                        jkt: thumbprint.clone(),
                    },
                    grant_id: grant.grant_id.clone(),
                    jti: Uuid::new_v4().to_string(),
                    iat: now / 1000,
                    nbf: now / 1000,
                    exp,
                },
            )
            .unwrap()
    };
    let state = DataState {
        host,
        verifier: Arc::clone(&verifier),
        active: Arc::new(Mutex::new(Vec::new())),
        wake_holds: Arc::new(Mutex::new(WakeHolds::default())),
        upload_bodies: Arc::new(Mutex::new(WakeHolds::default())),
        sleep_requests: Arc::new(Mutex::new(WakeHolds::default())),
        credentials: Arc::new(HostedDataCredentials {
            trust_admin: RuntimeToken::new("signers").unwrap(),
            local_operator: RuntimeToken::new("operator").unwrap(),
        }),
    };
    let app = data_router(state.clone());
    let route = format!("{PREFIX}{}/exec", target.sandbox_id);
    let request = |token: &str| {
        Request::post(&route)
            .header(header::AUTHORIZATION, format!("DPoP {token}"))
            .header(header::CONTENT_TYPE, "application/json")
            .header(
                DPOP,
                sign_proof(
                    &client,
                    &jwk,
                    "POST",
                    &format!("{ORIGIN}{route}"),
                    now / 1000,
                    Some(token),
                    None,
                ),
            )
            .body(Body::from(r#"{"argv":["true"]}"#))
            .unwrap()
    };
    let token = issue_token(now / 1000 + 60);
    // Both routes need the same proof as a command. The runtime then refuses,
    // because this test's sandbox is on another node.
    for (action, status, code) in [
        (
            "sleep",
            StatusCode::SERVICE_UNAVAILABLE,
            "result_unavailable",
        ),
        ("wake", StatusCode::CONFLICT, "sleep_unavailable"),
    ] {
        let route = format!("{PREFIX}{}/{action}", target.sandbox_id);
        let send = |proof_url: String| {
            let request = Request::post(&route)
                .header(header::AUTHORIZATION, format!("DPoP {token}"))
                .header(
                    DPOP,
                    sign_proof(
                        &client,
                        &jwk,
                        "POST",
                        &proof_url,
                        now / 1000,
                        Some(&token),
                        None,
                    ),
                )
                .body(Body::empty())
                .unwrap();
            let app = app.clone();
            async move {
                let response = app.oneshot(request).await.unwrap();
                let status = response.status();
                let body = axum::body::to_bytes(response.into_body(), 4096)
                    .await
                    .unwrap();
                let error = serde_json::from_slice::<wire::DataError>(&body).unwrap();
                (status, error.code)
            }
        };
        let refused = send(format!("{ORIGIN}{PREFIX}{}/exec", target.sandbox_id)).await;
        assert_eq!(refused.0, StatusCode::UNAUTHORIZED);
        assert_eq!(
            send(format!("{ORIGIN}{route}")).await,
            (status, code.into())
        );
    }
    let off = sleep_failure(pp_vmm::VmmError::SleepUnavailable.into());
    assert_eq!((off.0, off.1), (StatusCode::CONFLICT, "sleep_unavailable"));
    let resting = pp_vmm::VmmError::DiskStartResting {
        left: Duration::from_millis(119_500),
    };
    let resting = DataFailure::from(resting).into_response();
    assert_eq!(resting.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(resting.headers()[header::RETRY_AFTER], "120");
    assert_eq!(
        resting.headers()["x-paperplanes-queue-reason"],
        "disk_start_failed"
    );
    assert!(state.active.lock().unwrap().is_empty());
    let check = |status, code, retry| {
        let app = app.clone();
        let request = request(&token);
        let active = Arc::clone(&state.active);
        async move {
            let response = app.oneshot(request).await.unwrap();
            assert_eq!(response.status(), status);
            assert_eq!(
                response
                    .headers()
                    .get(header::RETRY_AFTER)
                    .map(|v| v.to_str().unwrap()),
                retry
            );
            let body = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            let error = serde_json::from_slice::<wire::DataError>(&body).unwrap();
            assert_eq!(error.code, code);
            assert!(active.lock().unwrap().is_empty());
        }
    };

    // The fake image has legacy concurrency. Even with an API configured
    // for four slots and four waiters, a second hosted request cannot queue.
    let first = GuestRequest::Exec {
        argv: vec!["true".into()],
        timeout_ms: None,
        vm_stats: false,
    };
    let mut busy = state
        .host
        .app
        .admit_guest(target.sandbox_id, &first, std::future::ready(Ok(())))
        .await
        .unwrap();
    busy.dispatch().unwrap();
    let runtime = &state.host.app.runtime;
    let before = std::time::Instant::now() - Duration::from_secs(1);
    runtime.seed_idle_request_tracking(target.sandbox_id, true, before);
    check(StatusCode::CONFLICT, "guest_busy", None).await;
    assert!(runtime.idle_last_activity(target.sandbox_id) > before);
    drop(busy);

    let mut running = state
        .host
        .app
        .guests
        .acquire(Uuid::new_v4(), crate::guest_slots::GuestClass::Exec, None)
        .await
        .unwrap();
    running.dispatch().unwrap();
    let mut queued = Box::pin(state.host.app.guests.acquire(
        Uuid::new_v4(),
        crate::guest_slots::GuestClass::Exec,
        None,
    ));
    std::future::poll_fn(|cx| {
        assert!(queued.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    check(StatusCode::TOO_MANY_REQUESTS, "guest_queue_full", Some("2")).await;
    drop(queued);
    check(
        StatusCode::SERVICE_UNAVAILABLE,
        "guest_queue_timeout",
        Some("2"),
    )
    .await;
    drop(running);
    check(StatusCode::SERVICE_UNAVAILABLE, "result_unavailable", None).await;

    struct StalledBody;
    impl http_body::Body for StalledBody {
        type Data = Bytes;
        type Error = std::convert::Infallible;

        fn poll_frame(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
            std::task::Poll::Pending
        }
    }

    let expires = now_ms().unwrap() / 1000 + 2;
    let short_token = issue_token(expires);
    let assert_expired = |response: Response| async {
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<wire::DataError>(&bytes)
                .unwrap()
                .code,
            "invalid_token"
        );
    };
    let mut slow_body = request(&short_token);
    *slow_body.body_mut() = Body::new(StalledBody);

    let mut queue_state = state.clone();
    queue_state.host.app.guests = Arc::new(crate::guest_slots::GuestSlots::with_limits(
        "test",
        1,
        1,
        Duration::from_secs(5),
    ));
    let mut blocker = queue_state
        .host
        .app
        .guests
        .acquire(Uuid::new_v4(), crate::guest_slots::GuestClass::Exec, None)
        .await
        .unwrap();
    blocker.dispatch().unwrap();
    let (slow, queued) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(
            app.clone().oneshot(slow_body),
            data_router(queue_state).oneshot(request(&short_token))
        )
    })
    .await
    .unwrap();
    assert_expired(slow.unwrap()).await;
    assert_expired(queued.unwrap()).await;
    drop(blocker);
    assert!(state.active.lock().unwrap().is_empty());

    // Exercise both middleware checks around a handler that returns after
    // the exp claim. A second HTTP request with the same token must fail.
    let expires = now_ms().unwrap() / 1000 + 2;
    let short_token = issue_token(expires);
    let long_exec = Router::new()
        .route(
            &format!("{PREFIX}{{id}}/exec"),
            post(move || async move {
                let remaining = (expires * 1000 + 10).saturating_sub(now_ms().unwrap());
                tokio::time::sleep(Duration::from_millis(remaining)).await;
                Json(json!({ "exit_code": 124, "timed_out": true, "stdout": "", "stderr": "" }))
            }),
        )
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_data_proof,
        ));
    let response = long_exec.oneshot(request(&short_token)).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let result = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<ExecResult>(&result)
            .unwrap()
            .timed_out,
        Some(true)
    );
    assert!(state.active.lock().unwrap().is_empty());
    assert_expired(app.oneshot(request(&short_token)).await.unwrap()).await;

    // Hold a handler open after the real proof middleware has registered it.
    // Revocation must cancel that handler and wait for its receiver to close.
    let entered = Arc::new(tokio::sync::Notify::new());
    let open = Router::new()
        .route(
            &format!("{PREFIX}{{id}}/exec"),
            post({
                let entered = entered.clone();
                move |Extension(_access): Extension<RequestAccess>| async move {
                    entered.notify_one();
                    std::future::pending::<StatusCode>().await
                }
            }),
        )
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_data_proof,
        ));
    let result = tokio::spawn(open.oneshot(request(&token)));
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .unwrap();
    let revoke = Request::post("/hosted/v1/local-revocations")
        .header(header::AUTHORIZATION, "Bearer operator")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({"kind":"grant", "subject_id":grant.grant_id}).to_string(),
        ))
        .unwrap();
    let revoked = tokio::time::timeout(
        Duration::from_secs(2),
        management::router(state.clone()).oneshot(revoke),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(revoked.status(), StatusCode::NO_CONTENT);
    let response = result.await.unwrap().unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(state.active.lock().unwrap().is_empty());
}

#[tokio::test]
async fn listener_credentials_are_purpose_scoped() {
    let routers = test_routers();
    for operation in ["exec", "sleep", "wake", "files"] {
        let reply = routers
            .data
            .clone()
            .oneshot(
                Request::builder()
                    .method(if operation == "files" { "GET" } else { "POST" })
                    .uri(format!("{PREFIX}{}/{operation}", Uuid::new_v4()))
                    .header(header::AUTHORIZATION, "Bearer standalone")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(reply.status(), StatusCode::UNAUTHORIZED);
    }

    for prefix in ["-", "_"] {
        let thumbprint = format!("{prefix}{}", "A".repeat(42));
        let revoke = |credential| {
            Request::builder()
                .method("POST")
                .uri("/hosted/v1/local-revocations")
                .header(header::AUTHORIZATION, format!("Bearer {credential}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"kind":"binding", "subject_id":thumbprint}).to_string(),
                ))
                .unwrap()
        };
        let reply = routers
            .data
            .clone()
            .oneshot(revoke("operator"))
            .await
            .unwrap();
        assert_eq!(reply.status(), StatusCode::NOT_FOUND);
        let reply = routers
            .management
            .clone()
            .oneshot(revoke("lifecycle"))
            .await
            .unwrap();
        assert_eq!(reply.status(), StatusCode::FORBIDDEN);
        let reply = routers
            .management
            .clone()
            .oneshot(revoke("operator"))
            .await
            .unwrap();
        assert_eq!(reply.status(), StatusCode::NO_CONTENT);
    }
}

#[tokio::test]
async fn invalid_management_shapes_reach_the_real_router() {
    let fixtures: Value = serde_json::from_str(FIXTURES).unwrap();
    let routers = test_routers();
    let mut invalid = fixtures["invalid"].as_array().unwrap().clone();
    let mut invalid_scope = fixtures["cases"]["lost_reply"][0]["request"]["value"].clone();
    invalid_scope["binding"]["operations"] = json!(["data:exec"]);
    invalid.push(json!({"schema":"Create","value":invalid_scope}));
    for (index, case) in invalid.iter().enumerate() {
        let (method, path) = match case["schema"].as_str().unwrap() {
            "Create" => ("POST", "/hosted/v1/sandboxes"),
            "Patch" => ("PATCH", "/hosted/v1/sandboxes"),
            "RevokeAccess" => ("POST", "/hosted/v1/revocations"),
            _ => continue,
        };
        let mut body = case["value"].clone();
        if body.get("budget").is_some() {
            body["budget"]["deadline_ms"] = json!(now_ms().unwrap() + 30_000);
        }
        let response = routers
            .management
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .header("Authorization", "Bearer lifecycle")
                    .header("Content-Type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        if index == 0 {
            let body = axum::body::to_bytes(response.into_body(), 2048)
                .await
                .unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&body).unwrap()["reason"],
                "policy_denied"
            );
        } else {
            assert_eq!(
                response.status(),
                StatusCode::BAD_REQUEST,
                "{}",
                case["schema"]
            );
        }
    }
}

#[test]
fn wake_holds_cap_each_sandbox_and_total_and_release_dropped_requests() {
    let holds = Arc::new(Mutex::new(WakeHolds::default()));
    let sandbox = Uuid::new_v4();
    let mut first = (0..8)
        .map(|_| WakeHold::acquire(&holds, sandbox, WakeHold::SANDBOX_LIMIT).unwrap())
        .collect::<Vec<_>>();
    assert!(matches!(
        WakeHold::acquire(&holds, sandbox, WakeHold::SANDBOX_LIMIT),
        Err(DataFailure(_, "guest_queue_timeout", ..))
    ));
    drop(first.pop());
    first.push(WakeHold::acquire(&holds, sandbox, WakeHold::SANDBOX_LIMIT).unwrap());

    let host = (0..56)
        .map(|_| WakeHold::acquire(&holds, Uuid::new_v4(), WakeHold::SANDBOX_LIMIT).unwrap())
        .collect::<Vec<_>>();
    assert!(WakeHold::acquire(&holds, Uuid::new_v4(), WakeHold::SANDBOX_LIMIT).is_err());
    drop(host);
    assert!(WakeHold::acquire(&holds, Uuid::new_v4(), WakeHold::SANDBOX_LIMIT).is_ok());
    drop(first);
    assert!(holds.lock().unwrap().per_sandbox.is_empty());
}

#[tokio::test]
async fn retry_dispatch_after_a_sleep_race_sends_only_the_undispatched_request() {
    let mut attempts = 0;
    let short_exec = GuestRequest::Exec {
        argv: vec!["true".into()],
        timeout_ms: Some(1),
        vm_stats: false,
    };
    let until = tokio::time::Instant::now() + Duration::from_secs(1);
    let result = retry_sleep_dispatch(until, short_exec, |request, remaining| {
        assert!(remaining > Duration::from_millis(1));
        assert!(matches!(
            request,
            GuestRequest::Exec {
                timeout_ms: Some(1),
                ..
            }
        ));
        attempts += 1;
        let first = attempts == 1;
        async move {
            if first {
                tokio::time::sleep(Duration::from_millis(20)).await;
                Err(DataFailure::wake_queue("sleep_transition"))
            } else {
                Ok(42)
            }
        }
    })
    .await;
    assert_eq!(result.unwrap(), 42);
    assert_eq!(attempts, 2);
}

#[test]
fn awake_requests_do_not_consume_a_wake_hold() {
    let holds = Arc::new(Mutex::new(WakeHolds::default()));
    let id = Uuid::new_v4();
    let _saturated = (0..8)
        .map(|_| WakeHold::acquire(&holds, id, WakeHold::SANDBOX_LIMIT).unwrap())
        .collect::<Vec<_>>();
    let request = RequestWake {
        until: tokio::time::Instant::now(),
        permit: Mutex::new(None),
        found: Mutex::new(None),
        ready: Mutex::new(None),
    };
    assert!(
        !request
            .hold_for_power(pp_api::power::SleepState::Awake, &holds, id)
            .unwrap()
    );
    assert!(
        request
            .hold_for_power(pp_api::power::SleepState::Asleep, &holds, id)
            .is_err()
    );
}

#[test]
fn stalled_uploads_are_limited_for_each_sandbox_and_only_with_sleep() {
    let holds = Arc::new(Mutex::new(WakeHolds::default()));
    let id = Uuid::new_v4();
    let _stalled = (0..5)
        .map(|_| upload_hold(&holds, id, Some(5)).unwrap())
        .collect::<Vec<_>>();
    assert!(upload_hold(&holds, id, Some(5)).is_err());
    assert!(upload_hold(&holds, id, Some(6)).unwrap().is_some());
    assert!(
        upload_hold(&holds, Uuid::new_v4(), Some(5))
            .unwrap()
            .is_some()
    );
    assert!(upload_hold(&holds, id, None).unwrap().is_none());
}

#[test]
fn a_disk_start_is_reported_to_data_clients() {
    let mut headers = HeaderMap::new();
    report_boot(&mut headers, 1, false);
    assert_eq!(headers["paperplanes-boot"], "1");
    assert!(!headers.contains_key("paperplanes-wake-reason"));
    report_boot(&mut headers, 2, true);
    assert_eq!(headers["paperplanes-boot"], "2");
    assert_eq!(
        headers["paperplanes-wake-reason"],
        "memory_checkpoint_unavailable"
    );
}
