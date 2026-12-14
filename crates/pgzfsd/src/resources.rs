//! Per-instance resource limits through systemd scopes (DESIGN.md §1, *Resource limits*).
//!
//! With `[resources] enforcement = "systemd"`, every instance's postmaster starts inside its own
//! transient scope, `pgzfsd-instance-<name>.scope` in `pgzfsd-instances.slice`, by running
//! `pg_ctl start` under `systemd-run --scope`. systemd-run registers its own PID in the new scope
//! and then execs `pg_ctl`, so the postmaster and every backend are born inside it. The scope
//! only enforces and accounts: the daemon still holds no handle on the postmaster, and the
//! supervisor still owns restarts.
//!
//! Scopes live outside `pgzfsd.service`, so daemon restarts never touch them. They don't survive
//! a host reboot, and need not: every start creates the scope again from the current config.

use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;

use crate::pg::runas::OsUser;
use crate::{Error, Result};

/// The slice every instance scope is placed in. A dash in a slice name means nesting, so this is
/// a child of `pgzfsd.slice`.
pub const INSTANCES_SLICE: &str = "pgzfsd-instances.slice";
/// Oldest systemd supported: the unified cgroup hierarchy and the properties below.
pub const MIN_SYSTEMD: u32 = 252;
/// First systemd whose scopes honour `OOMPolicy=`. Its default (`DefaultOOMPolicy=stop`) would
/// stop the whole scope, i.e. the instance, on the first OOM kill of any backend.
const OOM_POLICY_SINCE: u32 = 253;
/// `memory_max` must leave this much room above `shared_buffers`, or the instance OOMs at once.
const MEMORY_MARGIN: u64 = 64 << 20;

/// `[resources]` in the config.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Resources {
    #[serde(default)]
    pub enforcement: Enforcement,
    /// Limits for each instance's scope.
    #[serde(default)]
    pub instance: Limits,
    /// Limits for `pgzfsd-instances.slice`, i.e. all instances together.
    #[serde(default)]
    pub all_instances: Limits,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Enforcement {
    /// No scopes and no limits.
    #[default]
    None,
    /// Postmasters run in per-instance systemd scopes.
    Systemd,
}

/// A set of cgroup limits, each optional. Values use systemd's syntax.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    /// `MemoryMax`: hard cap; the kernel OOM-kills a process inside the cgroup.
    pub memory_max: Option<String>,
    /// `MemoryHigh`: reclaim and throttle above this; nothing is killed.
    pub memory_high: Option<String>,
    /// `MemorySwapMax`. For an instance it defaults to `0`.
    pub memory_swap_max: Option<String>,
    /// `CPUQuota`, e.g. `200%` for two cores.
    pub cpu_quota: Option<String>,
    /// `CPUWeight`, 1–10000: share of CPU under contention (systemd's default is 100).
    pub cpu_weight: Option<u64>,
    /// `TasksMax`: processes (and threads), so backends plus Postgres's own workers.
    pub tasks_max: Option<u64>,
}

impl Limits {
    pub fn is_empty(&self) -> bool {
        self == &Limits::default()
    }

    /// The systemd properties these limits set, in a fixed order.
    pub fn properties(&self) -> Vec<(&'static str, String)> {
        let mut props = Vec::new();
        let strings = [
            ("MemoryMax", &self.memory_max),
            ("MemoryHigh", &self.memory_high),
            ("MemorySwapMax", &self.memory_swap_max),
            ("CPUQuota", &self.cpu_quota),
        ];
        for (key, value) in strings {
            if let Some(v) = value {
                props.push((key, v.clone()));
            }
        }
        if let Some(w) = self.cpu_weight {
            props.push(("CPUWeight", w.to_string()));
        }
        if let Some(t) = self.tasks_max {
            props.push(("TasksMax", t.to_string()));
        }
        props
    }

