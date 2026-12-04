use std::path::PathBuf;

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid name {0:?}: must match ^[a-z][a-z0-9-]{{0,39}}$")]
    InvalidName(String),
    #[error("import path {0:?} is outside the configured import_dir")]
    ImportPathOutsideRoot(PathBuf),
    #[error("no ready template named {0:?}")]
    NoTemplate(String),
    #[error("instance {0:?} not found")]
    InstanceNotFound(String),
    #[error("instance {0:?} already exists")]
    InstanceExists(String),
    #[error("no free port in the configured range")]
    PortsExhausted,
    #[error("instance limit reached ({0})")]
    InstanceLimit(usize),
    #[error("template requires PostgreSQL {template}, but binaries serve {binaries}")]
    PgMajorMismatch { template: u32, binaries: u32 },
    #[error("zfs: {0}")]
    Zfs(String),
    #[error("postgres: {0}")]
    Postgres(String),
    #[error("config: {0}")]
    Config(String),
    #[error("not implemented yet: {0} (see docs/DESIGN.md §9)")]
    Unimplemented(&'static str),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}
