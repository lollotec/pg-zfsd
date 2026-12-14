//! Running Postgres tools as the unprivileged OS user (DESIGN.md §1).
//!
//! Postgres refuses to run as root. Every child gets the target uid/gid; when the daemon is root,
//! the standard library also clears supplementary groups (`setgroups(0)`) before `setuid`, so no
//! root group leaks into Postgres. The environment is cleared so `PG*` variables in the daemon's
//! environment can't redirect a tool.

use std::ffi::OsStr;
use std::path::Path;
use std::process::{Output, Stdio};
use std::time::Duration;

use tokio::process::Command;

use crate::{Error, Result};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OsUser {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
}

impl OsUser {
    pub fn lookup(name: &str) -> Result<Self> {
        let user = nix::unistd::User::from_name(name)
            .map_err(|e| Error::Config(format!("looking up OS user {name:?}: {e}")))?
            .ok_or_else(|| Error::Config(format!("no such OS user {name:?}")))?;
        Ok(Self { name: name.to_owned(), uid: user.uid.as_raw(), gid: user.gid.as_raw() })
    }

    /// A command that runs `program` as this user in `cwd`, with a minimal environment, null
    /// stdin, and kill-on-drop (so a timed-out tool is killed rather than leaked).
    pub fn command(&self, program: impl AsRef<OsStr>, cwd: &Path) -> Command {
        let mut cmd = Command::new(program);
        cmd.uid(self.uid)
            .gid(self.gid)
            .env_clear()
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("LC_ALL", "C")
            .env("HOME", cwd)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .kill_on_drop(true);
        cmd
    }

    /// Like [`OsUser::command`], but `program` runs in a new transient systemd scope:
    /// `systemd-run` starts as root with `scope_args` (see [`crate::resources::Scope`]), creates
    /// the scope with its own PID, switches to this user's uid and gid, and execs `program`. So
    /// `program` and everything it forks are inside the scope from the start.
    pub fn command_in_scope(&self, scope_args: &[String], program: impl AsRef<OsStr>, cwd: &Path) -> Command {
        let mut cmd = Command::new("systemd-run");
        cmd.args(scope_args)
            .arg(program)
            .env_clear()
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("LC_ALL", "C")
            .env("HOME", cwd)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .kill_on_drop(true);
        // systemd-run switches uid and gid but keeps supplementary groups: drop the daemon's
        // first, as the standard library does for `uid()`, so no root group leaks into Postgres.
        // SAFETY: setgroups is a single async-signal-safe syscall, and the closure allocates
        // nothing.
        unsafe {
            cmd.pre_exec(|| nix::unistd::setgroups(&[]).map_err(std::io::Error::from));
        }
        cmd
    }

    /// chown `path` to this user.
    pub fn chown(&self, path: &Path) -> Result<()> {
        std::os::unix::fs::chown(path, Some(self.uid), Some(self.gid))?;
        Ok(())
    }
}

/// Run `cmd` to completion, capturing output, killing it after `timeout`. Returns the output
/// whatever the exit status; see [`run`] for the checked variant.
pub async fn run_raw(mut cmd: Command, what: &str, timeout: Duration) -> Result<Output> {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let child = cmd.spawn().map_err(|e| Error::Postgres(format!("spawning {what}: {e}")))?;
    // On timeout the future (and the child it owns) is dropped; kill_on_drop kills the child.
    match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(out) => Ok(out?),
        Err(_) => Err(Error::Postgres(format!("{what} timed out after {timeout:?}"))),
    }
}

/// Like [`run_raw`], but a non-zero exit is an error carrying the tail of stderr.
pub async fn run(cmd: Command, what: &str, timeout: Duration) -> Result<Output> {
    let out = run_raw(cmd, what, timeout).await?;
    if !out.status.success() {
        return Err(Error::Postgres(format!(
            "{what} failed ({}): {}",
            out.status,
            tail(&String::from_utf8_lossy(&out.stderr), 20)
        )));
    }
    Ok(out)
}

/// Last `n` non-empty lines of `text`, joined with newlines.
pub fn tail(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tail_keeps_last_lines() {
        assert_eq!(tail("a\n\nb\nc\n", 2), "b\nc");
        assert_eq!(tail("", 3), "");
    }
}
