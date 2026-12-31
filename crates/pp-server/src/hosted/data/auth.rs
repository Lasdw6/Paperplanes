use super::*;
use pp_store::{HostedRecord, NonceUse, ProofUse};

pub struct DataTrust {
    pub bootstrap_issuer: String,
    pub root: wire::PublicJwk,
    pub session_issuer: String,
    pub session_kid: String,
    pub session_key_pkcs8: Vec<u8>,
}

pub(super) struct Verifier {
    pub(super) bootstrap_issuer: String,
    pub(super) root: [u8; 65],
    pub(super) session_issuer: String,
    pub(super) session_kid: String,
    pub(super) session: jws::SessionSigner,
}

pub(super) struct Access {
    pub(super) grant: wire::ContinuationGrant,
    pub(super) signer: Option<String>,
    pub(super) expires_at_ms: u64,
}

pub(super) struct Destination<'a> {
    pub(super) method: &'a str,
    pub(super) htu: &'a str,
}

pub(super) struct DataProof<'a> {
    pub(super) token: &'a str,
    pub(super) proof: &'a str,
    pub(super) destination: Destination<'a>,
    pub(super) operation: wire::DataOperation,
    pub(super) nonce: Option<&'a str>,
}

impl Verifier {
    pub(super) fn new(trust: DataTrust) -> Result<Self, RuntimeError> {
        let invalid = || RuntimeError::BadRequest("invalid hosted data trust configuration");
        let root = jws::point(&trust.root).ok_or_else(invalid)?;
        let session =
            jws::SessionSigner::from_pkcs8(&trust.session_key_pkcs8).ok_or_else(invalid)?;
        if root.as_slice() == session.public()
            || !identifier(&trust.session_kid)
            || !issuer(&trust.bootstrap_issuer)
            || !issuer(&trust.session_issuer)
            || trust.session_issuer == trust.bootstrap_issuer
        {
            return Err(invalid());
        }
        Ok(Self {
            bootstrap_issuer: trust.bootstrap_issuer,
            root,
            session_issuer: trust.session_issuer,
            session_kid: trust.session_kid,
            session,
        })
    }

    pub(super) fn authorize(
        &self,
        store: &mut Store,
        target: &wire::Target,
        request: DataProof<'_>,
        now: u64,
    ) -> Result<Access, DataFailure> {
        let record = store
            .hosted_record_for_access(target)?
            .ok_or(DataFailure::HIDDEN)?;
        let moved = store.placement_superseded(target)?;
        if !moved {
            check_record(store, &record, now)?;
        }
        let verified = self.verify_access(store, target, request, now, record);
        if moved {
            return Err(if verified.is_ok() {
                DataFailure::MOVED
            } else {
                DataFailure::HIDDEN
            });
        }
        verified
    }

