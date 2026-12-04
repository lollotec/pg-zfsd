//! Process inspection via `/proc` (Linux).

use std::path::{Path, PathBuf};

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

/// A live process whose working directory is at or below some path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessInfo {
    pub pid: u32,
    pub cwd: PathBuf,
    /// The executable, if readable (needs root for other users' processes).
    pub exe: Option<PathBuf>,
    /// Real uid.
    pub uid: Option<u32>,
}

/// Real uid of `pid`, from `/proc/<pid>/status`.
pub fn process_uid(pid: u32) -> Option<u32> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    status.lines().find_map(|l| l.strip_prefix("Uid:"))?.split_whitespace().next()?.parse().ok()
}

/// Live processes whose cwd is `dir` or inside it. Processes we may not inspect are skipped, so
/// this is complete only when running as root.
pub fn processes_with_cwd_in(dir: &Path) -> Vec<ProcessInfo> {
    let Ok(dir) = dir.canonicalize() else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse::<u32>().ok())
        .filter_map(|pid| {
            let cwd = std::fs::read_link(format!("/proc/{pid}/cwd")).ok()?;
            if !cwd.starts_with(&dir) || !process_alive(pid) {
                return None;
            }
            let exe = std::fs::read_link(format!("/proc/{pid}/exe")).ok();
            Some(ProcessInfo { pid, cwd, exe, uid: process_uid(pid) })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_alive_detects_self_and_missing() {
        assert!(process_alive(std::process::id()));
        assert!(!process_alive(999_999_999));
    }

    #[test]
    fn finds_a_child_by_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let mut child = std::process::Command::new("sleep").arg("30").current_dir(dir.path()).spawn().unwrap();
        let found = processes_with_cwd_in(dir.path());
        child.kill().unwrap();
        child.wait().unwrap();
        let me = found.iter().find(|p| p.pid == child.id()).unwrap_or_else(|| panic!("{found:?}"));
        assert_eq!(me.uid, Some(nix::unistd::getuid().as_raw()));
        assert!(processes_with_cwd_in(dir.path()).is_empty());
    }
}
