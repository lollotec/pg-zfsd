//! The `pgzfs` command line: argument parsing and output. A library, so tests can drive the
//! real commands against a real daemon.

use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context};
use clap::{Parser, Subcommand, ValueEnum};
use pgzfs_types::{
    CreateInstanceRequest, ImportJob, ImportJobSummary, Instance, InstanceStatus, JobStatus, RefreshMode,
    ResourceLimits, ResourceUsage, SetResourcesRequest, Template,
};
use uuid::Uuid;

use crate::client::{Client, Endpoint};

#[derive(Debug, Parser)]
#[command(name = "pgzfs", version, about = "Client for the pg-zfsd daemon")]
pub struct Cli {
    /// Daemon API socket.
    #[arg(long, global = true, env = "PGZFS_SOCKET", default_value = "/run/pgzfsd/api.sock")]
    pub socket: PathBuf,
    /// Use the daemon's TCP listener instead (`http://host:port`); the bearer token is read from
    /// $PGZFS_TOKEN, never from the command line, where `ps` would show it.
    #[arg(long, global = true, env = "PGZFS_URL")]
    pub url: Option<String>,
    /// Print raw JSON responses.
    #[arg(long, global = true)]
    pub json: bool,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Import a pg_dump (custom or directory format, on the daemon host, under its import_dir)
    /// as the new latest template.
    Import {
        template: String,
        /// Path relative to (or inside) the daemon's import_dir.
        path: String,
        /// Wait for the import to finish, and fail if it does.
        #[arg(long)]
        wait: bool,
    },
    /// Show an import job and the tail of its log.
    Job { job_id: Uuid },
    /// List import jobs, oldest first, or only those of one template name.
    Jobs { template: Option<String> },
    /// List templates, or all versions of one.
    Templates { name: Option<String> },
    /// Provision an instance from the latest template.
    Create {
        #[arg(long)]
        template: Option<String>,
        #[arg(long)]
        name: Option<String>,
        /// e.g. 90s, 30m, 4h, 2d; 0 for no expiry. Default: the daemon's default_ttl_secs.
        #[arg(long, value_parser = parse_ttl)]
        ttl: Option<u64>,
        /// Print only the DATABASE_URL, for `export DATABASE_URL=$(pgzfs create --print-url)`.
        #[arg(long)]
        print_url: bool,
        #[command(flatten)]
        limits: LimitArgs,
    },
    /// List instances, or show one in detail.
    Ls { name: Option<String> },
    /// Re-clone an instance, keeping its name, port and credentials (so its URL).
    Refresh {
        name: String,
        /// latest: the newest template of its name; origin: back to the one it came from.
        #[arg(long, value_enum, default_value_t = Mode::Latest)]
        mode: Mode,
        #[arg(long)]
        print_url: bool,
    },
    /// Restart instances' servers in place, keeping their data, to apply the daemon's current
    /// instance settings. Connected clients are disconnected. Also recovers a failed instance
    /// whose data is still there.
    Restart {
        #[arg(required_unless_present = "all", conflicts_with = "all")]
        names: Vec<String>,
        /// Restart every ready instance, one at a time.
        #[arg(long)]
        all: bool,
    },
    /// Set an instance to expire TTL from now (0 = never).
    Extend {
        name: String,
        #[arg(value_parser = parse_ttl)]
        ttl: u64,
    },
    /// Show an instance's resource limits, or change its own. A change applies to its running
    /// server at once, without a restart, and stays with the instance.
    Limits {
        name: String,
        #[command(flatten)]
        set: LimitArgs,
        /// Drop one of the instance's own limits (e.g. memory_max), back to the daemon's default.
        #[arg(long, value_name = "KEY", value_parser = LIMIT_KEYS)]
        unset: Vec<String>,
        /// Drop all of the instance's own limits.
        #[arg(long, conflicts_with = "unset")]
        reset: bool,
        /// Lower memory_max even below what the instance uses now.
        #[arg(long)]
        force: bool,
    },
    /// Destroy instances.
    Rm {
        #[arg(required = true)]
        names: Vec<String>,
    },
    /// Check that the daemon is up.
    Health,
}

