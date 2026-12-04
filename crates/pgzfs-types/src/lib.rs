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
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum ImportSource {
    /// A `pg_dump -Fc`/`-Fd` dump on the daemon host, under the configured `import_dir`.
    Path { path: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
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
    pub status: JobStatus,
    pub error: Option<String>,
    pub log_tail: Vec<String>,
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
    /// Number of instances referencing this template (current or origin).
    pub instance_refs: u32,
    pub created_at: UnixSeconds,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CreateInstanceRequest {
    /// Template name; the daemon's `default_template` if omitted.
    pub template: Option<String>,
    /// Instance name; generated if omitted. Must match `^[a-z][a-z0-9-]{0,39}$`.
    pub name: Option<String>,
    /// TTL in seconds; the daemon's `default_ttl` if omitted. `0` means no expiry.
    pub ttl_secs: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RefreshRequest {
    pub mode: RefreshMode,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtendRequest {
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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiError {
    pub code: String,
    pub message: String,
}
