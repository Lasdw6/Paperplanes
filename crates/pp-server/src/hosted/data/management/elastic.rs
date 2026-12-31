//! Signed orders and receipts for retiring this server.
use super::*;
use crate::runtime::elastic::ElasticCaller;
use pp_api::elastic;
use serde::de::DeserializeOwned;

pub(super) fn router() -> Router<DataState> {
    Router::new()
        .route("/hosted/v1/elastic", get(status))
        .route("/hosted/v1/elastic/open", post(open))
        .route("/hosted/v1/elastic/close", post(close))
        .route("/hosted/v1/elastic/retire", post(retire))
        .route("/hosted/v1/elastic/inventory", post(inventory))
}

fn instance(state: &DataState) -> Result<Uuid, HostedFailure> {
    state.host.elastic.ok_or_else(HostedFailure::hidden)
}

/// Read here and not from the node, which runs on the same machine, so a server
/// can still be closed while its node is down.
fn boot() -> Result<Uuid, RuntimeError> {
    crate::machine_boot_id().ok_or(RuntimeError::Conflict("machine boot ID is unavailable"))
}

fn authorize<T: DeserializeOwned>(
    runtime: &Runtime,
    state: &DataState,
    raw: &str,
    kind: &str,
) -> Result<(T, Uuid), RuntimeError> {
    let denied = || RuntimeError::Forbidden("elastic order denied");
    runtime.require_storage()?;
    let signed = jws::Jws::parse(raw).ok_or_else(denied)?;
    let header: wire::BootstrapHeader = signed.header().ok_or_else(denied)?;
    if header.alg != "ES256" || header.typ != kind || !identifier(&header.kid) {
        return Err(denied());
    }
    let enrollment = &state.host.enrollment;
    let (account, host) = (&enrollment.account_id, &enrollment.host_id);
    let jwk = {
        let store = runtime.read_store()?;
        if store.hosted_subject_revoked(account, host, "signer", &header.kid)? {
            return Err(denied());
        }
        store
            .hosted_signer(account, host, &header.kid)?
            .ok_or_else(denied)?
    };
    let key = jws::point(&jwk).ok_or_else(denied)?;
    let claims: elastic::Claims<T> = signed.verify(&key).ok_or_else(denied)?;
    let now = now_ms()? / 1000;
    if claims.iss != state.verifier.bootstrap_issuer
        || claims.aud != elastic::ORDER_AUDIENCE
        || !enrollment.owns(&claims.account_id, &claims.host_id)
        || claims.exp <= now
        || claims.iat > now.saturating_add(30)
        || !(1..=300).contains(&claims.exp.saturating_sub(claims.iat))
    {
        return Err(denied());
    }
    if boot()? != claims.boot_id {
        return Err(VmmError::BootConfirmationRequired.into());
    }
    Ok((claims.order, claims.boot_id))
}

fn failure(error: HttpError) -> HostedFailure {
    if error.code() == &ErrorCode::Forbidden {
        HostedFailure::denied()
    } else {
        error.into()
    }
}

fn check_operation(operation: &str) -> Result<(), RuntimeError> {
    if identifier(operation) {
        Ok(())
    } else {
        Err(RuntimeError::BadRequest("invalid operation ID"))
    }
}

/// Requests being served, including ones waiting for a sandbox to wake.
fn connections(state: &DataState) -> Result<u32, RuntimeError> {
    let active = state
        .active
        .lock()
        .map_err(|_| RuntimeError::Poisoned)?
        .len();
    let holds = |holds: &Mutex<WakeHolds>| {
        holds
            .lock()
            .map(|holds| holds.total)
            .map_err(|_| RuntimeError::Poisoned)
    };
    let total = active + holds(&state.wake_holds)? + holds(&state.upload_bodies)?;
    Ok(u32::try_from(total).unwrap_or(u32::MAX))
}

async fn order<T: DeserializeOwned + Send + 'static>(
    state: DataState,
    headers: HeaderMap,
    input: Payload<elastic::Request>,
    kind: &'static str,
    apply: impl FnOnce(
        &Runtime,
        T,
        &ElasticCaller<'_>,
        Instant,
    ) -> Result<elastic::Outcome, RuntimeError>
    + Send
    + 'static,
) -> HostedResponse<elastic::Outcome> {
    let instance = instance(&state)?;
    let mut request = payload(&state.host.lifecycle, &headers, input)?;
    let deadline = cap_budget(&mut request.budget)?;
    state
        .host
        .app
        .clone()
        .mutate(move |runtime| {
            let (order, boot_id) = authorize(runtime, &state, &request.signed_order, kind)?;
            if Instant::now() >= deadline {
                return Err(VmmError::GuestQueueTimeout.into());
            }
            let caller = ElasticCaller {
                instance,
                boot_id,
                connections: &|| connections(&state),
            };
            apply(runtime, order, &caller, deadline)
        })
        .await
        .map(Json)
        .map_err(failure)
}

