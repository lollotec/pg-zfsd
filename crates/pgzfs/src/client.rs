//! A small HTTP/1.1 client for the pg-zfsd API, over the Unix socket or TCP (plain HTTP with
//! a bearer token: loopback or trusted networks only, as for the daemon's TCP listener).

use std::path::PathBuf;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::header::{AUTHORIZATION, CONTENT_TYPE, HOST};
use hyper::{Method, Request, StatusCode};
use hyper_util::rt::TokioIo;
use pgzfs_types as wire;
use serde::de::DeserializeOwned;
use serde::Serialize;
use uuid::Uuid;

/// Where the daemon listens.
#[derive(Debug, Clone)]
pub enum Endpoint {
    Unix(PathBuf),
    /// `host:port`, with the bearer token the TCP listener requires.
    Tcp {
        authority: String,
        token: Option<String>,
    },
}

impl Endpoint {
    /// Parse an `http://host:port` URL.
    pub fn from_url(url: &str, token: Option<String>) -> Result<Self> {
        let rest = url.strip_prefix("http://").ok_or_else(|| {
            ClientError::Usage(format!(
                "unsupported URL {url:?}: only http://host:port (use the Unix socket, or an SSH tunnel to it, across untrusted networks)"
            ))
        })?;
        let authority = rest.trim_end_matches('/');
        if authority.is_empty() || authority.contains('/') {
            return Err(ClientError::Usage(format!("expected http://host:port, got {url:?}")));
        }
        Ok(Self::Tcp { authority: authority.to_owned(), token })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    /// The daemon answered with an error.
    #[error("{} ({status}): {}", .error.code, .error.message)]
    Api { status: u16, error: wire::ApiError },
    #[error("cannot reach the daemon at {endpoint}: {message}")]
    Connect { endpoint: String, message: String },
    #[error("{0}")]
    Transport(String),
    #[error("unexpected response: {0}")]
    Decode(String),
    #[error("{0}")]
    Usage(String),
}

impl ClientError {
    /// The API error code, if the daemon answered with an error.
    pub fn code(&self) -> Option<&str> {
        match self {
            ClientError::Api { error, .. } => Some(&error.code),
            _ => None,
        }
    }
}

pub type Result<T> = std::result::Result<T, ClientError>;

#[derive(Debug, Clone)]
pub struct Client {
    endpoint: Endpoint,
}

impl Client {
    pub fn new(endpoint: Endpoint) -> Self {
        Self { endpoint }
    }

    pub async fn health(&self) -> Result<wire::Health> {
        self.call(Method::GET, "/healthz", None::<&()>).await
    }

    pub async fn import(&self, template: &str, path: &str) -> Result<wire::ImportAccepted> {
        let req = wire::ImportRequest { source: wire::ImportSource::Path { path: path.to_owned() } };
        self.call(Method::POST, &format!("/v1/templates/{}/imports", seg(template)), Some(&req)).await
    }

    pub async fn import_job(&self, job_id: Uuid) -> Result<wire::ImportJob> {
        self.call(Method::GET, &format!("/v1/imports/{job_id}"), None::<&()>).await
    }

    /// Import jobs, oldest first: all of them, or those of templates named `template`.
    pub async fn import_jobs(&self, template: Option<&str>) -> Result<Vec<wire::ImportJobSummary>> {
        let path = match template {
            Some(t) => format!("/v1/templates/{}/imports", seg(t)),
            None => "/v1/imports".into(),
        };
        self.call(Method::GET, &path, None::<&()>).await
    }

    pub async fn templates(&self, name: Option<&str>) -> Result<Vec<wire::Template>> {
        let path = match name {
            Some(n) => format!("/v1/templates/{}", seg(n)),
            None => "/v1/templates".into(),
        };
        self.call(Method::GET, &path, None::<&()>).await
    }

    pub async fn create(&self, req: &wire::CreateInstanceRequest) -> Result<wire::Instance> {
        self.call(Method::POST, "/v1/instances", Some(req)).await
    }

    pub async fn instances(&self) -> Result<Vec<wire::Instance>> {
        self.call(Method::GET, "/v1/instances", None::<&()>).await
    }

    pub async fn instance(&self, name: &str) -> Result<wire::Instance> {
        self.call(Method::GET, &format!("/v1/instances/{}", seg(name)), None::<&()>).await
    }

    pub async fn refresh(&self, name: &str, mode: wire::RefreshMode) -> Result<wire::Instance> {
        let req = wire::RefreshRequest { mode };
        self.call(Method::POST, &format!("/v1/instances/{}/refresh", seg(name)), Some(&req)).await
    }

