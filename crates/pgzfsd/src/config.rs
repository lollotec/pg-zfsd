//! Daemon configuration, read from TOML (default `/etc/pgzfsd/config.toml`). DESIGN.md §7.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::{Error, Result};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Parent ZFS dataset, e.g. `tank/pgzfsd`.
    pub pool_root: String,
    #[serde(default = "defaults::state_dir")]
    pub state_dir: PathBuf,
    pub pg_bin_dir: PathBuf,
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
    pub import_dir: PathBuf,
    #[serde(default = "defaults::import_jobs")]
    pub import_jobs: u32,
    #[serde(default)]
    pub template_extensions: Vec<String>,
    #[serde(default)]
    pub allow_restore_errors: bool,
    #[serde(default = "defaults::max_restart_attempts")]
    pub max_restart_attempts: u32,
    #[serde(default = "defaults::keep_previous")]
    pub keep_previous: usize,
    #[serde(default)]
    pub orphan_policy: OrphanPolicy,
    #[serde(default)]
    pub listen: Listen,
    #[serde(default)]
    pub auth: Auth,
}

#[derive(Debug, Clone, Copy, Deserialize)]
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
    /// Optional TCP listener. Responses contain passwords: bind to loopback or a trusted
    /// network, or put a TLS-terminating proxy in front.
    pub tcp: Option<SocketAddr>,
}

impl Default for Listen {
    fn default() -> Self {
        Self { unix: defaults::unix_socket(), tcp: None }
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
        if self.port_range.start > self.port_range.end {
            return Err(Error::Config("port_range.start > port_range.end".into()));
        }
        if let Some(t) = &self.default_template {
            crate::names::validate_name(t)?;
        }
        if self.listen.tcp.is_some() && self.auth.token_sha256.is_empty() {
            return Err(Error::Config("listen.tcp requires at least one auth.token_sha256".into()));
        }
        Ok(())
    }

    pub fn templates_dataset(&self) -> String {
        format!("{}/templates", self.pool_root)
    }

    pub fn instances_dataset(&self) -> String {
        format!("{}/instances", self.pool_root)
    }
}

mod defaults {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    pub fn state_dir() -> PathBuf { "/var/lib/pgzfsd".into() }
    pub fn os_user() -> String { "postgres".into() }
    pub fn instance_listen_addresses() -> String { "*".into() }
    pub fn hba_allowed_cidrs() -> Vec<String> { vec!["127.0.0.1/32".into(), "::1/128".into()] }
    pub fn app_role() -> String { "app".into() }
    pub fn app_database() -> String { "app".into() }
    pub fn template_encoding() -> String { "UTF8".into() }
    pub fn template_locale() -> String { "C.UTF-8".into() }
    pub fn max_instances() -> usize { 50 }
    pub fn import_jobs() -> u32 { 4 }
    pub fn max_restart_attempts() -> u32 { 5 }
    pub fn keep_previous() -> usize { 1 }
    pub fn unix_socket() -> PathBuf { "/run/pgzfsd/api.sock".into() }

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
        assert_eq!((cfg.template_encoding.as_str(), cfg.template_locale.as_str()), ("UTF8", "C.UTF-8"));
    }

    #[test]
    fn tcp_requires_tokens() {
        let text = include_str!("../../../packaging/config.example.toml").to_owned()
            + "\n[listen]\ntcp = \"127.0.0.1:7432\"\n";
        assert!(Config::parse(&text).is_err());
    }
}
