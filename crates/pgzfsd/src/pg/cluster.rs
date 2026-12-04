//! Running Postgres tools as the unprivileged OS user (DESIGN.md §1, §4). Milestone M1.
//!
//! Every child is spawned with `CommandExt::uid/gid` set to `os_user`; Postgres refuses to run
//! as root. Postmasters are started with `pg_ctl start -w` so they outlive daemon restarts.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::binaries::PgBinaries;
use crate::{Error, Result};

/// Filesystem layout inside a template or instance dataset's mountpoint.
#[derive(Debug, Clone)]
pub struct ClusterLayout {
    pub root: PathBuf,
}

impl ClusterLayout {
    pub fn new(mountpoint: impl Into<PathBuf>) -> Self {
        Self { root: mountpoint.into() }
    }
    pub fn pgdata(&self) -> PathBuf { self.root.join("pgdata") }
    pub fn run_dir(&self) -> PathBuf { self.root.join("run") }
    pub fn conf_dir(&self) -> PathBuf { self.root.join("conf") }
    pub fn log_file(&self) -> PathBuf { self.root.join("log").join("postgres.log") }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopMode {
    Fast,
    Immediate,
}

#[derive(Debug, Clone)]
pub struct Cluster {
    pub bins: PgBinaries,
    pub os_user: String,
    pub layout: ClusterLayout,
}

impl Cluster {
    /// `initdb -U postgres --auth-local=peer --auth-host=scram-sha-256`.
    pub async fn initdb(&self, _encoding: &str, _locale: &str) -> Result<()> {
        Err(Error::Unimplemented("Cluster::initdb"))
    }

    /// `pg_ctl start -w -l <log> -o "<-c settings>"`.
    pub async fn start(&self, _settings: &BTreeMap<String, String>, _timeout: Duration) -> Result<()> {
        Err(Error::Unimplemented("Cluster::start"))
    }

    /// `pg_ctl stop -m fast`, escalating to immediate and then SIGKILL after `timeout`.
    pub async fn stop(&self, _mode: StopMode, _timeout: Duration) -> Result<()> {
        Err(Error::Unimplemented("Cluster::stop"))
    }

    /// PID from `postmaster.pid` if that process is alive and its data dir matches.
    pub fn running_pid(&self) -> Result<Option<u32>> {
        Err(Error::Unimplemented("Cluster::running_pid"))
    }

    /// Remove `postmaster.pid`/`postmaster.opts` left in a cloned data directory.
    pub fn clear_stale_pid_files(&self) -> Result<()> {
        for f in ["postmaster.pid", "postmaster.opts"] {
            match std::fs::remove_file(self.layout.pgdata().join(f)) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
        }
        Ok(())
    }

    /// `pg_restore --no-owner --no-privileges --role=<app> -j N --exit-on-error`.
    pub async fn restore(&self, _dump: &Path, _database: &str, _role: &str, _jobs: u32) -> Result<()> {
        Err(Error::Unimplemented("Cluster::restore"))
    }
}
