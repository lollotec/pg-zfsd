//! The daemon's shared context: configuration, backends, state and locks. Lifecycle operations
//! are methods on [`Daemon`], implemented in [`crate::ops`].

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::Semaphore;
use uuid::Uuid;

use crate::config::Config;
use crate::locks::KeyedLocks;
use crate::pg::binaries::PgBinaries;
use crate::pg::cluster::{Cluster, ClusterLayout};
use crate::pg::runas::OsUser;
use crate::pg::settings;
use crate::resources::{Enforcement, Limits, Scope, SystemdHost};
use crate::state::{InstanceRecord, State};
use crate::zfs::Zfs;
use crate::{names, Error, Result};

pub struct Daemon<Z> {
    pub cfg: Config,
    pub zfs: Z,
    pub state: State,
    pub bins: PgBinaries,
    pub user: OsUser,
    pub(crate) instance_locks: KeyedLocks,
    /// Per template name: one import at a time per name.
    pub(crate) import_locks: KeyedLocks,
    /// Imports run one at a time overall (DESIGN.md §4).
    pub(crate) import_slots: Semaphore,
    pub(crate) provision_slots: Semaphore,
    /// One GC pass at a time.
    pub(crate) gc_lock: tokio::sync::Mutex<()>,
    /// The supervisor's in-memory restart bookkeeping, by instance name.
    pub(crate) health: std::sync::Mutex<std::collections::HashMap<String, crate::supervisor::Health>>,
    /// The supervisor's last seen OOM kill count of each instance's scope, by instance name.
    pub(crate) oom_kills: std::sync::Mutex<std::collections::HashMap<String, u64>>,
    /// The systemd running instance scopes, with `[resources] enforcement = "systemd"`.
    pub systemd: Option<SystemdHost>,
    clock: fn() -> i64,
    /// Exclusive lock on `state_dir`, held for the daemon's lifetime.
    _lock: StateDirLock,
}

/// An exclusive lock on a `state_dir`: one daemon per state. A second one would reconcile the
/// first one's in-flight work as if it had crashed: destroy clones being provisioned, kill
/// imports, redo refreshes. Take it before touching anything else (the binary takes it before
/// opening the ZFS backend). The file is close-on-exec (std's default), so detached postmasters
/// don't inherit the lock.
#[derive(Debug)]
pub struct StateDirLock {
    state_dir: PathBuf,
    _file: std::fs::File,
}

impl StateDirLock {
    /// Create `state_dir` (and the logs directory) if missing, then lock it.
    pub fn acquire(cfg: &Config) -> Result<Self> {
        use std::os::unix::fs::OpenOptionsExt;
        for dir in [cfg.state_dir.clone(), cfg.logs_dir()] {
            std::fs::create_dir_all(&dir)?;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        }
        let path = cfg.state_dir.join("pgzfsd.lock");
        let file = std::fs::OpenOptions::new().create(true).truncate(false).write(true).mode(0o600).open(&path)?;
        match file.try_lock() {
            Ok(()) => Ok(Self { state_dir: cfg.state_dir.clone(), _file: file }),
            Err(std::fs::TryLockError::WouldBlock) => Err(Error::AlreadyRunning(path)),
            Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
        }
    }
}

/// `pg_restore` reads dumps by path as the OS user, so it must be able to enter and list
/// `import_dir`. Checked at startup, not at the first failed import.
async fn check_import_dir(dir: &Path, user: &OsUser) -> Result<()> {
    let ok = user
        .command("test", Path::new("/"))
        .arg("-d")
        .arg(dir)
        .arg("-a")
        .arg("-r")
        .arg(dir)
        .arg("-a")
        .arg("-x")
        .arg(dir)
        .status()
        .await?
        .success();
    if ok {
        Ok(())
    } else {
        Err(Error::Config(format!(
            "import_dir {} must be a directory the {} user can read and enter (pg_restore reads dumps as that user)",
            dir.display(),
            user.name
        )))
    }
}

fn system_clock() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

impl<Z: Zfs> Daemon<Z> {
    /// Lock `state_dir`, open state, check the Postgres binaries, and create the base datasets
    /// if missing.
    pub async fn open(cfg: Config, zfs: Z) -> Result<Self> {
        let lock = StateDirLock::acquire(&cfg)?;
        Self::open_locked(lock, cfg, zfs).await
    }

