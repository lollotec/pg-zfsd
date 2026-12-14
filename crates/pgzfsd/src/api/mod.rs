//! HTTP API (DESIGN.md §6): JSON over the Unix socket and, optionally, a TCP listener that
//! requires a bearer token ([`auth`]).
//!
//! ```text
//! POST   /v1/templates/{name}/imports   GET /v1/templates/{name}/imports
//! GET    /v1/imports[/{job_id}]         GET /v1/templates[/{name}]
//! POST   /v1/instances                  GET /v1/instances[/{name}]
//! POST   /v1/instances/{name}/refresh   POST /v1/instances/{name}/extend
//! POST   /v1/instances/{name}/restart   DELETE /v1/instances/{name}
//! GET    /healthz
//! ```
//!
//! Operations are not cancel-safe (an interrupted one is what startup reconciliation is for), so
//! handlers never run them inline: each runs in its own task, tracked so shutdown can wait for
//! it, and a client that disconnects mid-request does not abort it. Imports run in the
//! background and are not waited for; one cut off by shutdown is marked failed at the next
//! start. Request and response bodies are never logged: they carry passwords.

pub mod auth;
mod handlers;

use std::future::Future;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use axum::extract::{DefaultBodyLimit, Request};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use pgzfs_types::ApiError;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::config::Config;
use crate::daemon::Daemon;
use crate::zfs::Zfs;
use crate::{Error, Result};

pub use auth::{token_digest_hex, Tokens};

const BODY_LIMIT: usize = 64 * 1024;

/// Shared by all handlers.
pub struct App<Z> {
    pub daemon: Arc<Daemon<Z>>,
    /// Operations started by requests; shutdown waits for them.
    ops: TaskTracker,
}

impl<Z: Zfs + 'static> App<Z> {
    /// Run an operation in its own tracked task and wait for it.
    async fn run<T, F, Fut>(&self, op: F) -> std::result::Result<T, ApiErr>
    where
        F: FnOnce(Arc<Daemon<Z>>) -> Fut,
        Fut: Future<Output = Result<T>> + Send + 'static,
        T: Send + 'static,
    {
        let task = self.ops.spawn(op(Arc::clone(&self.daemon)));
        match task.await {
            Ok(result) => result.map_err(ApiErr::from),
            Err(e) => Err(ApiErr(StatusCode::INTERNAL_SERVER_ERROR, "internal", format!("operation task failed: {e}"))),
        }
    }
}

/// The API routes, without auth.
pub fn routes<Z: Zfs + 'static>(app: Arc<App<Z>>) -> Router {
    use handlers::*;
    Router::new()
        .route("/v1/templates", get(list_templates::<Z>))
        .route("/v1/templates/{name}", get(get_templates::<Z>))
        .route("/v1/templates/{name}/imports", post(start_import::<Z>).get(get_template_imports::<Z>))
        .route("/v1/imports", get(list_imports::<Z>))
        .route("/v1/imports/{job_id}", get(get_import::<Z>))
        .route("/v1/instances", post(create_instance::<Z>).get(list_instances::<Z>))
        .route("/v1/instances/{name}", get(get_instance::<Z>).delete(destroy_instance::<Z>))
        .route("/v1/instances/{name}/refresh", post(refresh_instance::<Z>))
        .route("/v1/instances/{name}/restart", post(restart_instance::<Z>))
        .route("/v1/instances/{name}/extend", post(extend_instance::<Z>))
        .route("/v1/instances/{name}/resources", put(set_instance_resources::<Z>))
        .with_state(app)
}

/// Routes for one listener: the API (behind bearer auth if `tokens` is given), `/healthz`
/// (always open), a JSON 404, the body limit and request logging.
pub fn router<Z: Zfs + 'static>(app: Arc<App<Z>>, tokens: Option<Tokens>) -> Router {
    let api = routes(app);
    let api = match tokens {
        Some(t) => api.route_layer(middleware::from_fn_with_state(t, auth::require_token)),
        None => api,
    };
    Router::new()
        .merge(api)
        .route("/healthz", get(handlers::healthz))
        .fallback(|| async { error_response(StatusCode::NOT_FOUND, "not_found", "no such endpoint") })
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .layer(middleware::from_fn(log_request))
}

/// Logs method, path, status and duration; never headers or bodies.
async fn log_request(req: Request, next: Next) -> Response {
    let (method, path, started) = (req.method().clone(), req.uri().path().to_owned(), Instant::now());
    let resp = next.run(req).await;
    tracing::info!(%method, %path, status = resp.status().as_u16(), ms = started.elapsed().as_millis() as u64, "request");
    resp
}