    fn validate(&self, table: &str) -> Result<()> {
        let bad = |key: &str, why: &str| Error::Config(format!("[resources.{table}] {key}: {why}"));
        for (key, value) in [
            ("memory_max", &self.memory_max),
            ("memory_high", &self.memory_high),
            ("memory_swap_max", &self.memory_swap_max),
        ] {
            if let Some(v) = value {
                parse_memory(v).ok_or_else(|| {
                    bad(
                        key,
                        &format!("{v:?} is not a size: bytes with an optional K, M, G or T suffix, or \"infinity\""),
                    )
                })?;
            }
        }
        if let (Some(high), Some(max)) = (&self.memory_high, &self.memory_max) {
            if parse_memory(high) > parse_memory(max) {
                return Err(bad("memory_high", "must not exceed memory_max"));
            }
        }
        if let Some(q) = &self.cpu_quota {
            if !q.strip_suffix('%').and_then(|n| n.parse::<u32>().ok()).is_some_and(|n| n > 0) {
                return Err(bad("cpu_quota", &format!("{q:?} is not a percentage of one CPU such as \"200%\"")));
            }
        }
        if let Some(w) = self.cpu_weight {
            if !(1..=10_000).contains(&w) {
                return Err(bad("cpu_weight", "must be between 1 and 10000"));
            }
        }
        if self.tasks_max == Some(0) {
            return Err(bad("tasks_max", "must be at least 1"));
        }
        Ok(())
    }
}

impl Resources {
    /// Check the limits, and check the instance limits against the Postgres settings every
    /// instance starts with, so a limit that can't work fails at `--check-config` rather than as
    /// an instance that never comes up.
    pub fn validate(&self, profile: &BTreeMap<String, String>) -> Result<()> {
        self.instance.validate("instance")?;
        self.all_instances.validate("all_instances")?;
        if self.enforcement == Enforcement::None && !(self.instance.is_empty() && self.all_instances.is_empty()) {
            return Err(Error::Config(
                "[resources] limits are set but enforcement is \"none\": set enforcement = \"systemd\" \
                 (limits are never silently ignored)"
                    .into(),
            ));
        }
        if let Some(tasks_max) = self.instance.tasks_max {
            let needed = postgres_processes(profile);
            if tasks_max <= needed {
                return Err(Error::Config(format!(
                    "[resources.instance] tasks_max = {tasks_max} is too low for [instance_profile]: Postgres may \
                     run up to {needed} processes (max_connections + autovacuum_worker_slots + max_worker_processes \
                     + max_wal_senders + io_workers + 10 auxiliary)"
                )));
            }
        }
        if let (Some(max), Some(shared)) =
            (self.instance.memory_max.as_deref().and_then(parse_memory), profile.get("shared_buffers"))
        {
            if let Some(shared) = parse_pg_memory(shared) {
                if max < shared.saturating_add(MEMORY_MARGIN) {
                    return Err(Error::Config(format!(
                        "[resources.instance] memory_max must exceed shared_buffers ({}) by at least 64M",
                        profile["shared_buffers"]
                    )));
                }
            }
        }
        Ok(())
    }

    /// The properties of an instance's scope: the configured limits, swap off unless configured,
    /// and the OOM and kill settings (see [`Scope`]).
    pub fn instance_scope(&self, name: &str, systemd: &SystemdHost, stop_timeout_secs: u64) -> Scope {
        let mut properties: Vec<(String, String)> =
            self.instance.properties().into_iter().map(|(k, v)| (k.to_owned(), v)).collect();
        if self.instance.memory_swap_max.is_none() {
            properties.push(("MemorySwapMax".into(), "0".into()));
        }
        if systemd.version >= OOM_POLICY_SINCE {
            properties.push(("OOMPolicy".into(), "continue".into()));
        }
        // On host shutdown: SIGINT is a fast shutdown for the postmaster and a query cancel for
        // backends. The daemon's own stops keep using pg_ctl.
        properties.push(("KillSignal".into(), "SIGINT".into()));
        properties.push(("TimeoutStopSec".into(), format!("{}s", stop_timeout_secs.max(1))));
        Scope {
            unit: instance_scope_unit(name),
            slice: INSTANCES_SLICE.into(),
            description: format!("pg-zfsd instance {name}"),
            properties,
        }
    }
}

