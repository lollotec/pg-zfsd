//! Daemon configuration, read from TOML (default `/etc/pgzfsd/config.toml`). See docs/CONFIG.md.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::resources::Resources;
use crate::{Error, Result};

/// The oldest PostgreSQL major version supported, for the binaries the daemon runs (dumps made
/// by older `pg_dump` versions can still be imported).
pub const MIN_PG_MAJOR: u32 = 18;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Parent ZFS dataset, e.g. `tank/pgzfsd`.
    pub pool_root: String,
    #[serde(default = "defaults::state_dir")]
    pub state_dir: PathBuf,
    pub pg_bin_dir: PathBuf,
    /// Major version of the binaries in `pg_bin_dir`; at least [`MIN_PG_MAJOR`].
    pub pg_major: u32,
    #[serde(default = "defaults::os_user")]
    pub os_user: String,
    pub port_range: PortRange,
    pub advertise_host: String,
    #[serde(default = "defaults::instance_listen_addresses")]
    pub instance_listen_addresses: String,
    #[serde(default = "defaults::hba_allowed_cidrs")]
    pub hba_allowed_cidrs: Vec<String>,
    #[serde(default = "defaults::app_role")]
    pub app_role: String,
    #[serde(default = "defaults::app_database")]
    pub app_database: String,
    /// `initdb --encoding` for new templates.
    #[serde(default = "defaults::template_encoding")]
    pub template_encoding: String,
    /// `initdb --locale` for new templates.
    #[serde(default = "defaults::template_locale")]
    pub template_locale: String,
    pub default_template: Option<String>,
    /// Seconds; `None` or `0` means instances do not expire by default.
    pub default_ttl_secs: Option<u64>,
    #[serde(default = "defaults::max_instances")]
    pub max_instances: usize,
    /// ZFS `refquota` per instance, e.g. `20G`.
    pub instance_refquota: Option<String>,
    /// `-c` settings for every instance, overriding the template's postgresql.conf.
    #[serde(default = "defaults::instance_profile")]
    pub instance_profile: BTreeMap<String, String>,
    /// Properties set on `pool_root` when the daemon creates it (children inherit them).
    #[serde(default = "defaults::pool_root_props")]
    pub pool_root_props: BTreeMap<String, String>,
    pub import_dir: PathBuf,
    /// `pg_restore --jobs`.
    #[serde(default = "defaults::import_jobs")]
    pub import_jobs: u32,
    /// Extensions a dump may use. The daemon creates them as superuser before restoring; an
    /// import whose dump needs any other extension fails.
    #[serde(default)]
    pub template_extensions: Vec<String>,
    #[serde(default)]
    pub allow_restore_errors: bool,
    /// SQL files run as superuser in the app database after the restore (e.g. anonymisation).
    #[serde(default)]
    pub post_restore_sql: Vec<PathBuf>,
    #[serde(default = "defaults::import_timeout_secs")]
    pub import_timeout_secs: u64,
    #[serde(default = "defaults::max_concurrent_provisions")]
    pub max_concurrent_provisions: usize,
    #[serde(default = "defaults::pg_start_timeout_secs")]
    pub pg_start_timeout_secs: u64,
    #[serde(default = "defaults::pg_stop_timeout_secs")]
    pub pg_stop_timeout_secs: u64,
    #[serde(default = "defaults::max_restart_attempts")]
    pub max_restart_attempts: u32,
    /// First restart backoff; doubles per attempt (capped at 60 s).
    #[serde(default = "defaults::restart_backoff_base_ms")]
    pub restart_backoff_base_ms: u64,
    /// An instance up this long after a restart has its restart count reset.
    #[serde(default = "defaults::restart_stable_secs")]
    pub restart_stable_secs: u64,
    /// How often the supervisor checks instances.
    #[serde(default = "defaults::health_interval_secs")]
    pub health_interval_secs: u64,
    /// How often expired instances are destroyed.
    #[serde(default = "defaults::reap_interval_secs")]
    pub reap_interval_secs: u64,
    #[serde(default = "defaults::keep_previous")]
    pub keep_previous: usize,
    #[serde(default)]
    pub orphan_policy: OrphanPolicy,
    #[serde(default)]
    pub listen: Listen,
    #[serde(default)]
    pub auth: Auth,
    #[serde(default)]
    pub zfs: ZfsBackend,
    /// Per-instance resource limits through systemd scopes.
    #[serde(default)]
    pub resources: Resources,
}

