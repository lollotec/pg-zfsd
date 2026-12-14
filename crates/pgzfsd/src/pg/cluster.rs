//! Controlling one Postgres cluster inside a template or instance dataset (DESIGN.md §1, §2, §4).
//!
//! Every tool runs as the unprivileged OS user (see [`super::runas`]). Postmasters are started
//! with `pg_ctl start -w -l <log>`: pg_ctl puts the postmaster in its own session and redirects
//! its output to the log, so it outlives daemon restarts and never holds the daemon's pipes.
//!
//! Every server process (postmaster and children) runs with its cwd in the data directory, and
//! each child calls `setsid()` itself, so process groups don't capture them. "No server
//! processes left" is therefore checked via `/proc/<pid>/cwd` (see [`crate::procfs`]).

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use nix::sys::signal::{self, Signal};
use nix::unistd::Pid;

use crate::procfs;
use crate::resources::{self, Scope};

use super::binaries::PgBinaries;
use super::runas::{self, OsUser};
use super::settings;
use crate::{Error, Result};

/// The Postgres superuser created by `initdb -U`.
pub const SUPERUSER: &str = "postgres";

/// Filesystem layout inside a template or instance dataset's mountpoint.
#[derive(Debug, Clone)]
pub struct ClusterLayout {
    pub root: PathBuf,
}

impl ClusterLayout {
    pub fn new(mountpoint: impl Into<PathBuf>) -> Self {
        Self { root: mountpoint.into() }
    }
    pub fn pgdata(&self) -> PathBuf {
        self.root.join("pgdata")
    }
    pub fn run_dir(&self) -> PathBuf {
        self.root.join("run")
    }
    pub fn conf_dir(&self) -> PathBuf {
        self.root.join("conf")
    }
    pub fn log_dir(&self) -> PathBuf {
        self.root.join("log")
    }
    pub fn log_file(&self) -> PathBuf {
        self.log_dir().join("postgres.log")
    }
    pub fn pg_ctl_log_file(&self) -> PathBuf {
        self.log_dir().join("pg_ctl.log")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopMode {
    Fast,
    Immediate,
}

impl StopMode {
    fn as_arg(self) -> &'static str {
        match self {
            StopMode::Fast => "fast",
            StopMode::Immediate => "immediate",
        }
    }
}

#[derive(Debug, Clone)]
pub struct InitdbOptions {
    pub encoding: String,
    pub locale: String,
    /// Skip fsync of the new cluster (tests). The daemon always snapshots after a clean
    /// shutdown, so this is only a durability concern for the brief window before that.
    pub no_sync: bool,
}

#[derive(Debug, Clone)]
pub struct RestoreOptions {
    pub port: u16,
    pub database: String,
    pub role: String,
    pub jobs: u32,
    /// Tolerate restore errors (DESIGN.md §4 Import); they are returned as warnings.
    pub allow_errors: bool,
    /// A `pg_restore -L` list selecting the entries to restore (see [`super::toc`]). Must be
    /// readable by the OS user.
    pub list: Option<PathBuf>,
    pub timeout: Duration,
}

#[derive(Debug, Clone)]
pub struct Cluster {
    pub bins: PgBinaries,
    pub user: OsUser,
    pub layout: ClusterLayout,
}

impl Cluster {
    pub fn new(bins: PgBinaries, user: OsUser, layout: ClusterLayout) -> Self {
        Self { bins, user, layout }
    }

