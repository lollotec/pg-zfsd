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
use pgzfsd::zfs::{AnyZfs, DatasetInfo, Zfs};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub mod env;
pub mod pool;

pub const TIMEOUT: Duration = Duration::from_secs(60);

/// The PostgreSQL major version under test: `PGZFSD_TEST_PG_MAJOR`, default 18 (the oldest
/// supported).
pub fn pg_major() -> u32 {
    match std::env::var("PGZFSD_TEST_PG_MAJOR") {
        Ok(v) => v.parse().unwrap_or_else(|_| panic!("PGZFSD_TEST_PG_MAJOR={v:?} is not a number")),
        Err(_) => 18,
    }
}

/// `PGZFSD_TEST_PG_BIN`, default `/usr/lib/postgresql/<pg_major>/bin`.
pub fn pg_bin_dir() -> PathBuf {
    let dir = std::env::var_os("PGZFSD_TEST_PG_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("/usr/lib/postgresql/{}/bin", pg_major())));
    assert!(dir.join("postgres").exists(), "PostgreSQL binaries not found in {}", dir.display());
    dir
}

pub fn require_root() {
    assert!(nix::unistd::geteuid().is_root(), "e2e tests must run as root");
}

pub fn bins() -> PgBinaries {
    PgBinaries::new(pg_bin_dir(), pg_major())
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
    c.prepare(&settings::render_hba("app", "app", &["127.0.0.1/32".into()]), &settings::render_ident("postgres"))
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

/// Faults [`FlakyZfs`] injects. Shared across daemon restarts.
#[derive(Debug, Default)]
pub struct Faults {
    pub fail_destroy: AtomicBool,
    pub fail_clone: AtomicBool,
    pub fail_mount: AtomicBool,
    /// After a successful clone, signal `clone_paused` and never return: the operation hangs
    /// there until its task is aborted, like a daemon killed at that point.
    pub pause_after_clone: AtomicBool,
    pub clone_paused: tokio::sync::Notify,
    /// Before a destroy, signal `destroy_paused` and never return, like `pause_after_clone`.
    pub pause_before_destroy: AtomicBool,
    pub destroy_paused: tokio::sync::Notify,
    /// Datasets `list` reports as not mounted, until a (non-failing) `mount`.
    pub unmounted: std::sync::Mutex<BTreeSet<String>>,
    /// Datasets created or cloned while set are added to `unmounted` (as `zfs create` and
    /// `zfs clone` do when mounting fails: they still exit 0).
    pub unmount_new: AtomicBool,
    /// Calls to `list` so far.
    pub list_calls: std::sync::atomic::AtomicUsize,
    /// When nonzero, the `list` call that makes `list_calls` reach this number signals
    /// `list_paused` and never returns, like `pause_after_clone`.
    pub pause_at_list_call: std::sync::atomic::AtomicUsize,
    pub list_paused: tokio::sync::Notify,
}

impl Faults {
    pub fn set(flag: &AtomicBool, on: bool) {
        flag.store(on, Ordering::SeqCst);
    }
    /// Pause the `n`th `list` call from now (1 = the next one).
    pub fn pause_list_call(&self, n: usize) {
        let at = self.list_calls.load(Ordering::SeqCst) + n;
        self.pause_at_list_call.store(at, Ordering::SeqCst);
    }
    pub fn unmount(&self, dataset: &str) {
        self.unmounted.lock().unwrap().insert(dataset.to_owned());
    }
}

/// A backend (FakeZfs or, on a real pool, CliZfs) with injectable faults, to exercise failure,
/// crash and recovery paths.
#[derive(Debug, Clone)]
pub struct FlakyZfs {
    pub inner: AnyZfs,
    pub faults: Arc<Faults>,
}

impl FlakyZfs {
    pub fn with_faults(inner: AnyZfs, faults: Arc<Faults>) -> Self {
        Self { inner, faults }
    }

    pub fn set_fail_destroy(&self, fail: bool) {
        Faults::set(&self.faults.fail_destroy, fail);
    }

    /// A property's value: locally set (FakeZfs) or effective (`zfs get`).
    pub async fn prop(&self, dataset: &str, key: &str) -> Option<String> {
        match &self.inner {
            AnyZfs::Fake(z) => z.prop(dataset, key).await,
            AnyZfs::Cli(z) => z.get(dataset, key).await.ok(),
        }
    }

    fn created(&self, dataset: &str) {
        if self.faults.unmount_new.load(Ordering::SeqCst) {
            self.faults.unmount(dataset);
        }
    }
}

impl Zfs for FlakyZfs {
    async fn create(&self, d: &str, p: &BTreeMap<String, String>) -> pgzfsd::Result<()> {
        self.inner.create(d, p).await?;
        self.created(d);
        Ok(())
    }
    async fn snapshot(&self, s: &str) -> pgzfsd::Result<()> {
        self.inner.snapshot(s).await
    }
    async fn clone_snapshot(&self, s: &str, t: &str, p: &BTreeMap<String, String>) -> pgzfsd::Result<()> {
        if self.faults.fail_clone.load(Ordering::SeqCst) {
            return Err(pgzfsd::Error::Zfs(format!("cannot create '{t}': injected failure")));
        }
        self.inner.clone_snapshot(s, t, p).await?;
        self.created(t);
        if self.faults.pause_after_clone.load(Ordering::SeqCst) {
            self.faults.clone_paused.notify_one();
            std::future::pending::<()>().await;
        }
        Ok(())
    }
    async fn destroy_recursive(&self, d: &str) -> pgzfsd::Result<()> {
        if self.faults.fail_destroy.load(Ordering::SeqCst) {
            return Err(pgzfsd::Error::Zfs(format!("cannot destroy '{d}': injected failure")));
        }
        if self.faults.pause_before_destroy.load(Ordering::SeqCst) {
            self.faults.destroy_paused.notify_one();
            std::future::pending::<()>().await;
        }
        self.inner.destroy_recursive(d).await
    }
    async fn set(&self, d: &str, p: &str, v: &str) -> pgzfsd::Result<()> {
        self.inner.set(d, p, v).await
    }
    async fn mount(&self, d: &str) -> pgzfsd::Result<()> {
        if self.faults.fail_mount.load(Ordering::SeqCst) {
            return Err(pgzfsd::Error::Zfs(format!("cannot mount '{d}': injected failure")));
        }
        self.faults.unmounted.lock().unwrap().remove(d);
        self.inner.mount(d).await
    }
    async fn list(&self, r: &str) -> pgzfsd::Result<Vec<DatasetInfo>> {
        let call = self.faults.list_calls.fetch_add(1, Ordering::SeqCst) + 1;
        if self.faults.pause_at_list_call.load(Ordering::SeqCst) == call {
            self.faults.pause_at_list_call.store(0, Ordering::SeqCst);
            self.faults.list_paused.notify_one();
            std::future::pending::<()>().await;
        }
        let unmounted = self.faults.unmounted.lock().unwrap().clone();
        let mut list = self.inner.list(r).await?;
        for d in &mut list {
            if unmounted.contains(&d.name) {
                d.mounted = false;
            }
        }
        Ok(list)
    }
    async fn clones_of(&self, s: &str) -> pgzfsd::Result<Vec<String>> {
        self.inner.clones_of(s).await
    }
    async fn mountpoint(&self, d: &str) -> pgzfsd::Result<PathBuf> {
        self.inner.mountpoint(d).await
    }
}
