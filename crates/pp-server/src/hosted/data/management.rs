mod elastic;
mod placement;

use super::*;
use pp_store::JournalUpdate;
use std::collections::HashSet;

pub(super) fn router(state: DataState) -> Router {
    // Without the switch these paths stay unknown, as on earlier runtimes.
    let elastic = if state.host.elastic.is_some() {
        elastic::router()
    } else {
        Router::new()
    };
    Router::new()
        .merge(placement::router())
        .merge(elastic)
        .route("/hosted/v1/revocations", post(revoke))
        .route("/hosted/v1/signer-set", put(install))
        .route("/hosted/v1/local-revocations", post(local_revoke))
        .layer(DefaultBodyLimit::max(16 * 1024))
        .with_state(state)
}

fn unavailable() -> HostedFailure {
    HostedFailure::new(
        StatusCode::SERVICE_UNAVAILABLE,
        super::super::HostedFailureCode::ServiceUnavailable,
        "hosted journal unavailable",
    )
}

fn conflict() -> HostedFailure {
    HostedFailure::new(
        StatusCode::CONFLICT,
        super::super::HostedFailureCode::Conflict,
        "hosted journal update conflicts with local state",
    )
}

async fn install(
    State(state): State<DataState>,
    headers: HeaderMap,
    request: Payload<wire::InstallSignerSet>,
) -> HostedResponse<wire::SignerSetApplied> {
    let request = payload(&state.credentials.trust_admin, &headers, request)?;
    let enrollment = &state.host.enrollment;
    if !enrollment.owns(&request.account_id, &request.host_id) {
        return Err(HostedFailure::denied());
    }
    let signed = jws::Jws::parse(&request.signed_set).ok_or_else(HostedFailure::invalid)?;
    let header: wire::BootstrapHeader = signed.header().ok_or_else(HostedFailure::invalid)?;
    if header.alg != "ES256"
        || header.typ != jws::SIGNER_SET
        || header.kid != enrollment.trust_root_id
    {
        return Err(HostedFailure::denied());
    }
    let set: wire::SignerSetClaims = signed
        .verify(&state.verifier.root)
        .ok_or_else(HostedFailure::denied)?;
    if set.account_id != enrollment.account_id
        || set.root_id != enrollment.trust_root_id
        || !(1..=9_007_199_254_740_991).contains(&set.version)
        || !(1..=32).contains(&set.signers.len())
    {
        return Err(HostedFailure::denied());
    }
    let mut kids = HashSet::new();
    let mut keys = HashSet::new();
    for signer in &set.signers {
        let key = jws::point(&signer.public_jwk).ok_or_else(HostedFailure::invalid)?;
        if key == state.verifier.root
            || key.as_slice() == state.verifier.session.public()
            || signer.kid == state.verifier.session_kid
            || !identifier(&signer.kid)
            || !kids.insert(&signer.kid)
            || !keys.insert(key)
        {
            return Err(HostedFailure::invalid());
        }
    }
    let digest = jws::digest(&request.signed_set);
    let enrolled = state.host.enrollment.clone();
    Ok(Json(
        state
            .host
            .app
            .run(move |runtime| {
                runtime.require_storage()?;
                let mut store = runtime.store()?;
                let now = from_ms(now_ms()?)?;
                match store.install_hosted_signers(
                    &request.host_id,
                    &set,
                    digest.as_bytes(),
                    &now,
                )? {
                    JournalUpdate::Applied(applied_at) => {
                        drop(store);
                        runtime.withdraw_orders(&enrolled)?;
                        Ok(wire::SignerSetApplied {
                            account_id: request.account_id,
                            host_id: request.host_id,
                            version: set.version,
                            applied_at,
                        })
                    }
                    JournalUpdate::Conflict => Err(RuntimeError::Conflict(
                        "signer set update conflicts with the local trust journal",
                    )),
                }
            })
            .await?,
    ))
}

