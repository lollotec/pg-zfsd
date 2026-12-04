//! Startup reconciliation (DESIGN.md §5). Milestone M3.
//!
//! - templates `importing` → destroy dataset, mark `failed`
//! - instances `provisioning` → destroy dataset, delete row
//! - instances `refreshing` → redo from `pending_source`; `destroying` → finish
//! - `ready` with no dataset → `lost`; dataset not mounted after one `zfs mount` → `failed`
//! - adopt live postmasters; start those whose desired state is `running`
//! - tagged datasets without a row → orphans (warn, or destroy per `orphan_policy`)