/// Which ZFS implementation to use.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "backend", rename_all = "snake_case", deny_unknown_fields)]
pub enum ZfsBackend {
    /// The `zfs` command. (A struct variant, so unknown keys are rejected.)
    Cli {},
    /// Plain directories under `root` standing in for datasets: no copy-on-write, so clones
    /// cost a full copy. For development and tests only. `root` must be empty, missing, or an
    /// existing fake pool.
    Fake { root: PathBuf },
}

impl Default for ZfsBackend {
    fn default() -> Self {
        Self::Cli {}
    }
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortRange {
    pub start: u16,
    pub end: u16,
}

impl PortRange {
    pub fn range(&self) -> RangeInclusive<u16> {
        self.start..=self.end
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrphanPolicy {
    #[default]
    Warn,
    Destroy,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Listen {
    #[serde(default = "defaults::unix_socket")]
    pub unix: PathBuf,
    /// Group owning the Unix socket (mode 0660); its members may use the API. Without one, only
    /// root may. Must exist.
    pub unix_group: Option<String>,
    /// TCP listener addresses: one address or a list, none by default. Responses contain
    /// passwords: bind to loopback or a trusted network, or put a TLS-terminating proxy in front.
    #[serde(default, deserialize_with = "one_or_many")]
    pub tcp: Vec<SocketAddr>,
}

impl Default for Listen {
    fn default() -> Self {
        Self { unix: defaults::unix_socket(), unix_group: None, tcp: Vec::new() }
    }
}

/// Accept either a single value or a list of them.
fn one_or_many<'de, D, T>(deserializer: D) -> std::result::Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany<T> {
        One(T),
        Many(Vec<T>),
    }
    // Untagged errors are uninformative; say what was expected.
    match OneOrMany::deserialize(deserializer) {
        Ok(OneOrMany::One(v)) => Ok(vec![v]),
        Ok(OneOrMany::Many(v)) => Ok(v),
        Err(_) => Err(serde::de::Error::custom("expected an address such as \"127.0.0.1:7432\" or a list of them")),
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Auth {
    /// SHA-256 hex digests of bearer tokens accepted on the TCP listener.
    #[serde(default)]
    pub token_sha256: Vec<String>,
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)?;
        Self::parse(&text)
    }

    pub fn parse(text: &str) -> Result<Self> {
        let cfg: Config = toml::from_str(text).map_err(|e| Error::Config(e.to_string()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    fn validate(&self) -> Result<()> {
        if self.pg_major < MIN_PG_MAJOR {
            return Err(Error::Config(format!(
                "pg_major {} is not supported: PostgreSQL {MIN_PG_MAJOR} or later is required",
                self.pg_major
            )));
        }
        if self.port_range.start > self.port_range.end {
            return Err(Error::Config("port_range.start > port_range.end".into()));
        }
        if let Some(t) = &self.default_template {
            crate::names::validate_name(t)?;
        }
        // state_dir is made root-only (0700); pg_restore, running as os_user, could not read dumps.
        if self.import_dir.starts_with(&self.state_dir) {
            return Err(Error::Config(format!(
                "import_dir {} must not be inside state_dir {}: state_dir is root-only, and dumps are read as {}",
                self.import_dir.display(),
                self.state_dir.display(),
                self.os_user
            )));
        }
        // Rendered raw into pg_hba.conf and DATABASE_URL: keep them plain identifiers.
        for (key, value) in [("app_role", &self.app_role), ("app_database", &self.app_database)] {
            if !is_plain_identifier(value) || value == "postgres" {
                return Err(Error::Config(format!(
                    "{key} {value:?} must match ^[a-z_][a-z0-9_]{{0,62}}$ and not be \"postgres\""
                )));
            }
        }
        for cidr in &self.hba_allowed_cidrs {
            validate_cidr(cidr)?;
        }
        for ext in &self.template_extensions {
            if ext.is_empty() || !ext.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
                return Err(Error::Config(format!("invalid extension name {ext:?}")));
            }
        }
        if self.max_concurrent_provisions == 0 {
            return Err(Error::Config("max_concurrent_provisions must be at least 1".into()));
        }
        if !self.listen.tcp.is_empty() && self.auth.token_sha256.is_empty() {
            return Err(Error::Config("listen.tcp requires at least one auth.token_sha256".into()));
        }
        for (i, addr) in self.listen.tcp.iter().enumerate() {
            if self.listen.tcp[..i].contains(addr) {
                return Err(Error::Config(format!("listen.tcp lists {addr} more than once")));
            }
        }
        for digest in &self.auth.token_sha256 {
            if digest.len() != 64 || !digest.chars().all(|c| c.is_ascii_hexdigit()) {
                return Err(Error::Config(format!(
                    "auth.token_sha256 entries must be 64 hex characters (a SHA-256 digest), got {} characters",
                    digest.len()
                )));
            }
        }
        self.resources.validate(&self.instance_profile)?;
        Ok(())
    }

    pub fn templates_dataset(&self) -> String {
        format!("{}/templates", self.pool_root)
    }

    pub fn instances_dataset(&self) -> String {
        format!("{}/instances", self.pool_root)
    }

    pub fn state_db(&self) -> PathBuf {
        self.state_dir.join("state.db")
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.state_dir.join("logs")
    }
}

fn is_plain_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    matches!(chars.next(), Some('a'..='z' | '_'))
        && s.len() <= 63
        && chars.all(|c| matches!(c, 'a'..='z' | '0'..='9' | '_'))
}

/// `addr/len` with a valid IPv4 or IPv6 address and prefix length.
fn validate_cidr(cidr: &str) -> Result<()> {
    let bad = || Error::Config(format!("invalid CIDR {cidr:?} in hba_allowed_cidrs"));
    let (addr, len) = cidr.split_once('/').ok_or_else(bad)?;
    let addr: std::net::IpAddr = addr.parse().map_err(|_| bad())?;
    let len: u8 = len.parse().map_err(|_| bad())?;
    let max = if addr.is_ipv4() { 32 } else { 128 };
    if len > max {
        return Err(bad());
    }
    Ok(())
}

mod defaults {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    pub fn state_dir() -> PathBuf {
        "/var/lib/pgzfsd".into()
    }
    pub fn os_user() -> String {
        "postgres".into()
    }
    pub fn instance_listen_addresses() -> String {
        "*".into()
    }
    pub fn hba_allowed_cidrs() -> Vec<String> {
        vec!["127.0.0.1/32".into(), "::1/128".into()]
    }
    pub fn app_role() -> String {
        "app".into()
    }
    pub fn app_database() -> String {
        "app".into()
    }
    pub fn template_encoding() -> String {
        "UTF8".into()
    }
    pub fn template_locale() -> String {
        "C.UTF-8".into()
    }
    pub fn max_instances() -> usize {
        50
    }
    pub fn import_jobs() -> u32 {
        4
    }
    pub fn import_timeout_secs() -> u64 {
        6 * 3600
    }
    pub fn max_concurrent_provisions() -> usize {
        4
    }
    pub fn pg_start_timeout_secs() -> u64 {
        120
    }
    pub fn pg_stop_timeout_secs() -> u64 {
        30
    }

    pub fn pool_root_props() -> BTreeMap<String, String> {
        [("compression", "lz4"), ("atime", "off")].into_iter().map(|(k, v)| (k.to_owned(), v.to_owned())).collect()
    }
    pub fn max_restart_attempts() -> u32 {
        5
    }
    pub fn restart_backoff_base_ms() -> u64 {
        1000
    }
    pub fn restart_stable_secs() -> u64 {
        600
    }
    pub fn health_interval_secs() -> u64 {
        10
    }
    pub fn reap_interval_secs() -> u64 {
        60
    }
    pub fn keep_previous() -> usize {
        1
    }
    pub fn unix_socket() -> PathBuf {
        "/run/pgzfsd/api.sock".into()
    }

    /// Ephemeral profile: fast, NOT crash-safe. Instances are disposable and refreshable.
    pub fn instance_profile() -> BTreeMap<String, String> {
        [
            ("shared_buffers", "128MB"),
            ("max_connections", "50"),
            ("fsync", "off"),
            ("synchronous_commit", "off"),
            ("full_page_writes", "off"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn example_config_parses() {
        let cfg = Config::parse(include_str!("../../../packaging/config.example.toml")).unwrap();
        assert_eq!(cfg.instances_dataset(), "tank/pgzfsd/instances");
        assert_eq!(cfg.instance_profile.get("fsync").map(String::as_str), Some("off"));
        assert_eq!(cfg.orphan_policy, OrphanPolicy::Warn);
        assert_eq!(cfg.listen.unix_group.as_deref(), Some("pgzfsd"));
        assert!(cfg.listen.tcp.is_empty());
        assert_eq!((cfg.template_encoding.as_str(), cfg.template_locale.as_str()), ("UTF8", "C.UTF-8"));
        assert_eq!(cfg.resources, crate::resources::Resources::default());
    }

    /// Every commented setting in the example, uncommented where it stands, must land in the
    /// right place: TOML puts keys after a `[table]` header into that table, so a top-level key
    /// listed under one would be silently misplaced (or rejected).
    #[test]
    fn example_settings_take_effect_where_they_stand() {
        let example = include_str!("../../../packaging/config.example.toml");
        let looks_like_setting = |rest: &str| {
            (rest.starts_with('[') && rest.ends_with(']'))
                || rest.split_once(" = ").is_some_and(|(k, _)| {
                    !k.is_empty() && k.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
                })
        };
        let uncommented: Vec<&str> = example
            .lines()
            .map(|l| match l.strip_prefix("# ") {
                Some(rest) if looks_like_setting(rest) => rest,
                _ => l,
            })
            .collect();
        let text = uncommented.join("\n").replace("<64 hex characters>", &"ab".repeat(32));
        let cfg = Config::parse(&text).unwrap();
        assert_eq!(cfg.template_extensions, ["postgis", "pg_trgm"]);
        assert_eq!(cfg.post_restore_sql.len(), 1);
        assert_eq!((cfg.keep_previous, cfg.restart_stable_secs), (1, 600));
        assert_eq!(cfg.instance_profile.get("shared_buffers").map(String::as_str), Some("256MB"));
        assert_eq!(cfg.listen.tcp, ["127.0.0.1:7432".parse().unwrap(), "[::1]:7432".parse().unwrap()]);
        assert_eq!(cfg.auth.token_sha256.len(), 1);
        assert_eq!(cfg.zfs, ZfsBackend::Cli {});
        assert_eq!(cfg.resources.enforcement, crate::resources::Enforcement::Systemd);
        assert_eq!(cfg.resources.instance.tasks_max, Some(256));
        assert_eq!(cfg.resources.instance.memory_swap_max.as_deref(), Some("0"));
        assert_eq!(cfg.resources.all_instances.cpu_quota.as_deref(), Some("1200%"));
        assert_eq!(cfg.resources.templates["billing"].memory_max.as_deref(), Some("4G"));
        assert_eq!(cfg.resources.effective("billing", &Default::default()).tasks_max, Some(256));
        assert_eq!(cfg.resources.instance_max.tasks_max, Some(1024));
        // And a key in the wrong table is an error, not ignored.
        let misplaced = example.replace("end = 6999\n", "end = 6999\nkeep_previous = 2\n");
        assert_ne!(misplaced, example);
        let err = Config::parse(&misplaced).unwrap_err().to_string();
        assert!(err.contains("unknown field `keep_previous`"), "{err}");
    }

    #[test]
    fn rejects_unsafe_values() {
        let base = include_str!("../../../packaging/config.example.toml");
        for bad in [
            "app_role = \"App\"",
            "app_role = \"postgres\"",
            "app_database = \"a b\"",
            "hba_allowed_cidrs = [\"10.0.0.0\"]",
            "hba_allowed_cidrs = [\"10.0.0.0/33\"]",
            "hba_allowed_cidrs = [\"all\"]",
            "template_extensions = [\"x; drop\"]",
            "max_concurrent_provisions = 0",
            // import_dir (/srv/pgzfsd/imports in the example) inside the root-only state_dir.
            "state_dir = \"/srv/pgzfsd\"",
        ] {
            // Top-level keys must precede the first table.
            let text = format!("{bad}\n{base}");
            assert!(Config::parse(&text).is_err(), "{bad}");
        }
        for bad in [
            // Limits without enforcement.
            "[resources.instance]\nmemory_max = \"1G\"\n",
            // Fewer tasks than the default profile's 50 connections need.
            "[resources]\nenforcement = \"systemd\"\n[resources.instance]\ntasks_max = 64\n",
            "[resources]\nenforcement = \"cgroupfs\"\n",
            "[resources.instance]\nio_weight = 10\n",
        ] {
            assert!(Config::parse(&format!("{base}\n{bad}")).is_err(), "{bad}");
        }
        let limited =
            format!("{base}\n[resources]\nenforcement = \"systemd\"\n[resources.instance]\ntasks_max = 128\n");
        assert_eq!(Config::parse(&limited).unwrap().resources.instance.tasks_max, Some(128));
        let ok = format!("hba_allowed_cidrs = [\"10.0.0.0/8\", \"fd00::/8\"]\n{base}");
        Config::parse(&ok).unwrap();
    }

    #[test]
    fn requires_postgres_18_or_later() {
        let base = include_str!("../../../packaging/config.example.toml");
        for (major, ok) in [(16, false), (17, false), (18, true), (19, true)] {
            let text = base
                .replace("pg_major = 18", &format!("pg_major = {major}"))
                .replace("/usr/lib/postgresql/18/bin", &format!("/usr/lib/postgresql/{major}/bin"));
            assert_eq!(Config::parse(&text).is_ok(), ok, "pg_major = {major}");
        }
        let err = Config::parse(&base.replace("pg_major = 18", "pg_major = 17")).unwrap_err().to_string();
        assert!(err.contains("PostgreSQL 18 or later"), "{err}");
    }

    #[test]
    fn tcp_takes_one_address_or_a_list() {
        let base = include_str!("../../../packaging/config.example.toml");
        let digest = "ab".repeat(32);
        let parse = |tcp: &str| {
            let text = base.replace("# tcp = [\"127.0.0.1:7432\", \"[::1]:7432\"]", &format!("tcp = {tcp}"));
            assert_ne!(text, base);
            Config::parse(&format!("{text}[auth]\ntoken_sha256 = [\"{digest}\"]\n")).map(|c| c.listen.tcp)
        };
        let v4: SocketAddr = "127.0.0.1:7432".parse().unwrap();
        let v6: SocketAddr = "[::1]:7433".parse().unwrap();
        assert_eq!(parse("\"127.0.0.1:7432\"").unwrap(), [v4]);
        assert_eq!(parse("[\"127.0.0.1:7432\", \"[::1]:7433\"]").unwrap(), [v4, v6]);
        assert_eq!(parse("[]").unwrap(), []);
        for bad in ["\"localhost:7432\"", "[\"127.0.0.1\"]", "7432", "[\"127.0.0.1:7432\", \"127.0.0.1:7432\"]"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        // An empty list needs no token.
        Config::parse(&base.replace("# tcp = [\"127.0.0.1:7432\", \"[::1]:7432\"]", "tcp = []")).unwrap();
    }

    #[test]
    fn tcp_requires_tokens() {
        let text = include_str!("../../../packaging/config.example.toml")
            .replace("# tcp = [\"127.0.0.1:7432\", \"[::1]:7432\"]", "tcp = \"127.0.0.1:7432\"");
        assert!(Config::parse(&text).is_err());
        let digest = "ab".repeat(32);
        let ok = format!("{text}[auth]\ntoken_sha256 = [\"{digest}\"]\n");
        assert_eq!(Config::parse(&ok).unwrap().auth.token_sha256, [digest]);
        for bad in ["abc", &"zz".repeat(32), &"ab".repeat(33)] {
            let text = format!("{text}[auth]\ntoken_sha256 = [\"{bad}\"]\n");
            assert!(Config::parse(&text).is_err(), "{bad}");
        }
    }

    #[test]
    fn zfs_backend() {
        let base = include_str!("../../../packaging/config.example.toml");
        assert_eq!(Config::parse(base).unwrap().zfs, ZfsBackend::Cli {});
        assert_eq!(Config::parse(&format!("{base}\n[zfs]\nbackend = \"cli\"\n")).unwrap().zfs, ZfsBackend::Cli {});
        let fake = Config::parse(&format!("{base}\n[zfs]\nbackend = \"fake\"\nroot = \"/tmp/x\"\n")).unwrap();
        assert_eq!(fake.zfs, ZfsBackend::Fake { root: "/tmp/x".into() });
        assert!(Config::parse(&format!("{base}\n[zfs]\nbackend = \"fake\"\n")).is_err());
        assert!(Config::parse(&format!("{base}\n[zfs]\nbackend = \"cli\"\nroot = \"/x\"\n")).is_err());
    }
}