async fn revoke(
    State(state): State<DataState>,
    headers: HeaderMap,
    request: Payload<wire::RevokeAccess>,
) -> HostedResponse<wire::RevocationApplied> {
    let request = payload(&state.host.lifecycle, &headers, request)?;
    if !state
        .host
        .enrollment
        .owns(&request.account_id, &request.host_id)
    {
        return Err(HostedFailure::denied());
    }
    if !(1..=9_007_199_254_740_991).contains(&request.sequence) {
        return Err(HostedFailure::invalid());
    }
    let applied_at = apply(
        &state,
        request.kind,
        request.subject_id,
        Some(request.sequence as i64),
    )
    .await?;
    Ok(Json(wire::RevocationApplied {
        account_id: request.account_id,
        host_id: request.host_id,
        sequence: request.sequence,
        applied_at,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LocalRevocation {
    kind: wire::RevocationKind,
    subject_id: String,
}

async fn local_revoke(
    State(state): State<DataState>,
    headers: HeaderMap,
    request: Payload<LocalRevocation>,
) -> Result<StatusCode, HostedFailure> {
    let request = payload(&state.credentials.local_operator, &headers, request)?;
    apply(&state, request.kind, request.subject_id, None).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn apply(
    state: &DataState,
    kind: wire::RevocationKind,
    subject: String,
    sequence: Option<i64>,
) -> Result<String, HostedFailure> {
    let valid_subject = match kind {
        wire::RevocationKind::Binding => jws::valid_thumbprint(&subject),
        _ => identifier(&subject),
    };
    if !valid_subject {
        return Err(HostedFailure::invalid());
    }
    let state = state.clone();
    let (at, sessions) = tokio::task::spawn_blocking(move || {
        // Take the same lock as registration. A concurrent request either
        // observes the durable revoke or has a cancellation receiver here.
        let active = state.active.lock().map_err(|_| unavailable())?;
        let runtime = &state.host.app.runtime;
        runtime.require_storage().map_err(|_| unavailable())?;
        let mut store = runtime.store().map_err(|_| unavailable())?;
        let enrollment = &state.host.enrollment;
        let now = now_ms().and_then(from_ms).map_err(|_| unavailable())?;
        let kind_name = match kind {
            wire::RevocationKind::Grant => "grant",
            wire::RevocationKind::AccountKey => "account_key",
            wire::RevocationKind::Signer => "signer",
            wire::RevocationKind::Binding => "binding",
            wire::RevocationKind::TrustRoot => "trust_root",
        };
        let at = match store
            .revoke_hosted(
                &enrollment.account_id,
                &enrollment.host_id,
                kind_name,
                &subject,
                &now,
                sequence,
            )
            .map_err(|error| {
                runtime.observe_store_error(error.into());
                unavailable()
            })? {
            JournalUpdate::Applied(at) => at,
            JournalUpdate::Conflict => return Err(conflict()),
        };
        let mut sessions = Vec::new();
        for session in active.iter() {
            let grant = &session.access.grant;
            let matches = match kind {
                wire::RevocationKind::Grant => grant.grant_id == subject,
                wire::RevocationKind::AccountKey => grant.originating_key_id == subject,
                wire::RevocationKind::Signer => session.access.signer.as_deref() == Some(&subject),
                wire::RevocationKind::Binding => grant.client_key_thumbprint == subject,
                wire::RevocationKind::TrustRoot => grant.trust_root_id == subject,
            };
            if matches && !session.cancel.is_closed() {
                session.cancel.send_replace(true);
                sessions.push(session.cancel.clone());
            }
        }
        drop(store);
        drop(active);
        if matches!(
            kind,
            wire::RevocationKind::Signer | wire::RevocationKind::TrustRoot
        ) {
            // A repeated revocation comes here again, also if this fails.
            runtime
                .withdraw_orders(&state.host.enrollment)
                .map_err(|_| unavailable())?;
        }
        Ok((at, sessions))
    })
    .await
    .map_err(|_| unavailable())??;
    for session in sessions {
        session.closed().await;
    }
    Ok(at)
}
