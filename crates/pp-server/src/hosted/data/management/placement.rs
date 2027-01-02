use super::*;
use crate::{
    hosted::{Detail, published},
    runtime::Released,
};
use pp_api::placement;
use pp_store::OrderSigner;
use serde::de::DeserializeOwned;

pub(super) fn router() -> Router<DataState> {
    Router::new()
        .route("/hosted/v1/placements", post(place))
        .route("/hosted/v1/placements/confirm", post(confirm))
        .route("/hosted/v1/placements/supersede", post(supersede))
}

/// The signer can lose its rights after this, so the order is checked again where it takes
/// effect.
fn authorize<T: DeserializeOwned>(
    runtime: &Runtime,
    state: &DataState,
    raw: &str,
    kind: &str,
) -> Result<(placement::Claims<T>, OrderSigner), RuntimeError> {
    let denied = || RuntimeError::Forbidden("placement order denied");
    if !state.host.placements {
        return Err(denied());
    }
    runtime.require_storage()?;
    let signed = jws::Jws::parse(raw).ok_or_else(denied)?;
    let header: wire::BootstrapHeader = signed.header().ok_or_else(denied)?;
    if header.alg != "ES256" || header.typ != kind || !identifier(&header.kid) {
        return Err(denied());
    }
    let enrollment = &state.host.enrollment;
    let store = runtime.read_store()?;
    let jwk = store
        .active_hosted_signer(
            &enrollment.account_id,
            &enrollment.host_id,
            &enrollment.trust_root_id,
            &header.kid,
        )?
        .ok_or_else(denied)?;
    let key = jws::point(&jwk).ok_or_else(denied)?;
    let claims: placement::Claims<T> = signed.verify(&key).ok_or_else(denied)?;
    let now = now_ms()? / 1000;
    if claims.iss != state.verifier.bootstrap_issuer
        || claims.aud != placement::AUDIENCE
        || !enrollment.owns(&claims.target.account_id, &claims.target.host_id)
        || !valid_target(&claims.target)
        || claims.target.generation > 9_007_199_254_740_991
        || claims.target.sandbox_id.is_nil()
        || claims.exp <= now
        || claims.iat > now.saturating_add(30)
        || !(1..=300).contains(&claims.exp.saturating_sub(claims.iat))
    {
        return Err(denied());
    }
    // From the first valid order on, this server waits for a confirmation after each
    // reboot. That must be on disk before the control plane can rely on an answer. An
    // order that is refused later counts too: this control plane can also start the
    // sandboxes elsewhere because the machine was stopped, without another order here.
    let known = store.boot_confirmation_required(&enrollment.account_id, &enrollment.host_id)?;
    drop(store);
    if !known {
        runtime
            .store()?
            .require_boot_confirmation(&enrollment.account_id, &enrollment.host_id)?;
    }
    let Some(boot_id) = runtime.placement_boot_id() else {
        return Err(RuntimeError::Backup(pp_api::BackupError::Busy));
    };
    if boot_id != claims.boot_id {
        return Err(VmmError::BootConfirmationRequired.into());
    }
    let signer = OrderSigner {
        trust_root: enrollment.trust_root_id.clone(),
        kid: header.kid,
    };
    Ok((claims, signer))
}

fn placement_failure(error: HttpError) -> HostedFailure {
    if error.code() == &ErrorCode::Forbidden {
        HostedFailure::denied()
    } else {
        error.into()
    }
}

async fn place(
    State(state): State<DataState>,
    headers: HeaderMap,
    input: Payload<placement::Request>,
) -> HostedResponse<pp_api::hosted::CreateOutcome> {
    let mut request = payload(&state.host.lifecycle, &headers, input)?;
    let deadline = cap_budget(&mut request.budget)?;
    Ok(Json(published(
        state
            .host
            .app
            .clone()
            .backup(move |runtime| {
                let (claims, signer) =
                    authorize(runtime, &state, &request.signed_order, placement::PLACE)?;
                runtime.place(
                    &state.host.enrollment,
                    claims,
                    request.budget,
                    deadline,
                    Some(signer),
                )
            })
            .await
            .map_err(placement_failure)?,
    )))
}

async fn confirm(
    State(state): State<DataState>,
    headers: HeaderMap,
    input: Payload<placement::Request>,
) -> HostedResponse<placement::Acknowledged> {
    let mut request = payload(&state.host.lifecycle, &headers, input)?;
    let deadline = cap_budget(&mut request.budget)?;
    Ok(Json(
        state
            .host
            .app
            .clone()
            .mutate(move |runtime| {
                let (claims, signer): (placement::Claims<placement::Confirm>, _) =
                    authorize(runtime, &state, &request.signed_order, placement::CONFIRM)?;
                if Instant::now() >= deadline {
                    return Err(RuntimeError::Driver(VmmError::GuestQueueTimeout));
                }
                runtime.confirm_placement(&claims.target, claims.boot_id, Some(&signer))?;
                Ok(placement::Acknowledged {
                    target: claims.target,
                    boot_id: claims.boot_id,
                })
            })
            .await
            .map_err(placement_failure)?,
    ))
}

async fn supersede(
    State(state): State<DataState>,
    headers: HeaderMap,
    input: Payload<placement::Request>,
) -> HostedResponse<placement::Superseded> {
    let mut request = payload(&state.host.lifecycle, &headers, input)?;
    let deadline = cap_budget(&mut request.budget)?;
    Ok(Json(
        state
            .host
            .app
            .clone()
            .mutate(move |runtime| {
                let (claims, signer): (placement::Claims<placement::Supersede>, _) =
                    authorize(runtime, &state, &request.signed_order, placement::SUPERSEDE)?;
                let placement::Supersede {
                    successor,
                    accept_disk_gap,
                } = claims.order;
                if !valid_target(&successor)
                    || successor.account_id != claims.target.account_id
                    || successor.sandbox_id != claims.target.sandbox_id
                    || claims.target.generation.checked_add(1) != Some(successor.generation)
                {
                    return Err(RuntimeError::BadRequest("invalid placement successor"));
                }
                if Instant::now() >= deadline {
                    return Err(RuntimeError::Driver(VmmError::GuestQueueTimeout));
                }
                match runtime.supersede_placement(
                    &claims.target,
                    &successor,
                    accept_disk_gap,
                    deadline,
                    Some(&signer),
                ) {
                    Ok(Released::To(final_snapshot)) => Ok(Ok(placement::Superseded {
                        final_snapshot,
                        target: claims.target,
                        boot_id: claims.boot_id,
                    })),
                    Ok(Released::NotBackedUp(refusal)) => Ok(Err(HostedFailure::new(
                        StatusCode::CONFLICT,
                        HostedFailureCode::SandboxNotBackedUp,
                        "the last changes are not backed up, so the sandbox was not released",
                    )
                    .because(Detail {
                        reason: refusal.reason.as_str(),
                        captured_at: refusal.captured_at,
                        disk_state: refusal.disk_state,
                    }))),
                    Err(RuntimeError::Driver(VmmError::PlacementAwake)) => {
                        Ok(Err(HostedFailure::new(
                            StatusCode::CONFLICT,
                            HostedFailureCode::SandboxAwake,
                            "the sandbox is awake, so it was not released",
                        )))
                    }
                    Err(error) => Err(error),
                }
            })
            .await
            .map_err(placement_failure)??,
    ))
}
