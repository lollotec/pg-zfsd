//! Which ZFS backend the end-to-end tests run on.
//!
//! By default, FakeZfs in the test's temp root. With `PGZFSD_TEST_ZFS_PARENT=<pool>/<dataset>`
//! set (an existing dataset on a real pool: see `scripts/zfs-integration.sh`), the real `zfs`
//! command line (CliZfs): each test then creates its own uniquely named dataset below that
//! parent, refuses to reuse one that exists, and destroys only that dataset at the end. If the
//! variable is set but the parent is unusable, tests fail rather than fall back to the fake.

use std::path::{Path, PathBuf};
use std::time::Duration;

use pgzfsd::zfs::cli::CliZfs;
use pgzfsd::zfs::fake::FakeZfs;
use pgzfsd::zfs::{AnyZfs, Zfs};

pub const PARENT_VAR: &str = "PGZFSD_TEST_ZFS_PARENT";

/// The real-ZFS parent dataset, if the tests are to run on real ZFS.
pub fn real_parent() -> Option<String> {
    std::env::var(PARENT_VAR).ok().filter(|p| !p.is_empty())
}

/// A pool root (the daemon's `pool_root`) for one test, on the selected backend.
#[derive(Debug)]
pub struct TestPool {
    /// The daemon's `pool_root`.
    pub pool_root: String,
    /// Where datasets' mountpoints live: every server of this test runs below it.
    pub data_root: PathBuf,
    kind: Kind,
}

#[derive(Debug)]
enum Kind {
    Fake { root: PathBuf },
    Real,
}

impl TestPool {
    /// A fresh pool root. `fake_root` is where a FakeZfs keeps its files (inside the test's temp
    /// dir); `fake_pool_root` the `pool_root` name used with it.
    pub async fn new(fake_root: &Path, fake_pool_root: &str) -> Self {
        let Some(parent) = real_parent() else {
            return Self {
                pool_root: fake_pool_root.to_owned(),
                data_root: fake_root.to_owned(),
                kind: Kind::Fake { root: fake_root.to_owned() },
            };
        };
        let zfs = cli();
        let parent_mp = zfs
            .mountpoint(&parent)
            .await
            .unwrap_or_else(|e| panic!("{PARENT_VAR}={parent} is not a usable dataset: {e}"));
        // Short (socket paths are length-limited) and unique.
        let pool_root = format!("{parent}/t{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        match zfs.list(&pool_root).await {
            Err(pgzfsd::Error::DatasetNotFound(_)) => {}
            other => panic!("refusing to use {pool_root}: it already exists ({other:?})"),
        }
        zfs.create(&pool_root, &Default::default()).await.unwrap();
        let data_root = zfs.mountpoint(&pool_root).await.unwrap();
        assert!(data_root.starts_with(&parent_mp), "{} is not below {}", data_root.display(), parent_mp.display());
        Self { pool_root, data_root, kind: Kind::Real }
    }

    pub fn is_real(&self) -> bool {
        matches!(self.kind, Kind::Real)
    }

    /// A backend handle (FakeZfs re-reads its state from disk, as after a daemon restart).
    pub fn zfs(&self) -> AnyZfs {
        match &self.kind {
            Kind::Fake { root } => AnyZfs::Fake(FakeZfs::open(root).unwrap()),
            Kind::Real => AnyZfs::Cli(cli()),
        }
    }

    /// The `[zfs]` table for a daemon config using this pool.
    pub fn config_table(&self) -> String {
        match &self.kind {
            Kind::Fake { root } => format!("[zfs]\nbackend = \"fake\"\nroot = \"{}\"\n", root.display()),
            Kind::Real => "[zfs]\nbackend = \"cli\"\n".into(),
        }
    }
}

impl Drop for TestPool {
    /// Real ZFS: stop any server left below the dataset, then destroy that dataset (and only
    /// it). The fake's files go with the temp dir.
    fn drop(&mut self) {
        if !self.is_real() {
            return;
        }
        super::stop_all_under(&self.data_root);
        let parent = real_parent().expect("set when created");
        assert!(self.pool_root.starts_with(&format!("{parent}/t")), "not a test dataset: {}", self.pool_root);
        for attempt in 0..10 {
            let out =
                std::process::Command::new("zfs").args(["destroy", "-r", &self.pool_root]).env("LC_ALL", "C").output();
            match out {
                Ok(o) if o.status.success() => return,
                Ok(o) if attempt == 9 => {
                    eprintln!("warning: could not destroy {}: {}", self.pool_root, String::from_utf8_lossy(&o.stderr))
                }
                Err(e) => return eprintln!("warning: could not run zfs destroy {}: {e}", self.pool_root),
                _ => std::thread::sleep(Duration::from_millis(500)),
            }
        }
    }
}

fn cli() -> CliZfs {
    CliZfs { busy_delay: Duration::from_millis(200), ..CliZfs::default() }
}