async fn close(
    State(state): State<DataState>,
    headers: HeaderMap,
    input: Payload<elastic::Request>,
) -> HostedResponse<elastic::Outcome> {
    order(
        state,
        headers,
        input,
        elastic::CLOSE,
        |runtime, order: elastic::SetAdmission, _, _| {
            check_operation(&order.operation_id)?;
            runtime.close_elastic(&order)
        },
    )
    .await
}

async fn open(
    State(state): State<DataState>,
    headers: HeaderMap,
    input: Payload<elastic::Request>,
) -> HostedResponse<elastic::Outcome> {
    order(
        state,
        headers,
        input,
        elastic::OPEN,
        |runtime, order: elastic::SetAdmission, caller, deadline| {
            check_operation(&order.operation_id)?;
            runtime.open_elastic(&order, caller, deadline)
        },
    )
    .await
}

async fn retire(
    State(state): State<DataState>,
    headers: HeaderMap,
    input: Payload<elastic::Request>,
) -> HostedResponse<elastic::Outcome> {
    order(
        state,
        headers,
        input,
        elastic::RETIRE,
        |runtime, order: elastic::Retire, caller, deadline| {
            check_operation(&order.operation_id)?;
            runtime.retire_elastic(&order, caller, deadline)
        },
    )
    .await
}

async fn status(
    State(state): State<DataState>,
    headers: HeaderMap,
) -> HostedResponse<elastic::Status> {
    let runtime_instance = instance(&state)?;
    if !state.host.lifecycle.permits_admin(&headers) {
        return Err(HostedFailure::denied());
    }
    let key = state.verifier.session.public();
    let public_jwk = wire::PublicJwk {
        kty: "EC".into(),
        crv: "P-256".into(),
        x: jws::encode(&key[1..33]),
        y: jws::encode(&key[33..]),
    };
    state
        .host
        .app
        .clone()
        .run(move |runtime| {
            let deadline = Instant::now() + Duration::from_secs(5);
            Ok(elastic::Status {
                account_id: state.host.enrollment.account_id.clone(),
                host_id: state.host.enrollment.host_id.clone(),
                boot_id: boot()?,
                runtime_instance,
                state: runtime.elastic_state()?,
                disk_at_lease_end: runtime.disk_at_lease_end(deadline),
                receipt_issuer: state.verifier.session_issuer.clone(),
                receipt_key: elastic::ReceiptKey {
                    kid: state.verifier.session_kid.clone(),
                    public_jwk,
                },
            })
        })
        .await
        .map(Json)
        .map_err(failure)
}

async fn inventory(
    State(state): State<DataState>,
    headers: HeaderMap,
    input: Payload<elastic::InventoryRequest>,
) -> HostedResponse<elastic::Inventory> {
    let instance = instance(&state)?;
    let mut request = payload(&state.host.lifecycle, &headers, input)?;
    let deadline = cap_budget(&mut request.budget)?;
    if !elastic::valid_nonce(&request.nonce) {
        return Err(HostedFailure::invalid());
    }
    if !state
        .host
        .enrollment
        .owns(&request.account_id, &request.host_id)
    {
        return Err(HostedFailure::denied());
    }
    state
        .host
        .app
        .clone()
        .mutate(move |runtime| {
            if boot()? != request.boot_id {
                return Err(VmmError::BootConfirmationRequired.into());
            }
            let iat = now_ms()? / 1000;
            let exp = iat + elastic::RECEIPT_SECONDS;
            let caller = ElasticCaller {
                instance,
                boot_id: request.boot_id,
                connections: &|| connections(&state),
            };
            let (receipt, witness) = runtime.elastic_receipt(
                request.epoch,
                &request.nonce,
                exp * 1000,
                &caller,
                deadline,
            )?;
            let claims = elastic::Receipt {
                iss: state.verifier.session_issuer.clone(),
                aud: elastic::RECEIPT_AUDIENCE.into(),
                iat,
                exp,
                account_id: request.account_id,
                host_id: request.host_id,
                boot_id: witness.boot_id,
                runtime_instance: witness.runtime_instance,
                node_instance: witness.node_instance,
                admission: receipt.admission,
                epoch: receipt.epoch,
                nonce: request.nonce,
                sequence: receipt.sequence,
                result: if receipt.blockers.is_empty() {
                    elastic::ReceiptResult::Empty
                } else {
                    elastic::ReceiptResult::NotEmpty
                },
                blockers: receipt.blockers.to_vec(),
            };
            let header = wire::SessionHeader {
                alg: "ES256".into(),
                typ: elastic::INVENTORY.into(),
                kid: state.verifier.session_kid.clone(),
            };
            Ok(elastic::Inventory {
                receipt: state
                    .verifier
                    .session
                    .sign(&header, &claims)
                    .ok_or(RuntimeError::Conflict("receipt could not be signed"))?,
            })
        })
        .await
        .map(Json)
        .map_err(failure)
}