/// The instance's own resource limits (systemd syntax; needs the daemon's
/// `[resources] enforcement = "systemd"`).
#[derive(Debug, Clone, Default, clap::Args)]
pub struct LimitArgs {
    /// Hard memory cap, e.g. 2G (MemoryMax).
    #[arg(long, value_name = "SIZE")]
    pub memory_max: Option<String>,
    /// Throttle above this, e.g. 1536M (MemoryHigh).
    #[arg(long, value_name = "SIZE")]
    pub memory_high: Option<String>,
    /// Swap allowed, e.g. 0 (MemorySwapMax).
    #[arg(long, value_name = "SIZE")]
    pub memory_swap_max: Option<String>,
    /// CPU cap as a percentage of one CPU, e.g. 200% (CPUQuota).
    #[arg(long, value_name = "PERCENT")]
    pub cpu_quota: Option<String>,
    /// CPU share under contention, 1-10000 (CPUWeight).
    #[arg(long, value_name = "WEIGHT")]
    pub cpu_weight: Option<u64>,
    /// Most processes, e.g. 300 (TasksMax).
    #[arg(long, value_name = "N")]
    pub tasks_max: Option<u64>,
}

impl From<LimitArgs> for ResourceLimits {
    fn from(a: LimitArgs) -> Self {
        ResourceLimits {
            memory_max: a.memory_max,
            memory_high: a.memory_high,
            memory_swap_max: a.memory_swap_max,
            cpu_quota: a.cpu_quota,
            cpu_weight: a.cpu_weight,
            tasks_max: a.tasks_max,
        }
    }
}

const LIMIT_KEYS: [&str; 6] = ["memory_max", "memory_high", "memory_swap_max", "cpu_quota", "cpu_weight", "tasks_max"];

/// `limits` without `key`.
fn without(mut limits: ResourceLimits, key: &str) -> ResourceLimits {
    match key {
        "memory_max" => limits.memory_max = None,
        "memory_high" => limits.memory_high = None,
        "memory_swap_max" => limits.memory_swap_max = None,
        "cpu_quota" => limits.cpu_quota = None,
        "cpu_weight" => limits.cpu_weight = None,
        "tasks_max" => limits.tasks_max = None,
        _ => unreachable!("clap allows only LIMIT_KEYS"),
    }
    limits
}