    fn verify_access(
        &self,
        store: &mut Store,
        target: &wire::Target,
        request: DataProof<'_>,
        now: u64,
        record: HostedRecord,
    ) -> Result<Access, DataFailure> {
        let grant = record.grant.ok_or(DataFailure::TOKEN)?;
        let token = jws::Jws::parse(request.token).ok_or(DataFailure::TOKEN)?;
        let header: wire::BootstrapHeader = token.header().ok_or(DataFailure::TOKEN)?;
        if header.alg != "ES256" || !identifier(&header.kid) {
            return Err(DataFailure::TOKEN);
        }
        let (key, issuer, signer) = match header.typ.as_str() {
            jws::BOOTSTRAP => {
                if store.hosted_subject_revoked(
                    &target.account_id,
                    &target.host_id,
                    "signer",
                    &header.kid,
                )? {
                    return Err(DataFailure::REVOKED);
                }
                let jwk = store
                    .hosted_signer(&target.account_id, &target.host_id, &header.kid)?
                    .ok_or(DataFailure::TOKEN)?;
                (
                    jws::point(&jwk).ok_or(DataFailure::TOKEN)?,
                    self.bootstrap_issuer.as_str(),
                    Some(header.kid),
                )
            }
            jws::SESSION if header.kid == self.session_kid => (
                self.session
                    .public()
                    .try_into()
                    .map_err(|_| DataFailure::UNAVAILABLE)?,
                self.session_issuer.as_str(),
                None,
            ),
            _ => return Err(DataFailure::TOKEN),
        };
        let claims: wire::TokenClaims = token.verify(&key).ok_or(DataFailure::TOKEN)?;
        let seconds = now / 1000;
        if claims.iss != issuer
            || claims.aud != jws::AUDIENCE
            || claims.account_id != target.account_id
            || claims.sub != target.sandbox_id
            || claims.host_id != target.host_id
            || claims.generation != target.generation
            || claims.grant_id != grant.grant_id
            || claims.cnf.jkt != grant.client_key_thumbprint
            || !identifier(&claims.jti)
            || claims.iat > claims.nbf
            || claims.nbf >= claims.exp
            || claims.iat > seconds + 30
            || claims.nbf > seconds + 30
            || claims.exp <= seconds
            || claims.exp - claims.iat > 300
            || claims.exp > record.expires_at_ms / 1000
            || claims.operations.is_empty()
            || claims.operations.iter().enumerate().any(|(index, op)| {
                !grant.operations.contains(op) || claims.operations[..index].contains(op)
            })
        {
            return Err(DataFailure::TOKEN);
        }
        let proof = verify_proof(
            &grant,
            request.proof,
            request.destination,
            Some(request.token),
            request.nonce,
            seconds,
        )?;
        if store.hosted_grant_revoked(&grant, signer.as_deref())? {
            return Err(DataFailure::REVOKED);
        }
        if !claims.operations.contains(&request.operation) {
            return Err(DataFailure::SCOPE);
        }
        consume(store, &grant, &proof, None, seconds)?;
        Ok(Access {
            grant,
            signer,
            expires_at_ms: claims.exp * 1000,
        })
    }

    pub(super) fn session(
        &self,
        store: &mut Store,
        target: &wire::Target,
        grant_id: &str,
        proof: &str,
        destination: Destination<'_>,
        now: u64,
    ) -> Result<wire::Credential, DataFailure> {
        let (grant, lease_seconds) = renewal_grant(store, target, grant_id, now)?;
        let seconds = now / 1000;
        let proof = verify_proof(&grant, proof, destination, None, None, seconds)?;
        let nonce = proof.nonce.as_deref().ok_or(DataFailure::PROOF)?;
        consume(
            store,
            &grant,
            &proof,
            Some(NonceUse { grant_id, nonce }),
            seconds,
        )?;
        let exp = (seconds + 300).min(lease_seconds);
        if exp <= seconds {
            return Err(DataFailure::EXPIRED);
        }
        let header = wire::SessionHeader {
            alg: "ES256".into(),
            typ: jws::SESSION.into(),
            kid: self.session_kid.clone(),
        };
        let claims = wire::TokenClaims {
            iss: self.session_issuer.clone(),
            aud: jws::AUDIENCE.into(),
            account_id: target.account_id.clone(),
            sub: target.sandbox_id,
            host_id: target.host_id.clone(),
            generation: target.generation,
            operations: grant.operations,
            cnf: wire::Confirmation {
                jkt: grant.client_key_thumbprint,
            },
            grant_id: grant.grant_id,
            jti: Uuid::new_v4().to_string(),
            iat: seconds,
            nbf: seconds,
            exp,
        };
        Ok(wire::Credential {
            token_type: "DPoP".into(),
            access_token: self
                .session
                .sign(&header, &claims)
                .ok_or(DataFailure::UNAVAILABLE)?,
            expires_at: from_ms(exp * 1000)?,
        })
    }
}

fn issuer(text: &str) -> bool {
    !text.is_empty() && text.len() <= 512 && text.bytes().all(|byte| byte.is_ascii_graphic())
}

