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

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateInstanceRequest {
    /// Template name; the daemon's `default_template` if omitted.
    pub template: Option<String>,
    /// Instance name; generated if omitted. Must match `^[a-z][a-z0-9_-]{0,39}$`.
    pub name: Option<String>,
    /// TTL in seconds; the daemon's `default_ttl_secs` if omitted. `0` means no expiry.
    pub ttl_secs: Option<u64>,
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
    }
}