    /// Stop the instance's server cleanly and start it again with the daemon's current settings.
    pub async fn restart(&self, name: &str) -> Result<wire::Instance> {
        self.call(Method::POST, &format!("/v1/instances/{}/restart", seg(name)), None::<&()>).await
    }

    pub async fn extend(&self, name: &str, ttl_secs: u64) -> Result<wire::Instance> {
        let req = wire::ExtendRequest { ttl_secs };
        self.call(Method::POST, &format!("/v1/instances/{}/extend", seg(name)), Some(&req)).await
    }

    /// Replace the instance's own resource limits; the daemon applies them to its running server.
    pub async fn set_resources(&self, name: &str, req: &wire::SetResourcesRequest) -> Result<wire::Instance> {
        self.call(Method::PUT, &format!("/v1/instances/{}/resources", seg(name)), Some(req)).await
    }

    pub async fn destroy(&self, name: &str) -> Result<()> {
        self.request(Method::DELETE, &format!("/v1/instances/{}", seg(name)), None).await.map(drop)
    }

    async fn call<B: Serialize + ?Sized, T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<&B>,
    ) -> Result<T> {
        let body = body
            .map(|b| serde_json::to_vec(b).map_err(|e| ClientError::Transport(format!("encoding request: {e}"))))
            .transpose()?;
        let bytes = self.request(method, path, body).await?;
        serde_json::from_slice(&bytes)
            .map_err(|e| ClientError::Decode(format!("{e}: {}", String::from_utf8_lossy(&bytes))))
    }

    /// One request on a fresh connection; the body of a 2xx response, or the API error.
    pub async fn request(&self, method: Method, path: &str, body: Option<Vec<u8>>) -> Result<Bytes> {
        let (mut sender, host) = match &self.endpoint {
            Endpoint::Unix(socket) => {
                let stream = tokio::net::UnixStream::connect(socket).await.map_err(|e| ClientError::Connect {
                    endpoint: socket.display().to_string(),
                    message: e.to_string(),
                })?;
                (handshake(stream).await?, "localhost".to_owned())
            }
            Endpoint::Tcp { authority, .. } => {
                let stream = tokio::net::TcpStream::connect(authority.as_str())
                    .await
                    .map_err(|e| ClientError::Connect { endpoint: authority.clone(), message: e.to_string() })?;
                (handshake(stream).await?, authority.clone())
            }
        };
        let mut req = Request::builder().method(method).uri(path).header(HOST, host);
        if let Endpoint::Tcp { token: Some(token), .. } = &self.endpoint {
            req = req.header(AUTHORIZATION, format!("Bearer {token}"));
        }
        if body.is_some() {
            req = req.header(CONTENT_TYPE, "application/json");
        }
        let req = req
            .body(Full::new(Bytes::from(body.unwrap_or_default())))
            .map_err(|e| ClientError::Transport(e.to_string()))?;
        let resp = sender.send_request(req).await.map_err(|e| ClientError::Transport(e.to_string()))?;
        let status = resp.status();
        let bytes = resp.into_body().collect().await.map_err(|e| ClientError::Transport(e.to_string()))?.to_bytes();
        if status.is_success() {
            return Ok(bytes);
        }
        let error = serde_json::from_slice::<wire::ApiError>(&bytes).unwrap_or_else(|_| wire::ApiError {
            code: status_code_name(status),
            message: String::from_utf8_lossy(&bytes).trim().to_owned(),
        });
        Err(ClientError::Api { status: status.as_u16(), error })
    }
}

async fn handshake<S>(stream: S) -> Result<hyper::client::conn::http1::SendRequest<Full<Bytes>>>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|e| ClientError::Transport(e.to_string()))?;
    tokio::spawn(async move {
        let _ = conn.await;
    });
    Ok(sender)
}

fn status_code_name(status: StatusCode) -> String {
    status.canonical_reason().unwrap_or("error").to_lowercase().replace(' ', "_")
}

/// A path segment. Names are validated by the daemon; anything that isn't a plain name
/// character is percent-encoded so it can't change the route.
fn seg(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_and_segments() {
        assert!(matches!(
            Endpoint::from_url("http://127.0.0.1:7432/", None),
            Ok(Endpoint::Tcp { authority, .. }) if authority == "127.0.0.1:7432"
        ));
        for bad in ["https://h:1", "h:1", "http://", "http://h:1/v1"] {
            assert!(Endpoint::from_url(bad, None).is_err(), "{bad}");
        }
        assert_eq!(seg("ok-name_1"), "ok-name_1");
        assert_eq!(seg("../x?y"), "..%2Fx%3Fy");
    }
}