pub(super) fn live_record(
    store: &Store,
    target: &wire::Target,
    now: u64,
) -> Result<HostedRecord, DataFailure> {
    // A pending shortening may already be active on the node. A pending
    // extension only expands access once its acknowledgement is committed.
    let record = store
        .hosted_record_for_access(target)?
        .ok_or(DataFailure::HIDDEN)?;
    check_record(store, &record, now)?;
    Ok(record)
}

fn check_record(store: &Store, record: &HostedRecord, now: u64) -> Result<(), DataFailure> {
    let target = &record.sandbox.target;
    if store.placement_fenced(target)? {
        return Err(DataFailure::HIDDEN);
    }
    if record.sandbox.state == wire::SandboxState::Expired {
        return Err(DataFailure::EXPIRED);
    }
    let waiting = || DataFailure::wake_queue("waiting_for_boot_confirmation");
    let current = crate::runtime::placement::placement_boot_current(record);
    if !current && store.boot_confirmation_required(&target.account_id, &target.host_id)? {
        return Err(waiting());
    }
    if record.sandbox.state != wire::SandboxState::Running {
        return Err(DataFailure::HIDDEN);
    }
    if now >= record.expires_at_ms {
        return Err(DataFailure::EXPIRED);
    }
    // Without a control plane that confirms, the runtime does it itself in a moment.
    if !current {
        return Err(waiting());
    }
    Ok(())
}

pub(super) fn renewal_grant(
    store: &Store,
    target: &wire::Target,
    grant_id: &str,
    now: u64,
) -> Result<(wire::ContinuationGrant, u64), DataFailure> {
    let record = live_record(store, target, now)?;
    let grant = record
        .grant
        .filter(|grant| grant.grant_id == grant_id)
        .ok_or(DataFailure::HIDDEN)?;
    if store.hosted_grant_revoked(&grant, None)? {
        return Err(DataFailure::REVOKED);
    }
    Ok((grant, record.expires_at_ms / 1000))
}

fn verify_proof(
    grant: &wire::ContinuationGrant,
    proof: &str,
    destination: Destination<'_>,
    token: Option<&str>,
    nonce: Option<&str>,
    now: u64,
) -> Result<wire::DpopClaims, DataFailure> {
    let proof = jws::Jws::parse(proof).ok_or(DataFailure::PROOF)?;
    let header: wire::DpopHeader = proof.header().ok_or(DataFailure::PROOF)?;
    if header.alg != "ES256" || header.typ != jws::PROOF {
        return Err(DataFailure::PROOF);
    }
    let key = jws::point(&header.jwk).ok_or(DataFailure::PROOF)?;
    if jws::thumbprint(&header.jwk) != grant.client_key_thumbprint {
        return Err(DataFailure::PROOF);
    }
    let claims: wire::DpopClaims = proof.verify(&key).ok_or(DataFailure::PROOF)?;
    if claims.htm != destination.method
        || claims.htu != destination.htu
        || !identifier(&claims.jti)
        || claims.iat < now.saturating_sub(60)
        || claims.iat > now + 30
        || claims.ath != token.map(jws::digest)
        || claims
            .nonce
            .as_ref()
            .is_some_and(|nonce| nonce.is_empty() || nonce.len() > 256)
    {
        return Err(DataFailure::PROOF);
    }
    if let Some(nonce) = nonce
        && claims.nonce.as_deref() != Some(nonce)
    {
        return Err(DataFailure::nonce(nonce));
    }
    Ok(claims)
}

fn consume(
    store: &mut Store,
    grant: &wire::ContinuationGrant,
    proof: &wire::DpopClaims,
    nonce: Option<NonceUse<'_>>,
    now: u64,
) -> Result<(), DataFailure> {
    if store.consume_hosted_proof(
        &grant.target,
        ProofUse {
            jkt: &grant.client_key_thumbprint,
            jti: &proof.jti,
            now: now as i64,
            retain_through: (proof.iat + 60) as i64,
        },
        nonce,
    )? {
        Ok(())
    } else {
        Err(DataFailure::PROOF)
    }
}
