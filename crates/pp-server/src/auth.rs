use crate::{http_error::HttpError, runtime::Runtime};
use axum::{
    extract::{Request, State},
    http::{HeaderMap, Method, StatusCode, header},
    middleware::Next,
    response::Response,
};
use pp_api::ErrorCode;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::sync::Arc;
use subtle::ConstantTimeEq;
use thiserror::Error;

#[derive(Clone)]
pub struct RuntimeToken(Arc<[ScopedToken]>);

#[derive(Clone, Copy, Deserialize, PartialEq, PartialOrd)]
#[serde(rename_all = "snake_case")]
enum Scope {
    Read,
    Operate,
    Admin,
}

struct ScopedToken {
    digest: [u8; 32],
    scope: Scope,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TokenEntry {
    sha256: String,
    scope: Scope,
}

#[derive(Debug, Error)]
#[error("expected a nonempty JSON array of unique SHA-256 token hashes and scopes")]
pub struct InvalidToken;

impl RuntimeToken {
    /// Constructs an administrator credential for embedding and contract tests.
    pub fn new(value: &str) -> Result<Self, InvalidToken> {
        let value = value.trim_end_matches(['\r', '\n']);
        if !valid_bearer(value) {
            return Err(InvalidToken);
        }
        Ok(Self(Arc::from([ScopedToken {
            digest: Sha256::digest(value).into(),
            scope: Scope::Admin,
        }])))
    }

    pub fn from_hash_file(value: &str) -> Result<Self, InvalidToken> {
        let entries: Vec<TokenEntry> = serde_json::from_str(value).map_err(|_| InvalidToken)?;
        let mut tokens: Vec<ScopedToken> = Vec::new();
        for entry in entries {
            let digest = decode_hash(&entry.sha256).ok_or(InvalidToken)?;
            if tokens.iter().any(|token| token.digest == digest) {
                return Err(InvalidToken);
            }
            tokens.push(ScopedToken {
                digest,
                scope: entry.scope,
            });
        }
        if tokens.is_empty() {
            return Err(InvalidToken);
        }
        Ok(Self(tokens.into()))
    }

    fn scope(&self, headers: &HeaderMap) -> Option<Scope> {
        let digest = Sha256::digest(bearer(headers)?);
        let mut scope = None;
        for token in self.0.iter() {
            if bool::from(token.digest.ct_eq(digest.as_slice())) {
                scope = Some(token.scope);
            }
        }
        scope
    }

    pub(crate) fn overlaps(&self, other: &Self) -> bool {
        self.0
            .iter()
            .any(|token| other.0.iter().any(|entry| token.digest == entry.digest))
    }

    pub(crate) fn permits_admin(&self, headers: &HeaderMap) -> bool {
        self.scope(headers) == Some(Scope::Admin)
    }
}

fn decode_hash(value: &str) -> Option<[u8; 32]> {
    let bytes = value.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let mut digest = [0; 32];
    let (pairs, _) = bytes.as_chunks::<2>();
    for (byte, pair) in digest.iter_mut().zip(pairs) {
        *byte =
            ((pair[0] as char).to_digit(16)? as u8) << 4 | (pair[1] as char).to_digit(16)? as u8;
    }
    Some(digest)
}

fn valid_bearer(value: &str) -> bool {
    let prefix = value.trim_end_matches('=');
    !prefix.is_empty()
        && prefix
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-._~+/".contains(&byte))
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    let mut auth = headers.get_all(header::AUTHORIZATION).iter();
    let (scheme, token) = auth.next()?.to_str().ok()?.split_once(' ')?;
    let token = token.trim_start_matches(' ');
    (auth.next().is_none() && scheme.eq_ignore_ascii_case("Bearer") && valid_bearer(token))
        .then_some(token)
}

pub(crate) async fn require_bearer(
    State((expected, runtime)): State<(RuntimeToken, Arc<Runtime>)>,
    request: Request,
    next: Next,
) -> Result<Response, HttpError> {
    let required = match *request.method() {
        Method::DELETE => Scope::Admin,
        Method::GET | Method::HEAD
            if !request
                .uri()
                .path()
                .strip_prefix("/v0/sandboxes/")
                .is_some_and(|path| path.ends_with("/files")) =>
        {
            Scope::Read
        }
        _ => Scope::Operate,
    };
    require_scope(expected, runtime, request, next, required).await
}

pub(crate) async fn require_admin(
    State((expected, runtime)): State<(RuntimeToken, Arc<Runtime>)>,
    request: Request,
    next: Next,
) -> Result<Response, HttpError> {
    require_scope(expected, runtime, request, next, Scope::Admin).await
}

async fn require_scope(
    expected: RuntimeToken,
    runtime: Arc<Runtime>,
    request: Request,
    next: Next,
    required: Scope,
) -> Result<Response, HttpError> {
    let scope = expected.scope(request.headers()).ok_or_else(|| {
        HttpError::new(
            StatusCode::UNAUTHORIZED,
            ErrorCode::Unauthorized,
            "valid bearer token required",
        )
    })?;
    if scope < required {
        return Err(HttpError::new(
            StatusCode::FORBIDDEN,
            ErrorCode::Forbidden,
            "insufficient token scope",
        ));
    }
    let _activity = if runtime.tracks_idle_requests() {
        request
            .uri()
            .path()
            .strip_prefix("/v0/sandboxes/")
            .and_then(|path| {
                let (id, action) = path.split_once('/').unwrap_or((path, ""));
                match (request.method().as_str(), action) {
                    ("GET", "files")
                    | ("PUT", "files")
                    | ("DELETE", "")
                    | ("POST", "exec" | "pause" | "resume" | "sleep" | "wake" | "snapshots") => {
                        Some(id)
                    }
                    _ => None,
                }
            })
            .and_then(|id| uuid::Uuid::parse_str(id).ok())
            .and_then(|id| runtime.track_idle_request(id, false))
    } else {
        None
    };
    Ok(next.run(request).await)
}