/// `memory_max=2G tasks_max=300`, or `none`.
fn limits_text(limits: &ResourceLimits) -> String {
    let value = serde_json::to_value(limits).expect("limits serialize");
    let pairs: Vec<String> = LIMIT_KEYS
        .iter()
        .filter_map(|k| {
            value.get(*k).map(|v| match v.as_str() {
                Some(s) => format!("{k}={s}"),
                None => format!("{k}={v}"),
            })
        })
        .collect();
    if pairs.is_empty() {
        "none".into()
    } else {
        pairs.join(" ")
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Mode {
    Latest,
    Origin,
}

impl From<Mode> for RefreshMode {
    fn from(m: Mode) -> Self {
        match m {
            Mode::Latest => RefreshMode::Latest,
            Mode::Origin => RefreshMode::Origin,
        }
    }
}

/// `90`, `90s`, `30m`, `4h`, `2d` → seconds.
pub fn parse_ttl(s: &str) -> Result<u64, String> {
    let s = s.trim();
    let (digits, unit) = match s.find(|c: char| !c.is_ascii_digit()) {
        Some(i) => s.split_at(i),
        None => (s, "s"),
    };
    let n: u64 = digits.parse().map_err(|_| format!("invalid TTL {s:?}: expected e.g. 90s, 30m, 4h, 2d"))?;
    let mult = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86400,
        _ => return Err(format!("invalid TTL unit in {s:?}: use s, m, h or d")),
    };
    n.checked_mul(mult).ok_or_else(|| format!("TTL {s:?} is too large"))
}

impl Cli {
    fn client(&self) -> anyhow::Result<Client> {
        let endpoint = match &self.url {
            Some(url) => Endpoint::from_url(url, std::env::var("PGZFS_TOKEN").ok().filter(|t| !t.is_empty()))?,
            None => Endpoint::Unix(self.socket.clone()),
        };
        Ok(Client::new(endpoint))
    }
}

/// Run a parsed command, writing its output to `out`.
pub async fn run(cli: Cli, out: &mut dyn Write) -> anyhow::Result<()> {
    let client = cli.client()?;
    let json = cli.json;
    let print_json = |out: &mut dyn Write, v: &dyn erased::Json| -> anyhow::Result<()> {
        writeln!(out, "{}", v.to_json())?;
        Ok(())
    };
    match cli.command {
        Command::Health => {
            let h = client.health().await?;
            if json {
                return print_json(out, &h);
            }
            writeln!(out, "{} (pg-zfsd {})", h.status, h.version)?;
        }
        Command::Import { template, path, wait } => {
            let accepted = client.import(&template, &path).await?;
            if !wait {
                if json {
                    return print_json(out, &accepted);
                }
                writeln!(out, "import job {} started (template {})", accepted.job_id, accepted.template_id)?;
                writeln!(out, "follow it with: pgzfs job {}", accepted.job_id)?;
                return Ok(());
            }
            let job = loop {
                let job = client.import_job(accepted.job_id).await?;
                if job.status != JobStatus::Running {
                    break job;
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            };
            if json {
                print_json(out, &job)?;
            } else {
                write_job(out, &job)?;
            }
            if job.status == JobStatus::Failed {
                bail!("import failed: {}", job.error.unwrap_or_default());
            }
        }
        Command::Job { job_id } => {
            let job = client.import_job(job_id).await?;
            if json {
                return print_json(out, &job);
            }
            write_job(out, &job)?;
        }
        Command::Jobs { template } => {
            let list = client.import_jobs(template.as_deref()).await?;
            if json {
                return print_json(out, &list);
            }
            write_jobs(out, &list)?;
        }
        Command::Templates { name } => {
            let list = client.templates(name.as_deref()).await?;
            if json {
                return print_json(out, &list);
            }
            write_templates(out, &list)?;
        }
        Command::Create { template, name, ttl, print_url, limits } => {
            let req = CreateInstanceRequest { template, name, ttl_secs: ttl, resources: limits.into() };
            let inst = client.create(&req).await?;
            write_instance_result(out, &inst, json, print_url)?;
        }
        Command::Ls { name: Some(name) } => {
            let inst = client.instance(&name).await?;
            if json {
                return print_json(out, &inst);
            }
            write_instance(out, &inst)?;
        }
        Command::Ls { name: None } => {
            let list = client.instances().await?;
            if json {
                return print_json(out, &list);
            }
            write_instances(out, &list)?;
        }
        Command::Refresh { name, mode, print_url } => {
            let inst = client.refresh(&name, mode.into()).await?;
            write_instance_result(out, &inst, json, print_url)?;
        }
        Command::Restart { names, all } => {
            let names = if all {
                let list = client.instances().await?;
                list.into_iter().filter(|i| i.status == InstanceStatus::Ready).map(|i| i.name).collect()
            } else {
                names
            };
            let (mut restarted, mut failed) = (Vec::new(), Vec::new());
            for name in names {
                match client.restart(&name).await {
                    Ok(inst) => {
                        if !json {
                            writeln!(out, "restarted {name}")?;
                        }
                        restarted.push(inst);
                    }
                    // Keep going: one instance that can't start shouldn't hold back the rest.
                    Err(e) => failed.push(format!("{name}: {e}")),
                }
            }
            if json {
                print_json(out, &restarted)?;
            } else if restarted.is_empty() && failed.is_empty() {
                writeln!(out, "no ready instances")?;
            }
            if !failed.is_empty() {
                bail!("could not restart {}", failed.join("; "));
            }
        }
        Command::Extend { name, ttl } => {
            let inst = client.extend(&name, ttl).await?;
            if json {
                return print_json(out, &inst);
            }
            match inst.expires_at {
                None => writeln!(out, "{} never expires", inst.name)?,
                at => writeln!(out, "{} expires {}", inst.name, expiry(at))?,
            }
        }
        Command::Limits { name, set, unset, reset, force } => {
            let set = ResourceLimits::from(set);
            let inst = client.instance(&name).await?;
            let inst = if set.is_empty() && unset.is_empty() && !reset {
                inst
            } else {
                let own = if reset { ResourceLimits::default() } else { inst.resources };
                let own = unset.iter().fold(own, |own, key| without(own, key)).overlay(&set);
                client.set_resources(&name, &SetResourcesRequest { resources: own, force }).await?
            };
            if json {
                return print_json(out, &inst);
            }
            writeln!(out, "own        {}", limits_text(&inst.resources))?;
            writeln!(out, "effective  {}", limits_text(&inst.effective_resources))?;
        }
        Command::Rm { names } => {
            for name in names {
                client.destroy(&name).await.with_context(|| format!("destroying {name}"))?;
                if !json {
                    writeln!(out, "destroyed {name}")?;
                }
            }
        }
    }
    Ok(())
}

/// Lets `run` print any response type as JSON through one closure.
mod erased {
    pub trait Json {
        fn to_json(&self) -> String;
    }
    impl<T: serde::Serialize> Json for T {
        fn to_json(&self) -> String {
            serde_json::to_string_pretty(self).expect("API types serialize")
        }
    }
}

/// The result of `create` or `refresh`: an error unless the instance is `ready`. A create of an
/// existing name returns that instance in whatever status it is in. Its details are still
/// printed, except with `--print-url`, which prints nothing rather than a URL that doesn't work.
fn write_instance_result(out: &mut dyn Write, inst: &Instance, json: bool, print_url: bool) -> anyhow::Result<()> {
    let ready = inst.status == InstanceStatus::Ready;
    if print_url {
        if ready {
            writeln!(out, "{}", inst.database_url)?;
        }
    } else if json {
        writeln!(out, "{}", serde_json::to_string_pretty(inst)?)?;
    } else {
        write_instance(out, inst)?;
    }
    if !ready {
        let error = inst.error.as_deref().map(|e| format!(": {e}")).unwrap_or_default();
        bail!("instance {:?} is {}, not ready{error}", inst.name, snake(&inst.status));
    }
    Ok(())
}

fn write_instance(out: &mut dyn Write, i: &Instance) -> anyhow::Result<()> {
    let rows = [
        ("name", i.name.clone()),
        ("status", snake(&i.status)),
        ("template", format!("{} ({})", i.template_name, i.template_id)),
        ("origin", i.origin_template_id.to_string()),
        ("port", i.port.to_string()),
        ("url", i.database_url.clone()),
        ("expires", expiry(i.expires_at)),
        ("created", ago(i.created_at)),
        ("restarts", i.restart_attempts.to_string()),
        ("limits", limits_text(&i.effective_resources)),
    ];
    for (k, v) in rows {
        writeln!(out, "{k:<9} {v}")?;
    }
    if let Some(u) = &i.usage {
        for (k, v) in usage_rows(u) {
            writeln!(out, "{k:<9} {v}")?;
        }
    }
    if let Some(e) = &i.error {
        writeln!(out, "{:<9} {e}", "error")?;
    }
    Ok(())
}

fn write_instances(out: &mut dyn Write, list: &[Instance]) -> anyhow::Result<()> {
    let rows: Vec<[String; 5]> = list
        .iter()
        .map(|i| [i.name.clone(), snake(&i.status), i.template_name.clone(), i.port.to_string(), expiry(i.expires_at)])
        .collect();
    table(out, ["NAME", "STATUS", "TEMPLATE", "PORT", "EXPIRES"], &rows)
}

fn write_templates(out: &mut dyn Write, list: &[Template]) -> anyhow::Result<()> {
    let rows: Vec<[String; 6]> = list
        .iter()
        .map(|t| {
            [
                t.name.clone(),
                t.id.to_string(),
                snake(&t.status),
                if t.is_head { "yes".into() } else { String::new() },
                t.instance_refs.to_string(),
                ago(t.created_at),
            ]
        })
        .collect();
    table(out, ["NAME", "ID", "STATUS", "LATEST", "INSTANCES", "CREATED"], &rows)
}

fn write_jobs(out: &mut dyn Write, list: &[ImportJobSummary]) -> anyhow::Result<()> {
    let rows: Vec<[String; 5]> = list
        .iter()
        .map(|j| [j.job_id.to_string(), j.template_name.clone(), snake(&j.status), ago(j.started_at), j.source.clone()])
        .collect();
    table(out, ["JOB", "TEMPLATE", "STATUS", "STARTED", "SOURCE"], &rows)
}

fn write_job(out: &mut dyn Write, job: &ImportJob) -> anyhow::Result<()> {
    writeln!(out, "job       {}", job.job_id)?;
    writeln!(out, "template  {} ({})", job.template_name, job.template_id)?;
    writeln!(out, "source    {}", job.source)?;
    writeln!(out, "status    {}", snake(&job.status))?;
    if let Some(e) = &job.error {
        writeln!(out, "error     {e}")?;
    }
    if !job.log_tail.is_empty() {
        writeln!(out, "log:")?;
        for line in &job.log_tail {
            writeln!(out, "  {line}")?;
        }
    }
    Ok(())
}

fn table<const N: usize>(out: &mut dyn Write, header: [&str; N], rows: &[[String; N]]) -> anyhow::Result<()> {
    let mut widths = header.map(str::len);
    for row in rows {
        for (w, cell) in widths.iter_mut().zip(row) {
            *w = (*w).max(cell.len());
        }
    }
    let line = |cells: Vec<&str>| {
        let mut s = cells.iter().zip(widths).map(|(c, w)| format!("{c:<w$}")).collect::<Vec<_>>().join("  ");
        s.truncate(s.trim_end().len());
        s
    };
    writeln!(out, "{}", line(header.to_vec()))?;
    for row in rows {
        writeln!(out, "{}", line(row.iter().map(String::as_str).collect()))?;
    }
    Ok(())
}

/// An enum's wire name (`ready`, `failed`, ...).
fn snake<T: serde::Serialize>(v: &T) -> String {
    serde_json::to_value(v).ok().and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_default()
}

/// `pgzfs ls <name>` rows for an instance's resource use. Counters show only when non-zero.
fn usage_rows(u: &ResourceUsage) -> [(&'static str, String); 4] {
    let mut memory = bytes(u.memory_current);
    let mut notes: Vec<String> = u.memory_peak.map(|p| format!("peak {}", bytes(p))).into_iter().collect();
    if u.memory_max_events > 0 {
        notes.push(format!("at memory_max {}x", u.memory_max_events));
    }
    if u.memory_high_events > 0 {
        notes.push(format!("over memory_high {}x", u.memory_high_events));
    }
    if !notes.is_empty() {
        memory = format!("{memory} ({})", notes.join(", "));
    }
    let secs = |usec: u64| format!("{:.1}s", usec as f64 / 1e6);
    let mut cpu = secs(u.cpu_usage_usec);
    if u.cpu_throttled_periods > 0 {
        cpu = format!("{cpu} (throttled {} in {} periods)", secs(u.cpu_throttled_usec), u.cpu_throttled_periods);
    }
    [("memory", memory), ("tasks", u.tasks_current.to_string()), ("cpu", cpu), ("oom kills", u.oom_kills.to_string())]
}

/// `512B`, `1.5K`, `312.0M`, `2.0G`, base 1024 like the limits.
fn bytes(n: u64) -> String {
    let mut value = n as f64;
    for unit in ["B", "K", "M", "G", "T"] {
        if value < 1024.0 || unit == "T" {
            return if unit == "B" { format!("{n}B") } else { format!("{value:.1}{unit}") };
        }
        value /= 1024.0;
    }
    unreachable!()
}

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

fn expiry(at: Option<i64>) -> String {
    match at {
        None => "never".into(),
        Some(at) if at <= now() => "expired".into(),
        Some(at) => format!("in {}", span(at - now())),
    }
}

fn ago(at: i64) -> String {
    format!("{} ago", span((now() - at).max(0)))
}

/// `3d4h`, `2h5m`, `4m10s`, `9s`.
fn span(secs: i64) -> String {
    let (d, h, m, s) = (secs / 86400, secs % 86400 / 3600, secs % 3600 / 60, secs % 60);
    match (d, h, m) {
        (0, 0, 0) => format!("{s}s"),
        (0, 0, _) => format!("{m}m{s}s"),
        (0, _, _) => format!("{h}h{m}m"),
        _ => format!("{d}d{h}h"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_arguments() {
        let parse = |args: &[&str]| Cli::try_parse_from([&["pgzfs"], args].concat()).map(|c| c.command);
        let Ok(Command::Create { limits, .. }) = parse(&["create", "--memory-max", "2G", "--tasks-max", "300"]) else {
            panic!("create with limits")
        };
        let limits = ResourceLimits::from(limits);
        assert_eq!((limits.memory_max.as_deref(), limits.tasks_max), (Some("2G"), Some(300)));
        assert_eq!(limits_text(&limits), "memory_max=2G tasks_max=300");
        assert_eq!(limits_text(&ResourceLimits::default()), "none");
        assert_eq!(without(limits, "memory_max").memory_max, None);
        let Ok(Command::Limits { unset, reset, force, .. }) =
            parse(&["limits", "a", "--unset", "cpu_quota", "--unset", "tasks_max", "--force"])
        else {
            panic!("limits")
        };
        assert_eq!((unset, reset, force), (vec!["cpu_quota".to_owned(), "tasks_max".to_owned()], false, true));
        assert!(parse(&["limits", "a", "--unset", "io_weight"]).is_err());
        assert!(parse(&["limits", "a", "--unset", "cpu_quota", "--reset"]).is_err());
        assert!(parse(&["limits", "a", "--cpu-weight", "x"]).is_err());
    }

    #[test]
    fn ttls() {
        assert_eq!(parse_ttl("0"), Ok(0));
        assert_eq!(parse_ttl("90"), Ok(90));
        assert_eq!(parse_ttl("90s"), Ok(90));
        assert_eq!(parse_ttl("30m"), Ok(1800));
        assert_eq!(parse_ttl("4h"), Ok(14400));
        assert_eq!(parse_ttl("2d"), Ok(172800));
        for bad in ["", "h", "4x", "-1", "1.5h", "4hh", "99999999999999999999d"] {
            assert!(parse_ttl(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn spans_and_tables() {
        assert_eq!(span(9), "9s");
        assert_eq!(span(250), "4m10s");
        assert_eq!(span(7500), "2h5m");
        assert_eq!(span(3 * 86400 + 4 * 3600 + 5), "3d4h");
        let mut out = Vec::new();
        table(&mut out, ["A", "BB"], &[["xyz".into(), String::new()]]).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "A    BB\nxyz\n");
    }

    #[test]
    fn instance_results_fail_unless_ready() {
        let mut inst = Instance {
            name: "pr-1".into(),
            status: InstanceStatus::Ready,
            template_name: "app".into(),
            template_id: Uuid::nil(),
            origin_template_id: Uuid::nil(),
            port: 6000,
            database_url: "postgres://app:pw@host:6000/app".into(),
            expires_at: None,
            created_at: 0,
            restart_attempts: 0,
            error: None,
            resources: Default::default(),
            effective_resources: Default::default(),
            usage: None,
        };
        let run = |inst: &Instance, json: bool, print_url: bool| {
            let mut out = Vec::new();
            let res = write_instance_result(&mut out, inst, json, print_url);
            (String::from_utf8(out).unwrap(), res.map_err(|e| e.to_string()))
        };
        assert_eq!(run(&inst, false, true), ("postgres://app:pw@host:6000/app\n".into(), Ok(())));

        inst.status = InstanceStatus::Failed;
        inst.error = Some("provision failed: boom".into());
        let msg = r#"instance "pr-1" is failed, not ready: provision failed: boom"#.to_string();
        // No URL for `$(pgzfs create --print-url)` to capture; the details still for a person.
        assert_eq!(run(&inst, false, true), (String::new(), Err(msg.clone())));
        let (text, res) = run(&inst, false, false);
        assert!(text.contains("status    failed") && text.contains("error     provision failed: boom"), "{text}");
        assert_eq!(res, Err(msg.clone()));
        let (text, res) = run(&inst, true, false);
        assert_eq!(serde_json::from_str::<Instance>(&text).unwrap().status, InstanceStatus::Failed);
        assert_eq!(res, Err(msg));

        inst.status = InstanceStatus::Stopped;
        inst.error = None;
        assert_eq!(run(&inst, false, true).1, Err(r#"instance "pr-1" is stopped, not ready"#.into()));
    }

    #[test]
    fn usage_shows_nonzero_counters() {
        assert_eq!(
            (bytes(512), bytes(1536), bytes(312 << 20), bytes(3 << 40)),
            ("512B".into(), "1.5K".into(), "312.0M".into(), "3.0T".into())
        );
        let mut u = ResourceUsage {
            memory_current: 100 << 20,
            tasks_current: 9,
            cpu_usage_usec: 51_000_000,
            ..Default::default()
        };
        let text = |u: &ResourceUsage| usage_rows(u).map(|(k, v)| format!("{k:<9} {v}")).join("\n");
        assert_eq!(text(&u), "memory    100.0M\ntasks     9\ncpu       51.0s\noom kills 0");
        u.memory_peak = Some(190 << 20);
        u.memory_max_events = 7;
        u.oom_kills = 2;
        u.cpu_throttled_periods = 5;
        u.cpu_throttled_usec = 1_200_000;
        assert_eq!(
            text(&u),
            "memory    100.0M (peak 190.0M, at memory_max 7x)\ntasks     9\n\
             cpu       51.0s (throttled 1.2s in 5 periods)\noom kills 2"
        );
    }

    #[test]
    fn restart_takes_names_or_all() {
        let parse = |args: &[&str]| Cli::try_parse_from([&["pgzfs", "restart"], args].concat()).map(|c| c.command);
        assert!(matches!(parse(&["a", "b"]), Ok(Command::Restart { names, all: false }) if names == ["a", "b"]));
        assert!(matches!(parse(&["--all"]), Ok(Command::Restart { names, all: true }) if names.is_empty()));
        assert!(parse(&[]).is_err());
        assert!(parse(&["a", "--all"]).is_err());
    }

    #[test]
    fn token_is_not_an_argument() {
        assert!(Cli::try_parse_from(["pgzfs", "--token", "x", "ls"]).is_err());
        let cli = Cli::try_parse_from(["pgzfs", "--url", "http://127.0.0.1:1", "create", "--ttl", "4h"]).unwrap();
        assert!(matches!(cli.command, Command::Create { ttl: Some(14400), .. }));
    }
}
