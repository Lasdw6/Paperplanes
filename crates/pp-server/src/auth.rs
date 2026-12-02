use crate::http_error::HttpError;
use axum::{
    extract::{Request, State},
    http::{StatusCode, header},
    middleware::Next,
    response::Response,
};
use pp_api::ErrorCode;
use std::sync::Arc;
use subtle::ConstantTimeEq;
use thiserror::Error;

#[derive(Clone)]
pub struct RuntimeToken(Arc<str>);

#[derive(Debug, Error)]
#[error("runtime token must be a nonempty bearer token")]
pub struct InvalidToken;

impl RuntimeToken {
    pub fn new(value: &str) -> Result<Self, InvalidToken> {
        let value = value.trim_end_matches(['\r', '\n']);
        let prefix = value.trim_end_matches('=');
        if prefix.is_empty()
            || !prefix
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-._~+/".contains(&byte))
        {
            return Err(InvalidToken);
        }
        Ok(Self(value.into()))
    }
}

pub(crate) async fn require_bearer(
    State(expected): State<RuntimeToken>,
    request: Request,
    next: Next,
) -> Result<Response, HttpError> {
    let mut auth = request.headers().get_all(header::AUTHORIZATION).iter();
    let token = auth
        .next()
        .and_then(|header| header.to_str().ok())
        .and_then(|value| value.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("Bearer"))
        .map(|(_, token)| token.trim_start_matches(' '));
    if auth.next().is_none()
        && token.is_some_and(|token| bool::from(token.as_bytes().ct_eq(expected.0.as_bytes())))
    {
        return Ok(next.run(request).await);
    }
    Err(HttpError::new(
        StatusCode::UNAUTHORIZED,
        ErrorCode::Unauthorized,
        "valid bearer token required",
    ))
}
