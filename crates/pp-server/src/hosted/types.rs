use super::*;
use axum::body::Bytes;
use runtime::sandbox_types::{TypeError, TypePut};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const APPROVAL_FORMAT: &str = "paperplanes.sandbox-type-internet.v1";

pub(super) async fn list_types(State(state): State<HostedState>, headers: HeaderMap) -> Response {
    if !state.lifecycle.permits_admin(&headers) {
        return type_response(
            StatusCode::FORBIDDEN,
            "policy_denied",
            "hosted credential denied",
        );
    }
    match state
        .app
        .run_runtime(move |runtime| runtime.list_hosted_types(&state.enrollment.account_id))
        .await
    {
        Ok(list) => Json(list).into_response(),
        Err(error) => type_error(error),
    }
}

pub(super) async fn put_type(
    State(state): State<HostedState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !state.lifecycle.permits_admin(&headers) {
        return type_response(
            StatusCode::FORBIDDEN,
            "policy_denied",
            "hosted credential denied",
        );
    }
    #[derive(Deserialize)]
    struct Bound {
        account_id: String,
        host_id: String,
    }
    if let Ok(bound) = serde_json::from_slice::<Bound>(&body)
        && !state.enrollment.owns(&bound.account_id, &bound.host_id)
    {
        return type_response(
            StatusCode::NOT_FOUND,
            "not_found",
            "host enrollment not found",
        );
    }
    let request: TypePut = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(_) => return type_error(TypeError::Invalid.into()),
    };
    let revision = request.version;
    let type_id = request.type_id.clone();
    let result = state
        .app
        .run_runtime(move |runtime| {
            runtime.put_hosted_type(&state.enrollment, request, |approval, closed| {
                approve(
                    approval,
                    &state.enrollment.account_id,
                    &type_id,
                    revision,
                    closed,
                    |proof| runtime.verify_hosted_type_approval(proof),
                )
            })
        })
        .await;
    match result {
        Ok(result) => Json(result).into_response(),
        Err(error) => type_error(error),
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ApprovalManifest {
    account_id: String,
    approved_at_ms: u64,
    format: String,
    internet: String,
    type_id: String,
    version: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Proof {
    manifest: String,
    assertion: Assertion,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Assertion {
    credential_id: String,
    authenticator_data: String,
    client_data_json: String,
    signature: String,
}

fn approve(
    approval: Option<&Value>,
    account: &str,
    type_id: &str,
    version: u64,
    closed: u64,
    verifies: impl FnOnce(&Value) -> bool,
) -> Result<u64, TypeError> {
    let approval = approval.ok_or(TypeError::ApprovalRequired)?;
    let proof: Proof =
        serde_json::from_value(approval.clone()).map_err(|_| TypeError::ApprovalInvalid)?;
    let manifest: ApprovalManifest =
        serde_json::from_str(&proof.manifest).map_err(|_| TypeError::ApprovalInvalid)?;
    let assertion = proof.assertion;
    if manifest.account_id != account
        || manifest.type_id != type_id
        || manifest.format != APPROVAL_FORMAT
        || manifest.internet != "open"
        || !(closed < manifest.version && manifest.version <= version)
        || manifest.approved_at_ms >= (1 << 53)
        || serde_json::to_string(&manifest).ok().as_deref() != Some(proof.manifest.as_str())
        || [
            assertion.credential_id,
            assertion.authenticator_data,
            assertion.client_data_json,
            assertion.signature,
        ]
        .iter()
        .any(|field| field.is_empty() || field.len() > 16 * 1024)
        || !verifies(approval)
    {
        return Err(TypeError::ApprovalInvalid);
    }
    Ok(manifest.version)
}

fn type_response(status: StatusCode, code: &str, message: &str) -> Response {
    (status, Json(json!({"code": code, "message": message}))).into_response()
}

fn type_error(error: RuntimeError) -> Response {
    use TypeError::*;
    let RuntimeError::SandboxType(error) = error else {
        tracing::warn!(%error, "sandbox type request failed");
        return type_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "internal",
            "sandbox type request unavailable",
        );
    };
    let (status, code) = match error {
        Invalid => (StatusCode::BAD_REQUEST, "type_invalid"),
        Stale => (StatusCode::CONFLICT, "type_version_stale"),
        ImageMissing => (StatusCode::UNPROCESSABLE_ENTITY, "type_image_missing"),
        TooLarge { resource, limit } => return (StatusCode::UNPROCESSABLE_ENTITY, Json(json!({
            "code": "type_too_large", "message": error.to_string(), "resource": resource, "limit": limit,
        }))).into_response(),
        LimitExceeded => (StatusCode::UNPROCESSABLE_ENTITY, "type_limit_exceeded"),
        SleepUnavailable => (StatusCode::UNPROCESSABLE_ENTITY, "type_sleep_unavailable"),
        InternetDisabled => (StatusCode::FORBIDDEN, "type_internet_disabled"),
        InternetCheckFailed => (StatusCode::SERVICE_UNAVAILABLE, "type_internet_check_failed"),
        ApprovalRequired => (StatusCode::FORBIDDEN, "type_approval_required"),
        ApprovalInvalid => (StatusCode::FORBIDDEN, "type_approval_invalid"),
        TooMany => (StatusCode::CONFLICT, "type_too_many"),
    };
    type_response(status, code, &error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::verify_type_assertion;

    #[test]
    #[ignore = "requires a locally built Pilot binary at PP_TEST_PILOT_BIN"]
    fn pinned_owner_approval_uses_the_real_verifier_and_rejects_a_replay() {
        let binary = std::path::PathBuf::from(std::env::var_os("PP_TEST_PILOT_BIN").unwrap());
        let fixture: Value = serde_json::from_str(include_str!(
            "../../../../contracts/runtime-api/sandbox-types/v1/hosted-types.fixtures.json"
        ))
        .unwrap();
        let proof = &fixture["internet_approval"]["proof"];
        let directory = tempfile::tempdir().unwrap();
        let credential = directory.path().join("approval-passkeys.json");
        let pins = |name| {
            std::fs::write(&credential, fixture["internet_approval"][name].to_string()).unwrap()
        };
        let verifier = |proof: &Value| verify_type_assertion(&binary, &credential, proof);

        pins("pins");
        assert!(verify_type_assertion(&binary, &credential, proof));
        assert!(matches!(
            approve(Some(proof), "test-account", "browser", 4, 3, verifier),
            Ok(4)
        ));
        assert!(matches!(
            approve(Some(proof), "test-account", "browser", 5, 4, verifier),
            Err(TypeError::ApprovalInvalid)
        ));
        assert!(matches!(
            approve(Some(proof), "test-account", "browser", 3, 0, verifier),
            Err(TypeError::ApprovalInvalid)
        ));
        assert!(matches!(
            approve(Some(proof), "other-account", "browser", 4, 0, verifier),
            Err(TypeError::ApprovalInvalid)
        ));
        assert!(matches!(
            approve(
                Some(proof),
                "test-account",
                "different-type",
                4,
                0,
                verifier
            ),
            Err(TypeError::ApprovalInvalid)
        ));
        pins("wrong_pins");
        assert!(matches!(
            approve(Some(proof), "test-account", "browser", 4, 0, verifier),
            Err(TypeError::ApprovalInvalid)
        ));
    }
}

#[cfg(test)]
mod approval_persistence {
    use super::*;
    use crate::node::verify_type_assertion;
    use pp_store::Store;

    #[test]
    #[ignore = "requires a locally built Pilot binary at PP_TEST_PILOT_BIN"]
    fn a_signed_open_version_cannot_reopen_a_type_after_a_close_and_restart() {
        let binary = std::path::PathBuf::from(std::env::var_os("PP_TEST_PILOT_BIN").unwrap());
        let fixture: Value = serde_json::from_str(include_str!(
            "../../../../contracts/runtime-api/sandbox-types/v1/hosted-types.fixtures.json"
        ))
        .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let credential = directory.path().join("owner-pins.json");
        let state = directory.path().join("runtime.sqlite3");
        std::fs::write(
            &credential,
            fixture["internet_approval"]["pins"].to_string(),
        )
        .unwrap();
        let enrollment = serde_json::from_value(json!({
            "account_id":"test-account","host_id":"test-host",
            "data_origin":"https://test-host.example.test","trust_root_id":"test-root",
            "profiles":{"agent":{"revision":"enrolled-agent-r1","lease":{"default_seconds":1800,"maximum_seconds":86400}}}
        })).unwrap();
        let open = || {
            let runtime = Runtime::new(
                Store::open(&state, "local").unwrap(),
                &pp_profile::built_in_profiles().unwrap(),
                None,
                NonZeroU32::new(8).unwrap(),
            )
            .unwrap();
            runtime.pin_hosted(&enrollment).unwrap();
            runtime
        };
        let put = |runtime: &Runtime, body: Value| {
            let upper = body["version"].as_u64().unwrap();
            runtime.put_hosted_type(
                &enrollment,
                serde_json::from_value(body).unwrap(),
                |proof, closed| {
                    approve(proof, "test-account", "browser", upper, closed, |proof| {
                        verify_type_assertion(&binary, &credential, proof)
                    })
                },
            )
        };
        let runtime = open();
        let mut open_request = fixture["runtime_put_open"].clone();
        let mut absent_stop = open_request.clone();
        absent_stop["version"] = json!(3);
        absent_stop["active"] = json!(false);
        absent_stop.as_object_mut().unwrap().remove("approval");
        assert!(put(&runtime, absent_stop.clone()).is_ok());
        absent_stop["version"] = json!(4);
        absent_stop["active"] = json!(true);
        assert!(matches!(
            put(&runtime, absent_stop),
            Err(RuntimeError::SandboxType(TypeError::ApprovalRequired))
        ));
        assert!(put(&runtime, open_request.clone()).is_ok());
        std::fs::write(
            &credential,
            fixture["internet_approval"]["wrong_pins"].to_string(),
        )
        .unwrap();
        let mut stop = open_request.clone();
        stop["version"] = json!(5);
        stop["active"] = json!(false);
        assert!(
            put(&runtime, stop).is_ok(),
            "old proof must not block a stop"
        );
        std::fs::write(
            &credential,
            fixture["internet_approval"]["pins"].to_string(),
        )
        .unwrap();
        let mut close = fixture["runtime_put"].clone();
        close["version"] = json!(6);
        assert!(put(&runtime, close).is_ok());
        drop(runtime);

        let runtime = open();
        open_request["version"] = json!(7);
        assert!(matches!(
            put(&runtime, open_request),
            Err(RuntimeError::SandboxType(TypeError::ApprovalInvalid))
        ));
        let current = runtime.list_hosted_types("test-account").unwrap();
        assert_eq!(current["types"][0]["version"], 6);
        assert_eq!(current["types"][0]["spec"]["internet"], "blocked");
    }
}
