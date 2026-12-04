//! Refresh in `latest` or `origin` mode (DESIGN.md §4 Refresh). Milestone M3.
//!
//! Records `pending_source` first, then stop → destroy → `clone_start` with the same port,
//! password and name, so the instance's `DATABASE_URL` is unchanged. Also recovers `failed`
//! instances.