/// `pgzfsd-instance-<name>.scope`. Instance names (`^[a-z][a-z0-9_-]{0,39}$`) are valid unit-name
/// characters as they are.
pub fn instance_scope_unit(name: &str) -> String {
    format!("pgzfsd-instance-{name}.scope")
}

/// The most processes a server with these settings may run, by PostgreSQL 18's defaults for
/// settings not in the profile. Settings that don't parse count as their default.
fn postgres_processes(profile: &BTreeMap<String, String>) -> u64 {
    let get = |key: &str, default: u64| profile.get(key).and_then(|v| v.trim().parse().ok()).unwrap_or(default);
    get("max_connections", 100)
        + get("autovacuum_worker_slots", 16)
        + get("max_worker_processes", 8)
        + get("max_wal_senders", 10)
        + get("io_workers", 3)
        + 10
}

/// Bytes in a systemd size (`512M`, `2G`, `1073741824`; `infinity` is `u64::MAX`). Suffixes
/// are base 1024, as in systemd.
pub fn parse_memory(s: &str) -> Option<u64> {
    if s == "infinity" {
        return Some(u64::MAX);
    }
    let (digits, shift) = match s.char_indices().last()? {
        (i, 'K') => (&s[..i], 10),
        (i, 'M') => (&s[..i], 20),
        (i, 'G') => (&s[..i], 30),
        (i, 'T') => (&s[..i], 40),
        _ => (s, 0),
    };
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u64>().ok()?.checked_mul(1 << shift)
}

/// Bytes in a Postgres memory setting such as `shared_buffers` (`128MB`, `1GB`; a bare number
/// counts 8 kB blocks). `None` if it doesn't parse.
fn parse_pg_memory(s: &str) -> Option<u64> {
    let s = s.trim();
    let split = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let n: u64 = s[..split].parse().ok()?;
    let unit: u64 = match s[split..].trim() {
        "" => 8 << 10,
        "B" => 1,
        "kB" => 1 << 10,
        "MB" => 1 << 20,
        "GB" => 1 << 30,
        "TB" => 1 << 40,
        _ => return None,
    };
    n.checked_mul(unit)
}

/// The systemd that will run the scopes, checked once at startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SystemdHost {
    pub version: u32,
}

impl SystemdHost {
    /// Check that scopes can be created and limits enforced here: systemd is PID 1, the unified
    /// cgroup v2 hierarchy has the memory, cpu and pids controllers, and `systemctl` is at least
    /// [`MIN_SYSTEMD`]. Anything missing is an error, never a silent fallback to no limits.
    pub async fn detect() -> Result<Self> {
        let unavailable = |why: String| Error::Config(format!("[resources] enforcement = \"systemd\": {why}"));
        if !Path::new("/run/systemd/system").is_dir() {
            return Err(unavailable("systemd is not running as PID 1 here (no /run/systemd/system)".into()));
        }
        let controllers = std::fs::read_to_string("/sys/fs/cgroup/cgroup.controllers").map_err(|e| {
            unavailable(format!("the unified cgroup v2 hierarchy is not mounted at /sys/fs/cgroup ({e})"))
        })?;
        for needed in ["memory", "cpu", "pids"] {
            if !controllers.split_whitespace().any(|c| c == needed) {
                return Err(unavailable(format!("the cgroup v2 {needed} controller is not available")));
            }
        }
        let out = systemctl(&["--version"]).await.map_err(|e| unavailable(e.to_string()))?;
        let version = parse_systemd_version(&out)
            .ok_or_else(|| unavailable(format!("cannot read the systemd version from {:?}", first_line(&out))))?;
        if version < MIN_SYSTEMD {
            return Err(unavailable(format!("systemd {version} is too old; {MIN_SYSTEMD} or later is required")));
        }
        Ok(Self { version })
    }