    /// Create `pgdata/`, `run/`, `conf/` and `log/` owned by the OS user (mode 0700), empty
    /// `run/` of stale sockets and lock files, and (re)write the daemon-managed `pg_hba.conf` and
    /// `pg_ident.conf`. Idempotent; this is also the fix-up step for a fresh clone. Refused
    /// while a postmaster is running here, since it would delete the live socket.
    pub fn prepare(&self, hba: &str, ident: &str) -> Result<()> {
        if let Some(pid) = self.running_pid()? {
            return Err(Error::InvalidState(format!("postmaster {pid} is running; not preparing")));
        }
        let l = &self.layout;
        for dir in [l.pgdata(), l.run_dir(), l.conf_dir(), l.log_dir()] {
            std::fs::create_dir_all(&dir)?;
            self.user.chown(&dir)?;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        }
        for entry in std::fs::read_dir(l.run_dir())? {
            let path = entry?.path();
            if path.is_dir() {
                std::fs::remove_dir_all(&path)?;
            } else {
                std::fs::remove_file(&path)?;
            }
        }
        for (name, contents) in [("pg_hba.conf", hba), ("pg_ident.conf", ident)] {
            let path = l.conf_dir().join(name);
            std::fs::write(&path, contents)?;
            self.user.chown(&path)?;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    }

    /// `initdb -U postgres --auth-local=peer --auth-host=scram-sha-256` into the (empty) `pgdata`.
    pub async fn initdb(&self, opts: &InitdbOptions) -> Result<()> {
        let mut cmd = self.user.command(self.bins.tool("initdb"), &self.layout.root);
        cmd.arg("-D")
            .arg(self.layout.pgdata())
            .args(["-U", SUPERUSER, "--auth-local=peer", "--auth-host=scram-sha-256"])
            .arg(format!("--encoding={}", opts.encoding))
            .arg(format!("--locale={}", opts.locale));
        if opts.no_sync {
            cmd.arg("--no-sync");
        }
        runas::run(cmd, "initdb", Duration::from_secs(300)).await?;
        Ok(())
    }

    /// `pg_ctl start -w` with the given `-c` settings, after checking `PG_VERSION` against the
    /// binaries. On failure the error carries the tail of the server log, and any half-started
    /// server is stopped, so `Err` always means "not running".
    pub async fn start(&self, settings: &BTreeMap<String, String>, timeout: Duration) -> Result<()> {
        self.start_in(settings, timeout, None).await
    }

    /// [`Cluster::start`], optionally inside a new systemd scope (DESIGN.md §1, *Resource
    /// limits*): `pg_ctl` runs under `systemd-run --scope`, so the postmaster and every backend
    /// are born in the scope. In a scope, the postmaster also gets `oom_score_adj = -1000` and its
    /// children reset theirs to 0 (`PG_OOM_ADJUST_*`), so an OOM kill inside the scope takes a
    /// backend, after which Postgres restarts its backends in place, never the postmaster.
    pub async fn start_in(
        &self,
        settings: &BTreeMap<String, String>,
        timeout: Duration,
        scope: Option<&Scope>,
    ) -> Result<()> {
        self.bins.check_data_dir(&self.layout.pgdata())?;
        if let Some(pid) = self.running_pid()? {
            return Err(Error::InvalidState(format!(
                "postmaster already running (pid {pid}) in {}",
                self.layout.pgdata().display()
            )));
        }
        self.clear_stale_pid_files()?;

        let mut retried = false;
        loop {
            let started = self.pg_ctl_start(settings, timeout, scope).await;
            match (started, scope) {
                (Ok(()), None) => return Ok(()),
                (Ok(()), Some(_)) => {
                    self.protect_postmaster();
                    return Ok(());
                }
                // A scope of the same name can still be loaded: systemd notices that the last
                // stop emptied it asynchronously. Nothing of ours runs in it any more (the
                // caller stopped every server process here), so stop it and try once more.
                (Err(StartError::ScopeExists(msg)), Some(scope)) if !retried => {
                    tracing::warn!(unit = %scope.unit, %msg, "scope still loaded; stopping it and retrying");
                    resources::stop_unit(&scope.unit).await?;
                    retried = true;
                }
                (Err(StartError::ScopeExists(msg)), _) => return Err(Error::Systemd(msg)),
                (Err(StartError::Other(e)), _) => return Err(e),
            }
        }
    }

    async fn pg_ctl_start(
        &self,
        settings: &BTreeMap<String, String>,
        timeout: Duration,
        scope: Option<&Scope>,
    ) -> std::result::Result<(), StartError> {
        // pg_ctl's own output goes to a file, never a pipe: see module docs.
        let pg_ctl_log_path = self.layout.pg_ctl_log_file();
        let pg_ctl_log = self.open_log(&pg_ctl_log_path)?;
        let log_start = pg_ctl_log.metadata()?.len();
        let pg_ctl = self.bins.tool("pg_ctl");
        let mut cmd = match scope {
            None => self.user.command(pg_ctl, &self.layout.root),
            Some(scope) => {
                let mut cmd =
                    self.user.command_in_scope(&scope.systemd_run_args(&self.user), pg_ctl, &self.layout.root);
                cmd.env("PG_OOM_ADJUST_FILE", "/proc/self/oom_score_adj").env("PG_OOM_ADJUST_VALUE", "0");
                cmd
            }
        };
        cmd.arg("start")
            .arg("-w")
            .arg(format!("--timeout={}", timeout.as_secs().max(1)))
            .arg("-D")
            .arg(self.layout.pgdata())
            .arg("-l")
            .arg(self.layout.log_file())
            .arg("-o")
            .arg(settings::to_pg_ctl_options(settings))
            .stdout(Stdio::from(pg_ctl_log.try_clone()?))
            .stderr(Stdio::from(pg_ctl_log));

        let program = if scope.is_some() { "systemd-run" } else { "pg_ctl" };
        let failure = match tokio::time::timeout(timeout + Duration::from_secs(5), cmd.status()).await {
            Ok(Ok(status)) if status.success() => return Ok(()),
            Ok(Ok(status)) => format!("pg_ctl start failed ({status})"),
            // Nothing ran, so nothing was started.
            Ok(Err(e)) => return Err(Error::Postgres(format!("spawning {program}: {e}")).into()),
            Err(_) => format!("pg_ctl start timed out after {timeout:?}"),
        };
        // In a scope, systemd-run's own errors (the scope could not be created) land in
        // pg_ctl's log, and the server log says nothing.
        let mut failure = failure;
        if scope.is_some() {
            let output = read_from(&pg_ctl_log_path, log_start);
            let output = output.trim();
            if output.contains("already exists") && !output.contains("waiting for server") {
                return Err(StartError::ScopeExists(output.to_owned()));
            }
            if !output.is_empty() {
                failure = format!("{failure}; systemd-run/pg_ctl said: {}", runas::tail(output, 5));
            }
        }
        let tail = self.log_tail(20);
        if let Err(e) = self.stop(StopMode::Immediate, Duration::from_secs(10)).await {
            tracing::error!(pgdata = %self.layout.pgdata().display(), error = %e, "could not stop half-started server");
        }
        Err(Error::Postgres(format!("{failure}: {tail}")).into())
    }

    /// Exempt the postmaster from the OOM killer (`oom_score_adj = -1000`); needs root. Its
    /// children reset their own to 0 (`PG_OOM_ADJUST_*`), so a kill takes a backend. A failure is
    /// logged, not fatal: the instance still runs, just less well protected.
    fn protect_postmaster(&self) {
        let pid = match self.running_pid() {
            Ok(Some(pid)) => pid,
            Ok(None) => return,
            Err(e) => {
                tracing::warn!(pgdata = %self.layout.pgdata().display(), error = %e, "cannot find the postmaster");
                return;
            }
        };
        if let Err(e) = std::fs::write(format!("/proc/{pid}/oom_score_adj"), "-1000") {
            tracing::warn!(pid, error = %e, "could not exempt the postmaster from the OOM killer");
        }
    }

    /// Stop the server, starting with `mode` and escalating: fast → immediate → SIGKILL of the
    /// postmaster. Each pg_ctl attempt waits up to `timeout`. Stopping a cluster that is not
    /// running is a no-op.
    ///
    /// Returns only once no server process is left in the data directory: `pg_ctl stop -w`
    /// returns when the pid file is removed, while the postmaster may still be exiting, and after
    /// a SIGKILL its children (each in its own process group) can outlive it. Either would make
    /// the dataset busy. Stragglers get a grace period, then SIGKILL.
    pub async fn stop(&self, mode: StopMode, timeout: Duration) -> Result<()> {
        if self.running_pid()?.is_some() {
            self.stop_postmaster(mode, timeout).await?;
        }
        self.kill_stragglers(Duration::from_secs(5)).await?;
        self.clear_stale_pid_files()
    }

    /// Server processes whose cwd is in this data directory: a `postgres` executable, or one
    /// whose executable can no longer be read. An exiting process loses its `exe` link (memory is
    /// released) before it closes its files and drops its cwd, so it may still make the dataset
    /// busy. Running as root, that is the only case where `exe` is unreadable but `cwd` is not.
    pub fn server_processes(&self) -> Vec<u32> {
        procfs::processes_with_cwd_in(&self.layout.pgdata())
            .into_iter()
            .filter(|p| match &p.exe {
                // Matches `postgres` and `postgres (deleted)` (binary replaced by an upgrade).
                Some(exe) => exe.file_name().is_some_and(|n| n.to_string_lossy().split(' ').next() == Some("postgres")),
                None => true,
            })
            .map(|p| p.pid)
            .collect()
    }

    /// SIGKILL every process of the OS user whose cwd is inside this cluster's root (the
    /// dataset), and wait for them to go. For tools like `initdb` or `pg_restore` orphaned by a
    /// daemon restart: they work in the dataset root, outside `pgdata`, and would make a
    /// following destroy fail as busy. Only the OS user's processes are touched, never, say, an
    /// administrator's shell.
    pub async fn kill_tools(&self) -> Result<()> {
        let tools = || -> Vec<u32> {
            procfs::processes_with_cwd_in(&self.layout.root)
                .into_iter()
                .filter(|p| p.uid == Some(self.user.uid))
                .map(|p| p.pid)
                .collect()
        };
        let found = tools();
        if found.is_empty() {
            return Ok(());
        }
        tracing::warn!(pids = ?found, root = %self.layout.root.display(), "killing leftover processes");
        for pid in &found {
            kill(*pid)?;
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let left = tools();
            if left.is_empty() {
                return Ok(());
            }
            if Instant::now() > deadline {
                return Err(Error::Postgres(format!("processes {left:?} survived SIGKILL")));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Wait up to `grace` for server processes to exit on their own, then SIGKILL the rest and
    /// wait for them to go.
    async fn kill_stragglers(&self, grace: Duration) -> Result<()> {
        let poll = Duration::from_millis(20);
        let deadline = Instant::now() + grace;
        while !self.server_processes().is_empty() && Instant::now() < deadline {
            tokio::time::sleep(poll).await;
        }
        let stragglers = self.server_processes();
        if stragglers.is_empty() {
            return Ok(());
        }
        tracing::warn!(?stragglers, pgdata = %self.layout.pgdata().display(), "killing leftover server processes");
        for pid in &stragglers {
            kill(*pid)?;
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let left = self.server_processes();
            if left.is_empty() {
                return Ok(());
            }
            if Instant::now() > deadline {
                return Err(Error::Postgres(format!("server processes {left:?} survived SIGKILL")));
            }
            tokio::time::sleep(poll).await;
        }
    }

    async fn stop_postmaster(&self, mode: StopMode, timeout: Duration) -> Result<()> {
        let modes: &[StopMode] = match mode {
            StopMode::Fast => &[StopMode::Fast, StopMode::Immediate],
            StopMode::Immediate => &[StopMode::Immediate],
        };
        for &m in modes {
            if self.running_pid()?.is_none() {
                return self.clear_stale_pid_files();
            }
            let mut cmd = self.user.command(self.bins.tool("pg_ctl"), &self.layout.root);
            cmd.arg("stop")
                .arg("-w")
                .arg(format!("--timeout={}", timeout.as_secs().max(1)))
                .arg("-D")
                .arg(self.layout.pgdata())
                .args(["-m", m.as_arg()]);
            if let Err(e) = runas::run(cmd, "pg_ctl stop", timeout + Duration::from_secs(5)).await {
                tracing::warn!(pgdata = %self.layout.pgdata().display(), mode = m.as_arg(), error = %e, "pg_ctl stop failed");
            }
        }

        // Re-check identity immediately before killing anything. Children are left to
        // kill_stragglers, which finds them by cwd.
        if let Some(pid) = self.running_pid()? {
            tracing::warn!(pid, pgdata = %self.layout.pgdata().display(), "killing postmaster");
            kill(pid)?;
        }
        Ok(())
    }

    /// PID of the postmaster serving this data directory, if it is alive.
    ///
    /// `postmaster.pid` alone is not trusted: its data-directory line must name this `pgdata`
    /// (a clone carries the template's file), the process must exist, and its cwd (the postmaster
    /// chdirs into its data directory) must be this `pgdata` too. That guards against PID reuse.
    pub fn running_pid(&self) -> Result<Option<u32>> {
        let pgdata = self.layout.pgdata();
        let text = match std::fs::read_to_string(pgdata.join("postmaster.pid")) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let mut lines = text.lines();
        let (Some(Ok(pid)), Some(dir)) = (lines.next().map(|l| l.trim().parse::<u32>()), lines.next()) else {
            return Ok(None);
        };
        let canonical = pgdata.canonicalize()?;
        if Path::new(dir.trim()).canonicalize().ok().as_deref() != Some(canonical.as_path()) {
            return Ok(None);
        }
        match std::fs::read_link(format!("/proc/{pid}/cwd")) {
            Ok(cwd) if cwd == canonical => Ok(Some(pid)),
            Ok(_) => Ok(None),
            // Not root: we can't inspect another user's process; the pid file and liveness must do.
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                Ok(Path::new(&format!("/proc/{pid}")).exists().then_some(pid))
            }
            // Gone, or a zombie (no cwd).
            Err(_) => Ok(None),
        }
    }

    /// Remove `postmaster.pid`/`postmaster.opts`, e.g. those a clone inherits from its template.
    /// Refuses while a postmaster is running here.
    pub fn clear_stale_pid_files(&self) -> Result<()> {
        if let Some(pid) = self.running_pid()? {
            return Err(Error::InvalidState(format!("postmaster {pid} is running")));
        }
        for f in ["postmaster.pid", "postmaster.opts"] {
            match std::fs::remove_file(self.layout.pgdata().join(f)) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
        }
        Ok(())
    }

    /// Connect as the superuser over the private socket. Peer authentication maps the daemon's
    /// OS user to `postgres` through the `pgzfsd` ident map (see [`settings::render_ident`]).
    pub async fn connect(&self, port: u16, dbname: &str) -> Result<tokio_postgres::Client> {
        let (client, connection) = tokio_postgres::Config::new()
            .host_path(self.layout.run_dir())
            .port(port)
            .user(SUPERUSER)
            .dbname(dbname)
            .connect_timeout(Duration::from_secs(10))
            .connect(tokio_postgres::NoTls)
            .await?;
        tokio::spawn(async move {
            if let Err(e) = connection.await {
                tracing::debug!(error = %e, "postgres connection closed with error");
            }
        });
        Ok(client)
    }

    /// The dump's table of contents (`pg_restore --list`), read as the OS user. Fails fast on
    /// dumps that are unreadable, e.g. from a newer `pg_dump`, or not readable by that user.
    pub async fn read_toc(&self, dump: &Path) -> Result<String> {
        let mut cmd = self.user.command(self.bins.tool("pg_restore"), &self.layout.root);
        cmd.arg("--list").arg(dump);
        let out = runas::run(cmd, "pg_restore --list", Duration::from_secs(300)).await?;
        String::from_utf8(out.stdout).map_err(|_| Error::Postgres("pg_restore --list output is not UTF-8".into()))
    }

    /// Render the entries selected by `list` to SQL (`pg_restore -f - -L <list>`), without
    /// connecting to a server.
    pub async fn restore_sql(&self, dump: &Path, list: &Path) -> Result<String> {
        let mut cmd = self.user.command(self.bins.tool("pg_restore"), &self.layout.root);
        cmd.args(["--file=-", "--no-owner", "--no-privileges"]).arg("--use-list").arg(list).arg(dump);
        let out = runas::run(cmd, "pg_restore --file=-", Duration::from_secs(300)).await?;
        String::from_utf8(out.stdout).map_err(|_| Error::Postgres("pg_restore output is not UTF-8".into()))
    }

    /// The "Database cluster state" reported by `pg_controldata`, e.g. `shut down` after a clean
    /// shutdown or `in production` while running (or after a crash).
    pub async fn control_state(&self) -> Result<String> {
        let mut cmd = self.user.command(self.bins.tool("pg_controldata"), &self.layout.root);
        cmd.arg("-D").arg(self.layout.pgdata());
        let out = runas::run(cmd, "pg_controldata", Duration::from_secs(30)).await?;
        let text = String::from_utf8_lossy(&out.stdout);
        text.lines()
            .find_map(|l| l.strip_prefix("Database cluster state:"))
            .map(|v| v.trim().to_owned())
            .ok_or_else(|| Error::Postgres("pg_controldata did not report the cluster state".into()))
    }

    /// `pg_restore --no-owner --no-privileges --role=<role> -j N [--exit-on-error]` into a
    /// running cluster over its socket. Returns the error lines when `allow_errors` let a
    /// partially failed restore through.
    pub async fn restore(&self, dump: &Path, opts: &RestoreOptions) -> Result<Vec<String>> {
        let mut cmd = self.user.command(self.bins.tool("pg_restore"), &self.layout.root);
        cmd.arg("--host")
            .arg(self.layout.run_dir())
            .arg(format!("--port={}", opts.port))
            .arg(format!("--username={SUPERUSER}"))
            .arg(format!("--dbname={}", opts.database))
            .arg("--no-owner")
            .arg("--no-privileges")
            .arg(format!("--role={}", opts.role))
            .arg(format!("--jobs={}", opts.jobs.max(1)));
        if !opts.allow_errors {
            cmd.arg("--exit-on-error");
        }
        if let Some(list) = &opts.list {
            cmd.arg("--use-list").arg(list);
        }
        cmd.arg(dump);

        let out = runas::run_raw(cmd, "pg_restore", opts.timeout).await?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        if out.status.success() {
            return Ok(Vec::new());
        }
        if opts.allow_errors && stderr.contains("errors ignored on restore") {
            return Ok(stderr.lines().filter(|l| l.contains("error:")).map(str::to_owned).collect());
        }
        Err(Error::Postgres(format!("pg_restore failed ({}): {}", out.status, runas::tail(&stderr, 20))))
    }

    /// Last `n` lines of the server log, then pg_ctl's own log; for error messages.
    pub fn log_tail(&self, n: usize) -> String {
        [self.layout.log_file(), self.layout.pg_ctl_log_file()]
            .iter()
            .filter_map(|p| std::fs::read_to_string(p).ok())
            .map(|t| runas::tail(&t, n))
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join("\n--\n")
    }

    fn open_log(&self, path: &Path) -> Result<File> {
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        self.user.chown(path)?;
        Ok(file)
    }
}

/// Why one `pg_ctl start` attempt failed.
enum StartError {
    /// systemd-run found a scope of that name still loaded; systemd's message.
    ScopeExists(String),
    Other(Error),
}

impl From<Error> for StartError {
    fn from(e: Error) -> Self {
        StartError::Other(e)
    }
}

impl From<std::io::Error> for StartError {
    fn from(e: std::io::Error) -> Self {
        StartError::Other(e.into())
    }
}

/// The contents of `path` from byte `offset` on (lossy UTF-8); empty if unreadable.
fn read_from(path: &Path, offset: u64) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let mut text = Vec::new();
    let read = File::open(path).and_then(|mut f| {
        f.seek(SeekFrom::Start(offset))?;
        f.take(64 << 10).read_to_end(&mut text)
    });
    match read {
        Ok(_) => String::from_utf8_lossy(&text).into_owned(),
        Err(_) => String::new(),
    }
}

fn kill(pid: u32) -> Result<()> {
    match signal::kill(Pid::from_raw(pid as i32), Signal::SIGKILL) {
        Ok(()) | Err(nix::errno::Errno::ESRCH) => Ok(()),
        Err(e) => Err(Error::Postgres(format!("kill {pid}: {e}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cluster(root: &Path) -> Cluster {
        Cluster::new(
            PgBinaries::new("/nonexistent", 18),
            OsUser { name: "nobody".into(), uid: 0, gid: 0 },
            ClusterLayout::new(root),
        )
    }

    #[test]
    fn stale_pid_files_are_not_running() {
        let dir = tempfile::tempdir().unwrap();
        let c = cluster(dir.path());
        let pgdata = c.layout.pgdata();
        std::fs::create_dir_all(&pgdata).unwrap();

        // No pid file.
        assert_eq!(c.running_pid().unwrap(), None);

        // A clone's pid file names the template's data directory.
        std::fs::write(pgdata.join("postmaster.pid"), format!("{}\n/elsewhere/pgdata\n", std::process::id())).unwrap();
        assert_eq!(c.running_pid().unwrap(), None);

        // Right directory, but the live process (this test) has a different cwd.
        std::fs::write(pgdata.join("postmaster.pid"), format!("{}\n{}\n", std::process::id(), pgdata.display()))
            .unwrap();
        assert_eq!(c.running_pid().unwrap(), None);

        // Right directory, dead pid.
        std::fs::write(pgdata.join("postmaster.pid"), format!("999999999\n{}\n", pgdata.display())).unwrap();
        assert_eq!(c.running_pid().unwrap(), None);

        // Garbage.
        std::fs::write(pgdata.join("postmaster.pid"), "not a pid\n").unwrap();
        assert_eq!(c.running_pid().unwrap(), None);

        c.clear_stale_pid_files().unwrap();
        assert!(!pgdata.join("postmaster.pid").exists());
    }
}
