use super::{Config, S3, s3::Owner};
use pp_api::BackupError;
use ring::signature::{ED25519, UnparsedPublicKey};
use serde::Deserialize;
use uuid::Uuid;

const MAX_EVIDENCE: usize = 4096;
const MAX_VALIDITY_MS: u64 = 5 * 60 * 1_000;

#[derive(Debug, thiserror::Error)]
pub enum FenceError {
    #[error("backup fencing evidence is invalid, untrusted, or expired")]
    Invalid,
    #[error("fencing authority has not confirmed a stopped host and settled storage requests")]
    Unfenced,
    #[error("registration does not match the fencing evidence or its owner is unknown")]
    Mismatch,
    #[error("backup coordination failed: {0:?}")]
    Backup(BackupError),
}

impl From<BackupError> for FenceError {
    fn from(error: BackupError) -> Self {
        Self::Backup(error)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Evidence {
    version: u8,
    pub(super) bucket: String,
    pub(super) prefix: String,
    pub(super) holder: Uuid,
    pub(super) cleanup: bool,
    pub(super) owner: Owner,
    pub(super) reference: String,
    host_state: HostState,
    storage_quiesced: bool,
    issued_at_ms: u64,
    expires_at_ms: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum HostState {
    Running,
    Stopped,
    Terminated,
}

impl Evidence {
    pub(super) fn verify(
        key: &[u8],
        evidence: &[u8],
        signature: &[u8],
    ) -> Result<Self, FenceError> {
        if evidence.len() > MAX_EVIDENCE {
            return Err(FenceError::Invalid);
        }
        UnparsedPublicKey::new(&ED25519, key)
            .verify(evidence, signature)
            .map_err(|_| FenceError::Invalid)?;
        let proof: Self = serde_json::from_slice(evidence).map_err(|_| FenceError::Invalid)?;
        if proof.version != 1
            || !crate::runtime::hosted::identifier(&proof.owner.host_id)
            || proof.reference.trim().is_empty()
            || proof.reference.chars().any(char::is_control)
        {
            return Err(FenceError::Invalid);
        }
        if matches!(proof.host_state, HostState::Running) || !proof.storage_quiesced {
            return Err(FenceError::Unfenced);
        }
        proof.check_expiry()?;
        Ok(proof)
    }

    pub(super) fn check_expiry(&self) -> Result<(), FenceError> {
        let now = pp_vmm::unix_millis().map_err(|_| FenceError::Invalid)?;
        if self.issued_at_ms > now
            || self.expires_at_ms <= now
            || self.expires_at_ms.saturating_sub(self.issued_at_ms) > MAX_VALIDITY_MS
        {
            return Err(FenceError::Invalid);
        }
        Ok(())
    }
}

/// Remove one registration using an operator-pinned fencing authority's receipt.
pub async fn clear_backup_registration(
    public_key: &[u8],
    evidence: &[u8],
    signature: &[u8],
) -> Result<(), FenceError> {
    let proof = Evidence::verify(public_key, evidence, signature)?;
    let config = Config::from_env()?.ok_or(BackupError::Disabled)?;
    S3::new(config).await.clear_registration(&proof).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::{
        rand::SystemRandom,
        signature::{Ed25519KeyPair, KeyPair},
    };
    use serde_json::json;

    #[test]
    fn a_receipt_must_be_signed_current_and_confirm_storage_quiescence() {
        let key = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
        let key = Ed25519KeyPair::from_pkcs8(key.as_ref()).unwrap();
        let now = pp_vmm::unix_millis().unwrap();
        let mut receipt = json!({
            "version": 1,
            "bucket": "backup-test",
            "prefix": "paperplanes/v1/",
            "holder": Uuid::new_v4(),
            "cleanup": true,
            "owner": {"host_id": "host", "boot_id": Uuid::new_v4()},
            "reference": "fence-test",
            "host_state": "terminated",
            "storage_quiesced": true,
            "issued_at_ms": now - 1_000,
            "expires_at_ms": now + 60_000,
        });
        let public = key.public_key().as_ref();
        let verify = |receipt: &serde_json::Value| {
            let data = serde_json::to_vec(receipt).unwrap();
            Evidence::verify(public, &data, key.sign(&data).as_ref())
        };
        assert!(verify(&receipt).is_ok());
        let data = serde_json::to_vec(&receipt).unwrap();
        let signature = key.sign(&data);
        let mut tampered = data.clone();
        tampered.push(b' ');
        assert!(matches!(
            Evidence::verify(public, &tampered, signature.as_ref()),
            Err(FenceError::Invalid)
        ));
        receipt["storage_quiesced"] = json!(false);
        assert!(matches!(verify(&receipt), Err(FenceError::Unfenced)));
        receipt["storage_quiesced"] = json!(true);
        receipt["expires_at_ms"] = json!(now);
        assert!(matches!(verify(&receipt), Err(FenceError::Invalid)));
    }
}
