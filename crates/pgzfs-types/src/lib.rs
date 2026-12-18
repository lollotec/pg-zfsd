//! Wire types for the pg-zfsd HTTP API (`/v1/...`), shared by the daemon and the CLI.
//! See docs/DESIGN.md §6.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Unix timestamp in seconds. Kept as a plain integer so this crate has no time-library dependency.
pub type UnixSeconds = i64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TemplateStatus {
    Importing,
    Ready,
    Failed,
    Gc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstanceStatus {
    Provisioning,
    Ready,
    Refreshing,
    Stopped,
    Destroying,
    /// Terminal until refreshed: restart attempts exhausted or dataset could not be mounted.
    Failed,
    /// Row exists but the dataset is gone.
    Lost,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefreshMode {
    /// Re-clone from the newest ready template of the instance's template name.
    Latest,
    /// Re-clone from the template the instance was originally provisioned from.
    Origin,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind", deny_unknown_fields)]
pub enum ImportSource {
    /// A `pg_dump -Fc`/`-Fd` dump on the daemon host, under the configured `import_dir`.
    Path { path: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImportRequest {
    pub source: ImportSource,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportAccepted {
    pub job_id: Uuid,
    pub template_id: Uuid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Running,
    Succeeded,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportJob {
    pub job_id: Uuid,
    pub template_id: Uuid,
    pub template_name: String,
    /// The dump, as resolved on the daemon host.
    pub source: String,
    pub status: JobStatus,
    pub error: Option<String>,
    /// The last lines of the job log.
    pub log_tail: Vec<String>,
    pub started_at: UnixSeconds,
    pub finished_at: Option<UnixSeconds>,
}

/// An import job as listed by `GET /v1/imports`: [`ImportJob`] without its log.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportJobSummary {
    pub job_id: Uuid,
    pub template_id: Uuid,
    pub template_name: String,
    /// The dump, as resolved on the daemon host.
    pub source: String,
    pub status: JobStatus,
    pub error: Option<String>,
    pub started_at: UnixSeconds,
    pub finished_at: Option<UnixSeconds>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Template {
    pub id: Uuid,
    pub name: String,
    pub status: TemplateStatus,
    pub pg_major: u32,
    pub is_head: bool,
    /// Number of instances referencing this template (current, origin or pending refresh).
    pub instance_refs: u32,
    pub created_at: UnixSeconds,
    /// Why the import failed.
    pub error: Option<String>,
}

/// cgroup limits for an instance's systemd scope (or `pgzfsd-instances.slice`), each optional.
/// Values use systemd's syntax: sizes are bytes with an optional `K`, `M`, `G` or `T` suffix
/// (base 1024) or `infinity`; `cpu_quota` is a percentage of one CPU such as `200%`. Also the
/// shape of the daemon's `[resources.*]` config tables.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceLimits {
    /// `MemoryMax`: hard cap; above it the kernel OOM-kills a process (a backend) in the scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_max: Option<String>,
    /// `MemoryHigh`: reclaim and throttle above this; nothing is killed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_high: Option<String>,
    /// `MemorySwapMax`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_swap_max: Option<String>,
    /// `CPUQuota`, e.g. `200%` for at most two CPUs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_quota: Option<String>,
    /// `CPUWeight`, 1–10000: share of CPU under contention.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_weight: Option<u64>,
    /// `TasksMax`: processes, i.e. backends plus Postgres's own workers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tasks_max: Option<u64>,
}

impl ResourceLimits {
    pub fn is_empty(&self) -> bool {
        self == &ResourceLimits::default()
    }

    /// These limits, with each one `over` sets replacing this one's.
    pub fn overlay(&self, over: &ResourceLimits) -> ResourceLimits {
        ResourceLimits {
            memory_max: over.memory_max.clone().or_else(|| self.memory_max.clone()),
            memory_high: over.memory_high.clone().or_else(|| self.memory_high.clone()),
            memory_swap_max: over.memory_swap_max.clone().or_else(|| self.memory_swap_max.clone()),
            cpu_quota: over.cpu_quota.clone().or_else(|| self.cpu_quota.clone()),
            cpu_weight: over.cpu_weight.or(self.cpu_weight),
            tasks_max: over.tasks_max.or(self.tasks_max),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateInstanceRequest {
    /// Template name; the daemon's `default_template` if omitted.
    pub template: Option<String>,
    /// Instance name; generated if omitted. Must match `^[a-z][a-z0-9_-]{0,39}$`.
    pub name: Option<String>,
    /// TTL in seconds; the daemon's `default_ttl_secs` if omitted. `0` means no expiry.
    pub ttl_secs: Option<u64>,
    /// This instance's own resource limits, over the daemon's defaults for its template. Needs
    /// `[resources] enforcement = "systemd"`, and each value at most the daemon's
    /// `[resources.instance_max]`.
    #[serde(default, skip_serializing_if = "ResourceLimits::is_empty")]
    pub resources: ResourceLimits,
}

/// `PUT /v1/instances/{name}/resources`: replace the instance's own limits.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetResourcesRequest {
    /// The instance's own limits, replacing all of its previous ones; `{}` leaves only the
    /// daemon's defaults for its template.
    pub resources: ResourceLimits,
    /// Lower `memory_max` even below what the instance uses now (the kernel then reclaims, and
    /// OOM-kills a backend if it can't).
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefreshRequest {
    pub mode: RefreshMode,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtendRequest {
    /// New expiry, seconds from now; `0` clears it (no expiry).
    pub ttl_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Instance {
    pub name: String,
    pub status: InstanceStatus,
    pub template_name: String,
    pub template_id: Uuid,
    pub origin_template_id: Uuid,
    pub port: u16,
    /// `postgres://<app_role>:<password>@<advertise_host>:<port>/<app_database>`
    pub database_url: String,
    pub expires_at: Option<UnixSeconds>,
    pub created_at: UnixSeconds,
    /// Restarts by the supervisor since the instance was last stable.
    pub restart_attempts: u32,
    /// Why the instance is `failed` or `lost`.
    pub error: Option<String>,
    /// The instance's own resource limits (set at create or with `PUT .../resources`).
    #[serde(default)]
    pub resources: ResourceLimits,
    /// The limits its server runs with: the daemon's defaults for its template, overlaid with
    /// its own. Empty without `[resources] enforcement = "systemd"`.
    #[serde(default)]
    pub effective_resources: ResourceLimits,
    /// What its server is using, read from its scope's cgroup. Only while its server runs in
    /// a scope (`[resources] enforcement = "systemd"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<ResourceUsage>,
}

/// An instance's resource use, from its scope's cgroup. The counters count from when the
/// server last started: each start gets a new scope.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceUsage {
    /// Bytes of memory in use, page cache included (`memory.current`).
    pub memory_current: u64,
    /// The most memory used at once, in bytes (`memory.peak`; absent before Linux 5.19).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_peak: Option<u64>,
    /// Processes: the postmaster and its backends and workers (`pids.current`).
    pub tasks_current: u64,
    /// Processes killed by the OOM killer for reaching `memory_max`.
    pub oom_kills: u64,
    /// Times memory use reached `memory_max`.
    pub memory_max_events: u64,
    /// Times memory use went over `memory_high` and was throttled.
    pub memory_high_events: u64,
    /// CPU time used, in microseconds.
    pub cpu_usage_usec: u64,
    /// Scheduler periods in which `cpu_quota` held the server back.
    pub cpu_throttled_periods: u64,
    /// Time `cpu_quota` held the server back, in microseconds.
    pub cpu_throttled_usec: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Health {
    pub status: String,
    pub version: String,
}

/// Error body of every non-2xx response. `code` is stable and machine-readable (e.g.
/// `instance_not_found`); `message` is for people.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiError {
    pub code: String,
    pub message: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A misspelt field is an error rather than silently ignored (`ttl` would otherwise
    /// provision with the default TTL).
    #[test]
    fn requests_reject_unknown_fields() {
        let ok: CreateInstanceRequest = serde_json::from_str(r#"{"ttl_secs":3600}"#).unwrap();
        assert_eq!(ok.ttl_secs, Some(3600));
        assert!(serde_json::from_str::<CreateInstanceRequest>(r#"{"ttl":3600}"#).is_err());
        assert!(serde_json::from_str::<ExtendRequest>(r#"{"ttl_secs":1,"x":1}"#).is_err());
        assert!(serde_json::from_str::<RefreshRequest>(r#"{"mode":"latest","x":1}"#).is_err());
        let ok: ImportRequest = serde_json::from_str(r#"{"source":{"kind":"path","path":"a.dump"}}"#).unwrap();
        assert!(matches!(ok.source, ImportSource::Path { path } if path == "a.dump"));
        assert!(serde_json::from_str::<ImportRequest>(r#"{"source":{"kind":"path","path":"a","x":1}}"#).is_err());
        assert!(serde_json::from_str::<ImportRequest>(r#"{"source":{"kind":"path","path":"a"},"x":1}"#).is_err());
        let ok: CreateInstanceRequest = serde_json::from_str(r#"{"resources":{"memory_max":"1G"}}"#).unwrap();
        assert_eq!(ok.resources.memory_max.as_deref(), Some("1G"));
        assert!(serde_json::from_str::<CreateInstanceRequest>(r#"{"resources":{"memory":"1G"}}"#).is_err());
        let ok: SetResourcesRequest = serde_json::from_str(r#"{"resources":{}}"#).unwrap();
        assert!(ok.resources.is_empty() && !ok.force);
        assert!(serde_json::from_str::<SetResourcesRequest>(r#"{"resources":{},"x":1}"#).is_err());
    }

    #[test]
    fn limits_overlay_and_serialize_only_what_is_set() {
        let base = ResourceLimits { memory_max: Some("1G".into()), tasks_max: Some(100), ..Default::default() };
        let over = ResourceLimits { memory_max: Some("2G".into()), cpu_weight: Some(50), ..Default::default() };
        let both = base.overlay(&over);
        assert_eq!(both.memory_max.as_deref(), Some("2G"));
        assert_eq!((both.tasks_max, both.cpu_weight), (Some(100), Some(50)));
        assert_eq!(base.overlay(&ResourceLimits::default()), base);
        assert_eq!(serde_json::to_string(&base).unwrap(), r#"{"memory_max":"1G","tasks_max":100}"#);
        let req = CreateInstanceRequest { name: Some("a".into()), ..Default::default() };
        assert!(!serde_json::to_string(&req).unwrap().contains("resources"));
    }
}
