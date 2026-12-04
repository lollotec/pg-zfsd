//! Helpers for the root + real-PostgreSQL end-to-end tests (`--features e2e`).
//!
//! These tests never skip silently: without root or the binaries they fail.

#![allow(dead_code)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use pgzfsd::pg::binaries::PgBinaries;
use pgzfsd::pg::cluster::{Cluster, ClusterLayout, InitdbOptions, StopMode};
use pgzfsd::pg::runas::OsUser;
use pgzfsd::pg::settings;

pub const PG_MAJOR: u32 = 16;
pub const TIMEOUT: Duration = Duration::from_secs(60);

pub fn pg_bin_dir() -> PathBuf {
    let dir = std::env::var_os("PGZFSD_TEST_PG_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("/usr/lib/postgresql/{PG_MAJOR}/bin")));
    assert!(dir.join("postgres").exists(), "PostgreSQL binaries not found in {}", dir.display());
    dir
}

pub fn require_root() {
    assert!(nix::unistd::geteuid().is_root(), "e2e tests must run as root");
}

pub fn bins() -> PgBinaries {
    PgBinaries::new(pg_bin_dir(), PG_MAJOR)
}

pub fn pg_user() -> OsUser {
    OsUser::lookup("postgres").expect("an OS user named postgres")
}

/// A short temp dir under /tmp (socket paths are length-limited), traversable by `postgres`.
pub fn temp_root() -> tempfile::TempDir {
    let dir = tempfile::Builder::new().prefix("pgz").tempdir_in("/tmp").unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    for anc in dir.path().ancestors() {
        let mode = std::fs::metadata(anc).unwrap().permissions().mode();
        assert!(mode & 0o001 != 0, "{} is not traversable by postgres", anc.display());
    }
    dir
}

pub fn initdb_opts() -> InitdbOptions {
    InitdbOptions { encoding: "UTF8".into(), locale: "C.UTF-8".into(), no_sync: true }
}

pub fn cluster(root: &Path) -> Cluster {
    Cluster::new(bins(), pg_user(), ClusterLayout::new(root))
}

pub fn prepare(c: &Cluster) {
    c.prepare(
        &settings::render_hba("app", "app", &["127.0.0.1/32".into()]),
        &settings::render_ident("postgres"),
    )
    .unwrap();
}

/// Socket-only settings, so parallel tests never contend for TCP ports.
pub fn socket_only(c: &Cluster, port: u16) -> std::collections::BTreeMap<String, String> {
    let profile = [("fsync", "off"), ("shared_buffers", "16MB"), ("max_connections", "20")]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
    settings::instance_settings(port, &c.layout.run_dir(), &c.layout.conf_dir(), "", &profile)
}

/// Stops the cluster synchronously on drop, so a failed assertion never leaks a postmaster.
pub struct StopOnDrop(pub Cluster);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        if matches!(self.0.running_pid(), Ok(Some(_))) {
            let _ = std::process::Command::new(self.0.bins.tool("pg_ctl"))
                .args(["stop", "-m", "immediate", "-w", "-D"])
                .arg(self.0.layout.pgdata())
                .current_dir(&self.0.layout.root)
                .env_clear()
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .uid(self.0.user.uid)
                .gid(self.0.user.gid)
                .status();
        }
    }
}

use std::os::unix::process::CommandExt as _;

pub async fn stop(c: &Cluster) {
    c.stop(StopMode::Fast, TIMEOUT).await.unwrap();
    assert_eq!(c.running_pid().unwrap(), None);
}

/// SIGKILL-free cleanup for a failed test: `pg_ctl stop -m immediate` every data directory found
/// (at any depth) under `root`.
pub fn stop_all_under(root: &Path) {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() && !p.is_symlink() {
                if p.join("postmaster.pid").exists() {
                    out.push(p.clone());
                }
                walk(&p, out);
            }
        }
    }
    let mut dirs = Vec::new();
    walk(root, &mut dirs);
    let user = pg_user();
    for d in dirs {
        let _ = std::process::Command::new(pg_bin_dir().join("pg_ctl"))
            .args(["stop", "-m", "immediate", "-w", "-D"])
            .arg(&d)
            .current_dir("/")
            .env_clear()
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .uid(user.uid)
            .gid(user.gid)
            .status();
    }
}

/// FakeZfs whose `destroy_recursive` can be made to fail, to exercise cleanup-failure paths.
#[derive(Debug, Clone)]
pub struct FlakyZfs {
    pub inner: pgzfsd::zfs::fake::FakeZfs,
    pub fail_destroy: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl FlakyZfs {
    pub fn new(inner: pgzfsd::zfs::fake::FakeZfs) -> Self {
        Self { inner, fail_destroy: Default::default() }
    }

    pub fn set_fail_destroy(&self, fail: bool) {
        self.fail_destroy.store(fail, std::sync::atomic::Ordering::SeqCst);
    }
}

impl std::ops::Deref for FlakyZfs {
    type Target = pgzfsd::zfs::fake::FakeZfs;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl pgzfsd::zfs::Zfs for FlakyZfs {
    async fn create(&self, d: &str, p: &std::collections::BTreeMap<String, String>) -> pgzfsd::Result<()> {
        self.inner.create(d, p).await
    }
    async fn snapshot(&self, s: &str) -> pgzfsd::Result<()> {
        self.inner.snapshot(s).await
    }
    async fn clone_snapshot(&self, s: &str, t: &str, p: &std::collections::BTreeMap<String, String>) -> pgzfsd::Result<()> {
        self.inner.clone_snapshot(s, t, p).await
    }
    async fn destroy_recursive(&self, d: &str) -> pgzfsd::Result<()> {
        if self.fail_destroy.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(pgzfsd::Error::Zfs(format!("cannot destroy '{d}': injected failure")));
        }
        self.inner.destroy_recursive(d).await
    }
    async fn set(&self, d: &str, p: &str, v: &str) -> pgzfsd::Result<()> {
        self.inner.set(d, p, v).await
    }
    async fn mount(&self, d: &str) -> pgzfsd::Result<()> {
        self.inner.mount(d).await
    }
    async fn list(&self, r: &str) -> pgzfsd::Result<Vec<pgzfsd::zfs::DatasetInfo>> {
        self.inner.list(r).await
    }
    async fn clones_of(&self, s: &str) -> pgzfsd::Result<Vec<String>> {
        self.inner.clones_of(s).await
    }
    async fn mountpoint(&self, d: &str) -> pgzfsd::Result<PathBuf> {
        self.inner.mountpoint(d).await
    }
}
