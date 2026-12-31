use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use pp_api::hosted::PublicJwk;
use ring::{
    rand::{SecureRandom, SystemRandom},
    signature::{self, EcdsaKeyPair, KeyPair},
};
use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};

pub(super) const BOOTSTRAP: &str = "pp-bootstrap+jwt";
pub(super) const SESSION: &str = "pp-session+jwt";
pub(super) const PROOF: &str = "dpop+jwt";
pub(super) const SIGNER_SET: &str = "pp-signers+jwt";
pub(super) const AUDIENCE: &str = "paperplanes.runtime.data.v1";

pub(super) struct Jws<'a> {
    input: &'a str,
    head: &'a str,
    claims: &'a str,
    signature: Vec<u8>,
}

impl<'a> Jws<'a> {
    pub(super) fn parse(value: &'a str) -> Option<Self> {
        if value.len() > 8192 {
            return None;
        }
        let (input, signature) = value.rsplit_once('.')?;
        let (head, claims) = input.split_once('.')?;
        if head.is_empty() || claims.is_empty() || claims.contains('.') {
            return None;
        }
        let signature = B64.decode(signature).ok()?;
        (signature.len() == 64).then_some(Self {
            input,
            head,
            claims,
            signature,
        })
    }

    pub(super) fn header<T: DeserializeOwned>(&self) -> Option<T> {
        serde_json::from_slice(&B64.decode(self.head).ok()?).ok()
    }

    pub(super) fn verify<T: DeserializeOwned>(&self, key: &[u8]) -> Option<T> {
        signature::UnparsedPublicKey::new(&signature::ECDSA_P256_SHA256_FIXED, key)
            .verify(self.input.as_bytes(), &self.signature)
            .ok()?;
        serde_json::from_slice(&B64.decode(self.claims).ok()?).ok()
    }
}

pub(super) fn point(jwk: &PublicJwk) -> Option<[u8; 65]> {
    if jwk.kty != "EC" || jwk.crv != "P-256" || jwk.x.len() != 43 || jwk.y.len() != 43 {
        return None;
    }
    let x: [u8; 32] = B64.decode(&jwk.x).ok()?.try_into().ok()?;
    let y: [u8; 32] = B64.decode(&jwk.y).ok()?.try_into().ok()?;
    let mut key = [0; 65];
    key[0] = 4;
    key[1..33].copy_from_slice(&x);
    key[33..].copy_from_slice(&y);
    Some(key)
}

pub(super) fn thumbprint(jwk: &PublicJwk) -> String {
    // Call after point() validates the coordinates and identifiers.
    digest(format!(
        r#"{{"crv":"P-256","kty":"EC","x":"{}","y":"{}"}}"#,
        jwk.x, jwk.y
    ))
}

pub(super) fn valid_thumbprint(value: &str) -> bool {
    value.len() == 43 && B64.decode(value).is_ok_and(|decoded| decoded.len() == 32)
}

pub(super) fn encode(value: impl AsRef<[u8]>) -> String {
    B64.encode(value)
}

pub(super) fn digest(value: impl AsRef<[u8]>) -> String {
    B64.encode(Sha256::digest(value))
}

pub(super) fn opaque_nonce() -> Option<String> {
    let mut value = [0_u8; 32];
    SystemRandom::new().fill(&mut value).ok()?;
    Some(B64.encode(value))
}

pub(super) struct SessionSigner(EcdsaKeyPair);

impl SessionSigner {
    pub(super) fn from_pkcs8(pkcs8: &[u8]) -> Option<Self> {
        EcdsaKeyPair::from_pkcs8(
            &signature::ECDSA_P256_SHA256_FIXED_SIGNING,
            pkcs8,
            &SystemRandom::new(),
        )
        .ok()
        .map(Self)
    }

    pub(super) fn public(&self) -> &[u8] {
        self.0.public_key().as_ref()
    }

    pub(super) fn sign(&self, header: &impl Serialize, claims: &impl Serialize) -> Option<String> {
        let head = B64.encode(serde_json::to_vec(header).ok()?);
        let claims = B64.encode(serde_json::to_vec(claims).ok()?);
        let input = format!("{head}.{claims}");
        let signature = self.0.sign(&SystemRandom::new(), input.as_bytes()).ok()?;
        Some(format!("{input}.{}", B64.encode(signature.as_ref())))
    }
}