    /// Apply `limits` to `pgzfsd-instances.slice` until the next boot (`set-property --runtime`).
    /// Only the limits that are set are touched, so an operator's drop-ins for the others stand.
    pub async fn apply_slice_limits(&self, limits: &Limits) -> Result<()> {
        let props = limits.properties();
        if props.is_empty() {
            return Ok(());
        }
        let mut args = vec!["set-property".to_owned(), "--runtime".into(), INSTANCES_SLICE.into()];
        args.extend(props.into_iter().map(|(k, v)| format!("{k}={v}")));
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        systemctl(&args).await.map(drop)
    }
}

/// Stop a unit (a scope left loaded from an earlier start, so its name can be used again).
/// A unit that isn't loaded counts as stopped.
pub async fn stop_unit(unit: &str) -> Result<()> {
    match systemctl(&["stop", unit]).await {
        Ok(_) => Ok(()),
        Err(e) if e.to_string().contains("not loaded") => Ok(()),
        Err(e) => Err(e),
    }
}

/// `systemctl <args>` with a clean environment; stdout on success, an error with stderr otherwise.
async fn systemctl(args: &[&str]) -> Result<String> {
    let mut cmd = tokio::process::Command::new("systemctl");
    cmd.args(args)
        .env_clear()
        .env("PATH", "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin")
        .env("LC_ALL", "C")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let what = format!("systemctl {}", args.join(" "));
    let out = crate::pg::runas::run_raw(cmd, &what, std::time::Duration::from_secs(60)).await?;
    if !out.status.success() {
        return Err(Error::Systemd(format!(
            "{what} failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn first_line(s: &str) -> &str {
    s.lines().next().unwrap_or("")
}

/// `systemd 255 (255.4-1ubuntu8)` → 255.
fn parse_systemd_version(out: &str) -> Option<u32> {
    let mut words = first_line(out).split_whitespace();
    (words.next()? == "systemd").then_some(())?;
    words.next()?.split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()
}

/// A transient scope to start a postmaster in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope {
    pub unit: String,
    pub slice: String,
    pub description: String,
    pub properties: Vec<(String, String)>,
}

impl Scope {
    /// Arguments for `systemd-run` that run the command following them in this scope, as
    /// `user`. In scope mode systemd-run switches uid and gid itself after creating the scope,
    /// then execs the command, passing its own environment through.
    pub fn systemd_run_args(&self, user: &OsUser) -> Vec<String> {
        let mut args = vec![
            "--scope".to_owned(),
            "--quiet".into(),
            // Unload the scope once empty even if it failed (say, after an OOM), so the next
            // start can use the name again.
            "--collect".into(),
            format!("--unit={}", self.unit),
            format!("--slice={}", self.slice),
            format!("--description={}", self.description),
            format!("--uid={}", user.name),
            format!("--gid={}", user.gid),
        ];
        args.extend(self.properties.iter().map(|(k, v)| format!("--property={k}={v}")));
        args.push("--".into());
        args
    }
}

/// The systemd unit whose cgroup `pid` is in, from `/proc/<pid>/cgroup` (`0::/a.slice/b.scope`
/// on cgroup v2). `None` if the process is gone or the file has no v2 line.
pub fn unit_of(pid: u32) -> Option<String> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    unit_in_cgroup_file(&text)
}

fn unit_in_cgroup_file(text: &str) -> Option<String> {
    let path = text.lines().find_map(|l| l.strip_prefix("0::"))?;
    // The innermost unit: a delegated service can have plain directories below its unit.
    path.rsplit('/')
        .find(|c| [".scope", ".service", ".slice"].iter().any(|suffix| c.ends_with(suffix)))
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits(toml_text: &str) -> Limits {
        toml::from_str(toml_text).unwrap()
    }

    fn profile(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn parses_sizes() {
        assert_eq!(parse_memory("1024"), Some(1024));
        assert_eq!(parse_memory("512M"), Some(512 << 20));
        assert_eq!(parse_memory("2G"), Some(2 << 30));
        assert_eq!(parse_memory("1T"), Some(1 << 40));
        assert_eq!(parse_memory("0"), Some(0));
        assert_eq!(parse_memory("infinity"), Some(u64::MAX));
        for bad in ["", "G", "1.5G", "1g", "-1", "1 G", "50%", "1GB"] {
            assert_eq!(parse_memory(bad), None, "{bad}");
        }
        assert_eq!(parse_pg_memory("128MB"), Some(128 << 20));
        assert_eq!(parse_pg_memory("1GB"), Some(1 << 30));
        assert_eq!(parse_pg_memory("16384"), Some(16384 * 8192));
        assert_eq!(parse_pg_memory("lots"), None);
    }

    #[test]
    fn properties_in_systemd_syntax() {
        let l = limits(
            "memory_max = \"1G\"\nmemory_high = \"768M\"\ncpu_quota = \"200%\"\ncpu_weight = 50\ntasks_max = 256\n",
        );
        let props: Vec<String> = l.properties().into_iter().map(|(k, v)| format!("{k}={v}")).collect();
        assert_eq!(props, ["MemoryMax=1G", "MemoryHigh=768M", "CPUQuota=200%", "CPUWeight=50", "TasksMax=256"]);
        assert!(Limits::default().properties().is_empty());
    }

    #[test]
    fn rejects_bad_limits() {
        for (bad, why) in [
            ("memory_max = \"1g\"", "not a size"),
            ("memory_high = \"2G\"\nmemory_max = \"1G\"", "must not exceed"),
            ("cpu_quota = \"2\"", "percentage"),
            ("cpu_quota = \"0%\"", "percentage"),
            ("cpu_weight = 0", "between 1 and 10000"),
            ("tasks_max = 0", "at least 1"),
        ] {
            let r = Resources { enforcement: Enforcement::Systemd, instance: limits(bad), ..Default::default() };
            let err = r.validate(&BTreeMap::new()).unwrap_err().to_string();
            assert!(err.contains(why), "{bad}: {err}");
        }
        assert!(toml::from_str::<Limits>("io_weight = 10").is_err(), "unknown keys are errors");
    }

    #[test]
    fn limits_need_enforcement() {
        let r = Resources { instance: limits("memory_max = \"1G\""), ..Default::default() };
        assert!(r.validate(&BTreeMap::new()).unwrap_err().to_string().contains("enforcement is \"none\""));
        let r = Resources { all_instances: limits("cpu_quota = \"400%\""), ..Default::default() };
        assert!(r.validate(&BTreeMap::new()).is_err());
        Resources::default().validate(&BTreeMap::new()).unwrap();
        Resources { enforcement: Enforcement::Systemd, ..Default::default() }.validate(&BTreeMap::new()).unwrap();
    }

    #[test]
    fn checks_limits_against_the_profile() {
        let systemd =
            |l: &str| Resources { enforcement: Enforcement::Systemd, instance: limits(l), ..Default::default() };
        let p = profile(&[("max_connections", "50"), ("shared_buffers", "256MB")]);
        // 50 + 16 + 8 + 10 + 3 + 10 = 97 processes.
        assert!(systemd("tasks_max = 97").validate(&p).unwrap_err().to_string().contains("up to 97 processes"));
        systemd("tasks_max = 98").validate(&p).unwrap();
        // Postgres defaults for settings not in the profile: 100 connections.
        assert!(systemd("tasks_max = 140").validate(&BTreeMap::new()).is_err());
        let err = systemd("memory_max = \"300M\"").validate(&p).unwrap_err().to_string();
        assert!(err.contains("exceed shared_buffers (256MB)"), "{err}");
        systemd("memory_max = \"320M\"").validate(&p).unwrap();
        systemd("memory_max = \"infinity\"").validate(&p).unwrap();
        // Unparseable shared_buffers is left to Postgres to reject.
        systemd("memory_max = \"1M\"").validate(&profile(&[("shared_buffers", "huge")])).unwrap();
    }

    #[test]
    fn instance_scope_properties() {
        let r = Resources {
            enforcement: Enforcement::Systemd,
            instance: limits("memory_max = \"1G\"\ntasks_max = 256"),
            ..Default::default()
        };
        let scope = r.instance_scope("app-x7k2qa", &SystemdHost { version: 255 }, 30);
        assert_eq!(scope.unit, "pgzfsd-instance-app-x7k2qa.scope");
        assert_eq!(scope.slice, "pgzfsd-instances.slice");
        let props: Vec<String> = scope.properties.iter().map(|(k, v)| format!("{k}={v}")).collect();
        assert_eq!(
            props,
            [
                "MemoryMax=1G",
                "TasksMax=256",
                "MemorySwapMax=0",
                "OOMPolicy=continue",
                "KillSignal=SIGINT",
                "TimeoutStopSec=30s"
            ]
        );
        // systemd 252 scopes don't take OOMPolicy; a configured swap limit replaces the default.
        let r = Resources { instance: limits("memory_swap_max = \"1G\""), ..r };
        let scope = r.instance_scope("a", &SystemdHost { version: 252 }, 30);
        assert!(scope.properties.iter().all(|(k, _)| k != "OOMPolicy"));
        assert_eq!(scope.properties.iter().filter(|(k, _)| k == "MemorySwapMax").count(), 1);
        assert!(scope.properties.contains(&("MemorySwapMax".into(), "1G".into())));
    }

    #[test]
    fn systemd_run_arguments() {
        let r = Resources { enforcement: Enforcement::Systemd, ..Default::default() };
        let scope = r.instance_scope("db", &SystemdHost { version: 255 }, 30);
        let user = OsUser { name: "postgres".into(), uid: 111, gid: 112 };
        assert_eq!(
            scope.systemd_run_args(&user),
            [
                "--scope",
                "--quiet",
                "--collect",
                "--unit=pgzfsd-instance-db.scope",
                "--slice=pgzfsd-instances.slice",
                "--description=pg-zfsd instance db",
                "--uid=postgres",
                "--gid=112",
                "--property=MemorySwapMax=0",
                "--property=OOMPolicy=continue",
                "--property=KillSignal=SIGINT",
                "--property=TimeoutStopSec=30s",
                "--",
            ]
        );
    }

    #[test]
    fn reads_versions_and_cgroups() {
        assert_eq!(parse_systemd_version("systemd 255 (255.4-1ubuntu8.18)\n+PAM +AUDIT"), Some(255));
        assert_eq!(parse_systemd_version("systemd 252 (252.33-1~deb12u1)"), Some(252));
        assert_eq!(parse_systemd_version("systemd 257~rc1 (257~rc1)"), Some(257));
        assert_eq!(parse_systemd_version("elogind 252"), None);
        assert_eq!(
            unit_in_cgroup_file("0::/pgzfsd.slice/pgzfsd-instances.slice/pgzfsd-instance-a.scope\n").as_deref(),
            Some("pgzfsd-instance-a.scope")
        );
        assert_eq!(unit_in_cgroup_file("0::/system.slice/pgzfsd.service\n").as_deref(), Some("pgzfsd.service"));
        assert_eq!(unit_in_cgroup_file("0::/system.slice/lxc.service/payload/init\n").as_deref(), Some("lxc.service"));
        assert_eq!(unit_in_cgroup_file("0::/\n"), None);
        assert_eq!(unit_in_cgroup_file("12:pids:/user.slice\n"), None);
        // The current process has some cgroup line, or none outside Linux cgroup v2; no panic.
        let _ = unit_of(std::process::id());
    }
}
