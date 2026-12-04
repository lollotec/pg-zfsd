//! Controlling one Postgres cluster inside a template or instance dataset (DESIGN.md §1, §2, §4).
//!
//! Every tool runs as the unprivileged OS user (see [`super::runas`]). Postmasters are started
//! with `pg_ctl start -w -l <log>`: pg_ctl puts the postmaster in its own session and redirects
//! its output to the log, so it outlives daemon restarts and never holds the daemon's pipes.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use nix::sys::signal::{self, Signal};
use nix::unistd::Pid;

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
    pub fn pgdata(&self) -> PathBuf { self.root.join("pgdata") }
    pub fn run_dir(&self) -> PathBuf { self.root.join("run") }
    pub fn conf_dir(&self) -> PathBuf { self.root.join("conf") }
    pub fn log_dir(&self) -> PathBuf { self.root.join("log") }
    pub fn log_file(&self) -> PathBuf { self.log_dir().join("postgres.log") }
    pub fn pg_ctl_log_file(&self) -> PathBuf { self.log_dir().join("pg_ctl.log") }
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
    /// `pg_ident.conf`. Idempotent; this is also the fix-up step for a fresh clone.
    pub fn prepare(&self, hba: &str, ident: &str) -> Result<()> {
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
    /// binaries. On failure the error carries the tail of the server log.
    pub async fn start(&self, settings: &BTreeMap<String, String>, timeout: Duration) -> Result<()> {
        self.bins.check_data_dir(&self.layout.pgdata())?;
        if let Some(pid) = self.running_pid()? {
            return Err(Error::InvalidState(format!(
                "postmaster already running (pid {pid}) in {}",
                self.layout.pgdata().display()
            )));
        }
        self.clear_stale_pid_files()?;

        // pg_ctl's own output goes to a file, never a pipe: see module docs.
        let pg_ctl_log = self.open_log(&self.layout.pg_ctl_log_file())?;
        let mut cmd = self.user.command(self.bins.tool("pg_ctl"), &self.layout.root);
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

        let status = tokio::time::timeout(timeout + Duration::from_secs(5), cmd.status())
            .await
            .map_err(|_| Error::Postgres(format!("pg_ctl start timed out after {timeout:?}")))??;
        if !status.success() {
            return Err(Error::Postgres(format!(
                "pg_ctl start failed ({status}): {}",
                self.log_tail(20)
            )));
        }
        Ok(())
    }

    /// Stop the postmaster, starting with `mode` and escalating: fast → immediate → SIGKILL of
    /// the postmaster's process group. Each pg_ctl attempt waits up to `timeout`. Stopping a
    /// cluster that is not running is a no-op.
    ///
    /// Returns only once the postmaster process has exited, not merely removed its pid file
    /// (which is all `pg_ctl stop -w` waits for), so the dataset can be destroyed right after.
    pub async fn stop(&self, mode: StopMode, timeout: Duration) -> Result<()> {
        let Some(original) = self.running_pid()? else {
            return self.clear_stale_pid_files();
        };
        self.stop_postmaster(mode, timeout).await?;
        let deadline = Instant::now() + Duration::from_secs(10);
        while process_alive(original) {
            if Instant::now() > deadline {
                return Err(Error::Postgres(format!("postmaster {original} still exiting after stop")));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok(())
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

        // Re-check identity immediately before killing anything.
        if let Some(pid) = self.running_pid()? {
            tracing::warn!(pid, pgdata = %self.layout.pgdata().display(), "killing postmaster");
            kill_postmaster(pid)?;
            let deadline = Instant::now() + Duration::from_secs(10);
            while self.running_pid()?.is_some() {
                if Instant::now() > deadline {
                    return Err(Error::Postgres(format!("postmaster {pid} survived SIGKILL")));
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        self.clear_stale_pid_files()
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

    /// `pg_restore --list`: fails fast on unreadable dumps, e.g. from a newer `pg_dump`.
    pub async fn check_dump(&self, dump: &Path) -> Result<()> {
        let mut cmd = self.user.command(self.bins.tool("pg_restore"), &self.layout.root);
        cmd.arg("--list").arg(dump);
        runas::run(cmd, "pg_restore --list", Duration::from_secs(300)).await?;
        Ok(())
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
        cmd.arg(dump);

        let out = runas::run_raw(cmd, "pg_restore", opts.timeout).await?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        if out.status.success() {
            return Ok(Vec::new());
        }
        if opts.allow_errors && stderr.contains("errors ignored on restore") {
            return Ok(stderr
                .lines()
                .filter(|l| l.contains("error:"))
                .map(str::to_owned)
                .collect());
        }
        Err(Error::Postgres(format!(
            "pg_restore failed ({}): {}",
            out.status,
            runas::tail(&stderr, 20)
        )))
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

/// Whether `pid` exists and has not yet exited. A zombie has exited (and released its files and
/// cwd) but awaits reaping by its parent, which for a detached postmaster is init.
pub fn process_alive(pid: u32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    // Format: `pid (comm) state ...`; comm may contain spaces or parentheses.
    match stat.rfind(')').and_then(|i| stat[i + 1..].split_whitespace().next()) {
        Some(state) => !matches!(state, "Z" | "X" | "x"),
        None => false,
    }
}

/// SIGKILL the postmaster and its children. pg_ctl starts the postmaster with `setsid()`, so it
/// leads its own process group; kill the whole group when that holds, else just the pid.
fn kill_postmaster(pid: u32) -> Result<()> {
    let pid = Pid::from_raw(pid as i32);
    let result = match nix::unistd::getpgid(Some(pid)) {
        Ok(pgid) if pgid == pid => signal::killpg(pgid, Signal::SIGKILL),
        _ => signal::kill(pid, Signal::SIGKILL),
    };
    match result {
        Ok(()) | Err(nix::errno::Errno::ESRCH) => Ok(()),
        Err(e) => Err(Error::Postgres(format!("kill {pid}: {e}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cluster(root: &Path) -> Cluster {
        Cluster::new(
            PgBinaries::new("/nonexistent", 16),
            OsUser { name: "nobody".into(), uid: 0, gid: 0 },
            ClusterLayout::new(root),
        )
    }

    #[test]
    fn process_alive_detects_self_and_missing() {
        assert!(process_alive(std::process::id()));
        assert!(!process_alive(999_999_999));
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
        std::fs::write(
            pgdata.join("postmaster.pid"),
            format!("{}\n{}\n", std::process::id(), pgdata.display()),
        )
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
