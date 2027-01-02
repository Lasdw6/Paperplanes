use super::*;
use pp_api::hosted::{ContinuationGrant, PublicJwk, SignerSetClaims, Target};

pub struct ProofUse<'a> {
    pub jkt: &'a str,
    pub jti: &'a str,
    pub now: i64,
    pub retain_through: i64,
}

pub struct NonceUse<'a> {
    pub grant_id: &'a str,
    pub nonce: &'a str,
}

/// Names the key that signed an order, so that it can be checked again later.
#[derive(Clone, Debug, serde::Deserialize, Eq, PartialEq, serde::Serialize)]
pub struct OrderSigner {
    pub trust_root: String,
    pub kid: String,
}

#[derive(Debug)]
pub enum JournalUpdate {
    Applied(String),
    Conflict,
}

impl Store {
    pub fn pin_hosted_data(
        &self,
        account: &str,
        host: &str,
        fingerprint: &[u8],
    ) -> Result<bool, StoreError> {
        let scope = params![account, host, fingerprint];
        self.db.execute(
            "INSERT INTO hosted_data_pins (account_id, host_id, fingerprint) VALUES (?1, ?2, ?3) ON CONFLICT DO NOTHING",
            scope,
        )?;
        Ok(self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM hosted_data_pins
            WHERE account_id = ?1 AND host_id = ?2 AND fingerprint = ?3)",
            scope,
            |row| row.get(0),
        )?)
    }

    pub fn hosted_signer(
        &self,
        account: &str,
        host: &str,
        kid: &str,
    ) -> Result<Option<PublicJwk>, StoreError> {
        let jwk: Option<String> = self.db.query_row(
            "SELECT jwk FROM hosted_signers WHERE account_id = ?1 AND host_id = ?2 AND kid = ?3 AND active = 1",
            params![account, host, kid], |row| row.get(0),
        ).optional()?;
        Ok(jwk.as_deref().map(serde_json::from_str).transpose()?)
    }

    /// The key of a signer that may sign orders now.
    pub fn active_hosted_signer(
        &self,
        account: &str,
        host: &str,
        trust_root: &str,
        kid: &str,
    ) -> Result<Option<PublicJwk>, StoreError> {
        for (kind, subject) in [("signer", kid), ("trust_root", trust_root)] {
            if revoked(&self.db, account, host, kind, subject)? {
                return Ok(None);
            }
        }
        self.hosted_signer(account, host, kid)
    }

    /// Whether the signer of an order may still sign orders for its target. Ask the store
    /// that also records what the order does, and keep it until then.
    pub fn order_signer_active(
        &self,
        target: &Target,
        signer: &OrderSigner,
    ) -> Result<bool, StoreError> {
        let key = self.active_hosted_signer(
            &target.account_id,
            &target.host_id,
            &signer.trust_root,
            &signer.kid,
        )?;
        Ok(key.is_some())
    }

    pub fn install_hosted_signers(
        &mut self,
        host: &str,
        set: &SignerSetClaims,
        digest: &[u8],
        applied_at: &str,
    ) -> Result<JournalUpdate, StoreError> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let version = i64::try_from(set.version).map_err(|_| StoreError::Timestamp)?;
        let account = &set.account_id;
        let saved: Option<(Vec<u8>, String)> = tx
            .query_row(
                "SELECT digest, applied_at FROM hosted_signer_set_receipts
             WHERE account_id = ?1 AND host_id = ?2 AND version = ?3",
                params![account, host, version],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((previous, time)) = saved {
            return Ok(if previous == digest {
                JournalUpdate::Applied(time)
            } else {
                JournalUpdate::Conflict
            });
        }
        let latest: i64 = tx.query_row(
            "SELECT coalesce(max(version), 0) FROM hosted_signer_set_receipts WHERE account_id = ?1 AND host_id = ?2",
            params![account, host], |row| row.get(0),
        )?;
        if version <= latest || revoked(&tx, account, host, "trust_root", &set.root_id)? {
            return Ok(JournalUpdate::Conflict);
        }
        tx.execute(
            "UPDATE hosted_signers SET active = 0 WHERE account_id = ?1 AND host_id = ?2",
            params![account, host],
        )?;
        for signer in &set.signers {
            let jwk = serde_json::to_string(&signer.public_jwk)?;
            if revoked(&tx, account, host, "signer", &signer.kid)? || tx.execute(
                "INSERT INTO hosted_signers (account_id, host_id, kid, jwk, active) VALUES (?1, ?2, ?3, ?4, 1)
                 ON CONFLICT DO UPDATE SET active = 1 WHERE jwk = excluded.jwk",
                params![account, host, signer.kid, jwk],
            )? == 0 {
                return Ok(JournalUpdate::Conflict);
            }
        }
        tx.execute("INSERT INTO hosted_signer_set_receipts (account_id, host_id, version, digest, applied_at)
            VALUES (?1, ?2, ?3, ?4, ?5)", params![account, host, version, digest, applied_at])?;
        tx.commit()?;
        Ok(JournalUpdate::Applied(applied_at.to_owned()))
    }

    pub fn hosted_grant_revoked(
        &self,
        grant: &ContinuationGrant,
        signer: Option<&str>,
    ) -> Result<bool, StoreError> {
        let target = &grant.target;
        for (kind, id) in [
            ("grant", grant.grant_id.as_str()),
            ("account_key", &grant.originating_key_id),
            ("binding", &grant.client_key_thumbprint),
            ("trust_root", &grant.trust_root_id),
        ]
        .into_iter()
        .chain(signer.map(|kid| ("signer", kid)))
        {
            if revoked(&self.db, &target.account_id, &target.host_id, kind, id)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub fn hosted_subject_revoked(
        &self,
        account: &str,
        host: &str,
        kind: &str,
        subject: &str,
    ) -> Result<bool, StoreError> {
        revoked(&self.db, account, host, kind, subject)
    }

    pub fn revoke_hosted(
        &mut self,
        account: &str,
        host: &str,
        kind: &str,
        subject: &str,
        at: &str,
        sequence: Option<i64>,
    ) -> Result<JournalUpdate, StoreError> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(sequence) = sequence {
            let previous: Option<(String, String, String)> = tx
                .query_row(
                    "SELECT kind, subject_id, applied_at FROM hosted_revocation_receipts
                 WHERE account_id = ?1 AND host_id = ?2 AND sequence = ?3",
                    params![account, host, sequence],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?;
            if let Some((saved_kind, saved_subject, at)) = previous {
                return Ok(if saved_kind == kind && saved_subject == subject {
                    JournalUpdate::Applied(at)
                } else {
                    JournalUpdate::Conflict
                });
            }
            let latest: i64 = tx.query_row(
                "SELECT coalesce(max(sequence), 0) FROM hosted_revocation_receipts WHERE account_id = ?1 AND host_id = ?2",
                params![account, host], |row| row.get(0),
            )?;
            if latest.checked_add(1) != Some(sequence) {
                return Ok(JournalUpdate::Conflict);
            }
            tx.execute(
                "INSERT INTO hosted_revocation_receipts
                 (account_id, host_id, sequence, kind, subject_id, applied_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![account, host, sequence, kind, subject, at],
            )?;
        }
        tx.execute(
            "INSERT INTO hosted_revocations (account_id, host_id, kind, subject_id)
            VALUES (?1, ?2, ?3, ?4) ON CONFLICT DO NOTHING",
            params![account, host, kind, subject],
        )?;
        tx.commit()?;
        Ok(JournalUpdate::Applied(at.to_owned()))
    }

    pub fn hosted_challenge(
        &self,
        target: &Target,
        grant: &ContinuationGrant,
        now: i64,
        nonce: &str,
        expires: i64,
    ) -> Result<(String, i64), StoreError> {
        let previous: Option<(String, i64)> = self
            .db
            .query_row(
                "SELECT nonce, expires_at FROM hosted_challenges
                 WHERE account_id=?1 AND host_id=?2 AND sandbox_id=?3 AND generation=?4
                   AND grant_id=?5 AND jkt=?6",
                params![
                    target.account_id,
                    target.host_id,
                    target.sandbox_id,
                    target.generation as i64,
                    grant.grant_id,
                    grant.client_key_thumbprint
                ],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((nonce, expiry)) = previous
            && expiry > now
            && expiry <= expires
        {
            return Ok((nonce, expiry));
        }
        self.db.execute(
            "INSERT INTO hosted_challenges
            (account_id, host_id, sandbox_id, generation, grant_id, jkt, nonce, expires_at)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
            ON CONFLICT DO UPDATE SET generation=excluded.generation, grant_id=excluded.grant_id,
                jkt=excluded.jkt, nonce=excluded.nonce, expires_at=excluded.expires_at",
            params![
                target.account_id,
                target.host_id,
                target.sandbox_id,
                target.generation as i64,
                grant.grant_id,
                grant.client_key_thumbprint,
                nonce,
                expires
            ],
        )?;
        Ok((nonce.to_owned(), expires))
    }

    /// Check and consume a proof and second-leg nonce in a single durable write.
    pub fn consume_hosted_proof(
        &mut self,
        target: &Target,
        proof: ProofUse<'_>,
        nonce: Option<NonceUse<'_>>,
    ) -> Result<bool, StoreError> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let scope = params![target.account_id, target.host_id, proof.now];
        if tx.execute(
            "UPDATE hosted_data_pins SET last_proof_time = ?3
             WHERE account_id = ?1 AND host_id = ?2 AND last_proof_time <= ?3",
            scope,
        )? == 0
        {
            return Ok(false);
        }
        if let Some(nonce) = nonce
            && tx.execute(
                "DELETE FROM hosted_challenges WHERE account_id = ?1 AND host_id = ?2 AND sandbox_id = ?3
                    AND generation = ?4 AND grant_id = ?5 AND jkt = ?6 AND nonce = ?7 AND expires_at > ?8",
                params![target.account_id, target.host_id, target.sandbox_id, target.generation as i64,
                    nonce.grant_id, proof.jkt, nonce.nonce, proof.now],
            )? != 1
        {
            return Ok(false);
        }
        tx.execute("DELETE FROM hosted_proofs WHERE account_id = ?1 AND host_id = ?2 AND retain_through < ?3", scope)?;
        if tx.execute(
            "INSERT INTO hosted_proofs (account_id, host_id, jkt, jti, retain_through)
             VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT DO NOTHING",
            params![
                target.account_id,
                target.host_id,
                proof.jkt,
                proof.jti,
                proof.retain_through
            ],
        )? != 1
        {
            return Ok(false);
        }
        tx.commit()?;
        Ok(true)
    }
}

fn revoked(
    db: &Connection,
    account: &str,
    host: &str,
    kind: &str,
    subject: &str,
) -> Result<bool, StoreError> {
    Ok(db
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM hosted_revocations
        WHERE account_id = ?1 AND host_id = ?2 AND kind = ?3 AND subject_id = ?4)",
        )?
        .query_row(params![account, host, kind, subject], |row| row.get(0))?)
}

#[cfg(test)]
mod challenge_tests {
    use super::*;
    #[test]
    fn maintenance_prunes_only_expired_hosted_challenges() {
        let store = Store::in_memory("local").unwrap();
        store.db.execute_batch("PRAGMA foreign_keys=OFF;
            INSERT INTO hosted_challenges VALUES ('fixture','host',X'01',1,'grant','key','old',5);
            INSERT INTO hosted_challenges VALUES ('fixture','host',X'02',1,'grant','key','valid',7);").unwrap();
        store.purge_expired_keys(5_000).unwrap();
        let nonces: Vec<String> = store
            .db
            .prepare("SELECT nonce FROM hosted_challenges")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(nonces, ["valid"]);
    }
}
