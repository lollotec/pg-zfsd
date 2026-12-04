//! Bearer-token auth for the TCP listener (DESIGN.md §6). Tokens are configured as SHA-256
//! digests (`auth.token_sha256`), so the config file holds no usable secret. A presented token
//! is hashed and compared against every digest in constant time. The Unix socket relies on file
//! permissions instead (mode 0660, `listen.unix_group`).

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use sha2::{Digest, Sha256};

use super::error_response;

/// The accepted token digests.
#[derive(Debug, Clone, Default)]
pub struct Tokens(Arc<Vec<[u8; 32]>>);

impl Tokens {
    /// From hex digests (validated by the config loader; invalid entries are skipped).
    pub fn from_hex(digests: &[String]) -> Self {
        Self(Arc::new(digests.iter().filter_map(|d| decode_hex32(d)).collect()))
    }

    /// Whether `token` hashes to one of the digests. Every digest is compared, each in
    /// constant time, so timing reveals neither which digest nor how much of it matched.
    pub fn accepts(&self, token: &str) -> bool {
        let presented: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        self.0.iter().fold(false, |found, d| found | ct_eq(d, &presented))
    }
}

/// SHA-256 of `token` in lowercase hex: what goes into `auth.token_sha256`.
pub fn token_digest_hex(token: &str) -> String {
    Sha256::digest(token.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

fn ct_eq(a: &[u8; 32], b: &[u8; 32]) -> bool {
    std::hint::black_box(a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y))) == 0
}

fn decode_hex32(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(s.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Some(out)
}

/// Middleware: require `Authorization: Bearer <token>` with an accepted token.
pub async fn require_token(State(tokens): State<Tokens>, req: Request, next: Next) -> Response {
    let token = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim);
    match token {
        Some(t) if tokens.accepts(t) => next.run(req).await,
        _ => {
            let mut resp =
                error_response(StatusCode::UNAUTHORIZED, "unauthorized", "a valid bearer token is required")
                    .into_response();
            resp.headers_mut().insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
            resp
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digests_match_only_their_token() {
        let tokens = Tokens::from_hex(&[token_digest_hex("s3cret"), token_digest_hex("other")]);
        assert!(tokens.accepts("s3cret") && tokens.accepts("other"));
        assert!(!tokens.accepts("s3cre") && !tokens.accepts("") && !tokens.accepts("S3CRET"));
        assert!(!Tokens::default().accepts("s3cret"));
        // Upper-case hex in the config is fine.
        assert!(Tokens::from_hex(&[token_digest_hex("x").to_uppercase()]).accepts("x"));
        // Known vector: SHA-256("abc").
        assert_eq!(token_digest_hex("abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }
}
