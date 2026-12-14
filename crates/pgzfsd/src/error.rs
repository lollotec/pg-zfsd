use std::path::PathBuf;

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid name {0:?}: must match ^[a-z][a-z0-9_-]{{0,39}}$")]
    InvalidName(String),
    #[error("import path {0:?} is outside the configured import_dir")]
    ImportPathOutsideRoot(PathBuf),
    #[error("dump rejected: {0}")]
    DumpRejected(String),
    #[error("no ready template named {0:?}")]
    NoTemplate(String),
    #[error("instance {0:?} not found")]
    InstanceNotFound(String),
    #[error("instance {0:?} already exists")]
    InstanceExists(String),
    /// A dataset already sits where a new instance's would go, and it is not a leftover pgzfsd
    /// may remove: it carries no `pgzfsd` instance tags.
    #[error("dataset {0} already exists and is not managed by pgzfsd")]
    DatasetExists(String),
    #[error("no free port in the configured range")]
    PortsExhausted,
    #[error("instance limit reached ({0})")]
    InstanceLimit(usize),
    /// Resource limits asked for an instance that can't be applied: malformed, above the
    /// daemon's ceiling, unsuited to the instance's Postgres settings, or not enforced at all.
    #[error("invalid resource limits: {0}")]
    InvalidResources(String),
    #[error("invalid state: {0}")]
    InvalidState(String),
    #[error("template requires PostgreSQL {template}, but binaries serve {binaries}")]
    PgMajorMismatch { template: u32, binaries: u32 },
    /// The dataset or snapshot does not exist. Typed so callers can treat it as "already gone"
    /// without matching on message text, which differs between backends.
    #[error("zfs: {0} does not exist")]
    DatasetNotFound(String),
    #[error("zfs: {0}")]
    Zfs(String),
    #[error("postgres: {0}")]
    Postgres(String),
    #[error("config: {0}")]
    Config(String),
    /// A `systemctl` or `systemd-run` call failed (`[resources] enforcement = "systemd"`).
    #[error("systemd: {0}")]
    Systemd(String),
    #[error("another pgzfsd holds {0} (one daemon per state_dir)")]
    AlreadyRunning(PathBuf),
    #[error("state database: {0}")]
    State(String),
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

impl From<tokio_postgres::Error> for Error {
    fn from(e: tokio_postgres::Error) -> Self {
        match e.as_db_error() {
            Some(db) => Error::Postgres(format!("{}: {}", db.code().code(), db.message())),
            None => {
                let mut msg = e.to_string();
                let mut src = std::error::Error::source(&e);
                while let Some(s) = src {
                    msg.push_str(": ");
                    msg.push_str(&s.to_string());
                    src = s.source();
                }
                Error::Postgres(msg)
            }
        }
    }
}