    /// [`Daemon::open`] with the `state_dir` lock already held.
    pub async fn open_locked(lock: StateDirLock, cfg: Config, zfs: Z) -> Result<Self> {
        if lock.state_dir != cfg.state_dir {
            return Err(Error::Config(format!(
                "state_dir lock is for {}, not {}",
                lock.state_dir.display(),
                cfg.state_dir.display()
            )));
        }
        let state = State::open(&cfg.state_db())?;
        let user = OsUser::lookup(&cfg.os_user)?;
        let bins = PgBinaries::new(&cfg.pg_bin_dir, cfg.pg_major);
        bins.verify(&user).await?;
        check_import_dir(&cfg.import_dir, &user).await?;
        let systemd = match cfg.resources.enforcement {
            Enforcement::None => None,
            Enforcement::Systemd => {
                let host = SystemdHost::detect().await?;
                host.apply_slice_limits(&cfg.resources.all_instances).await?;
                tracing::info!(systemd = host.version, "instances run in systemd scopes");
                Some(host)
            }
        };
        let daemon = Self {
            instance_locks: KeyedLocks::default(),
            import_locks: KeyedLocks::default(),
            import_slots: Semaphore::new(1),
            provision_slots: Semaphore::new(cfg.max_concurrent_provisions),
            gc_lock: tokio::sync::Mutex::new(()),
            health: Default::default(),
            oom_kills: Default::default(),
            systemd,
            clock: system_clock,
            _lock: lock,
            cfg,
            zfs,
            state,
            bins,
            user,
        };
        daemon.ensure_datasets().await?;
        let instances = daemon.zfs.mountpoint(&daemon.cfg.instances_dataset()).await?;
        names::check_socket_path_fits(&instances)?;
        Ok(daemon)
    }

    /// Replace the clock (seconds since the epoch), for tests of time-based behaviour.
    pub fn with_clock(mut self, clock: fn() -> i64) -> Self {
        self.clock = clock;
        self
    }

    pub fn now(&self) -> i64 {
        (self.clock)()
    }

    async fn ensure_datasets(&self) -> Result<()> {
        let none = BTreeMap::new();
        for (dataset, props) in [
            (self.cfg.pool_root.clone(), &self.cfg.pool_root_props),
            (self.cfg.templates_dataset(), &none),
            (self.cfg.instances_dataset(), &none),
        ] {
            match self.zfs.mountpoint(&dataset).await {
                Ok(_) => {}
                Err(Error::DatasetNotFound(_)) => {
                    tracing::info!(%dataset, "creating dataset");
                    self.zfs.create(&dataset, props).await?;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    pub fn instance_dataset(&self, name: &str) -> String {
        format!("{}/{name}", self.cfg.instances_dataset())
    }

    pub fn template_dataset(&self, id: Uuid) -> String {
        format!("{}/{id}", self.cfg.templates_dataset())
    }

    pub fn cluster_at(&self, mountpoint: &Path) -> Cluster {
        Cluster::new(self.bins.clone(), self.user.clone(), ClusterLayout::new(mountpoint))
    }

    pub(crate) fn hba(&self) -> String {
        settings::render_hba(&self.cfg.app_database, &self.cfg.app_role, &self.cfg.hba_allowed_cidrs)
    }

    pub(crate) fn ident(&self) -> String {
        settings::render_ident(&self.cfg.os_user)
    }

    /// The limits `inst`'s server runs with: the defaults for its template, overlaid with its
    /// own. Empty without enforcement.
    pub fn effective_resources(&self, inst: &InstanceRecord) -> Limits {
        self.cfg.resources.effective(&inst.template_name, &inst.resources)
    }

    /// What `inst`'s server is using, if it runs in its scope.
    pub fn instance_usage(&self, inst: &InstanceRecord) -> Option<pgzfs_types::ResourceUsage> {
        self.systemd.as_ref()?;
        crate::resources::instance_usage(&inst.name)
    }

    /// The scope `inst`'s server starts in, with its effective limits, if instances run in
    /// scopes.
    pub fn instance_scope(&self, inst: &InstanceRecord) -> Option<Scope> {
        let host = self.systemd.as_ref()?;
        let effective = self.effective_resources(inst);
        Some(self.cfg.resources.instance_scope(&inst.name, &effective, host, self.cfg.pg_stop_timeout_secs))
    }

    pub(crate) fn start_timeout(&self) -> Duration {
        Duration::from_secs(self.cfg.pg_start_timeout_secs)
    }

    pub(crate) fn stop_timeout(&self) -> Duration {
        Duration::from_secs(self.cfg.pg_stop_timeout_secs)
    }

    /// `postgres://<app_role>:<password>@<advertise_host>:<port>/<app_database>`. The role and
    /// database are validated identifiers and passwords are alphanumeric, so nothing needs
    /// percent-encoding.
    pub fn database_url(&self, inst: &InstanceRecord) -> String {
        let host = &self.cfg.advertise_host;
        let host = if host.contains(':') && !host.starts_with('[') { format!("[{host}]") } else { host.clone() };
        format!("postgres://{}:{}@{host}:{}/{}", self.cfg.app_role, inst.password, inst.port, self.cfg.app_database)
    }
}