/// An error response: status, stable code, message.
#[derive(Debug)]
pub(crate) struct ApiErr(pub StatusCode, pub &'static str, pub String);

pub(crate) fn error_response(status: StatusCode, code: &str, message: &str) -> (StatusCode, Json<ApiError>) {
    (status, Json(ApiError { code: code.to_owned(), message: message.to_owned() }))
}

impl IntoResponse for ApiErr {
    fn into_response(self) -> Response {
        error_response(self.0, self.1, &self.2).into_response()
    }
}

impl From<Error> for ApiErr {
    fn from(e: Error) -> Self {
        let (status, code) = status_of(&e);
        if status.is_server_error() {
            tracing::error!(error = %e, "request failed");
        }
        ApiErr(status, code, e.to_string())
    }
}

/// HTTP status and stable error code for a daemon error.
pub fn status_of(e: &Error) -> (StatusCode, &'static str) {
    use StatusCode as S;
    match e {
        Error::InvalidName(_) => (S::BAD_REQUEST, "invalid_name"),
        Error::InvalidResources(_) => (S::BAD_REQUEST, "invalid_resources"),
        Error::ImportPathOutsideRoot(_) => (S::BAD_REQUEST, "import_path_outside_root"),
        Error::DumpRejected(_) => (S::UNPROCESSABLE_ENTITY, "dump_rejected"),
        Error::NoTemplate(_) => (S::NOT_FOUND, "no_template"),
        Error::InstanceNotFound(_) => (S::NOT_FOUND, "instance_not_found"),
        Error::InstanceExists(_) => (S::CONFLICT, "instance_exists"),
        Error::DatasetExists(_) => (S::CONFLICT, "dataset_exists"),
        Error::InvalidState(_) => (S::CONFLICT, "invalid_state"),
        Error::PgMajorMismatch { .. } => (S::CONFLICT, "pg_major_mismatch"),
        Error::PortsExhausted => (S::SERVICE_UNAVAILABLE, "ports_exhausted"),
        Error::InstanceLimit(_) => (S::SERVICE_UNAVAILABLE, "instance_limit"),
        _ => (S::INTERNAL_SERVER_ERROR, "internal"),
    }
}

/// The bound listeners.
pub struct Listeners {
    pub unix: tokio::net::UnixListener,
    pub unix_path: PathBuf,
    /// One per `listen.tcp` address, in order.
    pub tcp: Vec<tokio::net::TcpListener>,
}

/// Bind the configured listeners.
pub async fn bind(cfg: &Config) -> Result<Listeners> {
    let unix = bind_unix(&cfg.listen.unix, cfg.listen.unix_group.as_deref())?;
    let mut tcp = Vec::with_capacity(cfg.listen.tcp.len());
    for &addr in &cfg.listen.tcp {
        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .map_err(|e| Error::Io(std::io::Error::new(e.kind(), format!("binding TCP listener {addr}: {e}"))))?;
        tcp.push(listener);
    }
    Ok(Listeners { unix, unix_path: cfg.listen.unix.clone(), tcp })
}

/// Create the API socket at `path` with mode 0660 and group `group` (0600 and root's group
/// without one). It is bound under a temporary name, given its owner and mode, and only then
/// renamed into place, so it is never reachable with looser permissions, and a stale socket
/// from a previous run is replaced atomically. (The state-dir lock guarantees no other daemon
/// is using it.)
pub fn bind_unix(path: &Path, group: Option<&str>) -> Result<tokio::net::UnixListener> {
    let gid = match group {
        Some(name) => Some(
            nix::unistd::Group::from_name(name)
                .map_err(|e| Error::Config(format!("looking up group {name:?}: {e}")))?
                .ok_or_else(|| Error::Config(format!("listen.unix_group {name:?} does not exist")))?
                .gid,
        ),
        None => None,
    };
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
    if !dir.exists() {
        std::fs::create_dir_all(dir)?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755))?;
    }
    let file_name = path.file_name().ok_or_else(|| Error::Config(format!("bad socket path {}", path.display())))?;
    let tmp = dir.join(format!(".{}.{}.tmp", file_name.to_string_lossy(), std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let listener = std::os::unix::net::UnixListener::bind(&tmp)?;
    let placed = (|| -> Result<()> {
        if let Some(gid) = gid {
            std::os::unix::fs::chown(&tmp, None, Some(gid.as_raw()))?;
        }
        let mode = if gid.is_some() { 0o660 } else { 0o600 };
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode))?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();
    if let Err(e) = placed {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    listener.set_nonblocking(true)?;
    Ok(tokio::net::UnixListener::from_std(listener)?)
}

/// Serve the API until `shutdown` is cancelled, then wait for in-flight requests and the
/// operations they started, and remove the socket.
pub async fn serve<Z: Zfs + 'static>(
    daemon: Arc<Daemon<Z>>,
    listeners: Listeners,
    shutdown: CancellationToken,
) -> Result<()> {
    let app = Arc::new(App { daemon: Arc::clone(&daemon), ops: TaskTracker::new() });
    let unix_router = router(Arc::clone(&app), None);
    let socket_inode = std::fs::metadata(&listeners.unix_path).map(|m| std::os::unix::fs::MetadataExt::ino(&m)).ok();

    let mut servers = tokio::task::JoinSet::new();
    tracing::info!(socket = %listeners.unix_path.display(), "API listening");
    let stop = shutdown.clone();
    servers.spawn(async move {
        axum::serve(listeners.unix, unix_router).with_graceful_shutdown(stop.cancelled_owned()).await
    });
    if !listeners.tcp.is_empty() {
        let tcp_router = router(Arc::clone(&app), Some(Tokens::from_hex(&daemon.cfg.auth.token_sha256)));
        for tcp in listeners.tcp {
            tracing::info!(addr = %tcp.local_addr()?, "API listening on TCP (bearer token required)");
            let tcp_router = tcp_router.clone();
            let stop = shutdown.clone();
            servers.spawn(
                async move { axum::serve(tcp, tcp_router).with_graceful_shutdown(stop.cancelled_owned()).await },
            );
        }
    }
    let mut result = Ok(());
    while let Some(joined) = servers.join_next().await {
        let served = joined.map_err(|e| Error::Io(std::io::Error::other(e)))?;
        if let Err(e) = served {
            tracing::error!(error = %e, "API listener failed");
            shutdown.cancel();
            result = Err(Error::Io(e));
        }
    }
    app.ops.close();
    if !app.ops.is_empty() {
        tracing::info!(operations = app.ops.len(), "waiting for in-flight operations");
    }
    app.ops.wait().await;

    // Remove the socket, unless something else has replaced it meanwhile.
    let current = std::fs::metadata(&listeners.unix_path).map(|m| std::os::unix::fs::MetadataExt::ino(&m)).ok();
    if current.is_some() && current == socket_inode {
        let _ = std::fs::remove_file(&listeners.unix_path);
    }
    result
}
