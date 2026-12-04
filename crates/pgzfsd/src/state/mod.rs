//! SQLite-backed state: the source of truth for metadata and secrets (DESIGN.md §3).
//! Milestone M1 adds `rusqlite` and implements this module.
//!
//! Every multi-step operation records its intent (status, `pending_source`) here before touching
//! ZFS or processes, so startup reconciliation can roll it forward or back.

/// Schema migrations, applied in order and tracked with `PRAGMA user_version`.
pub const MIGRATIONS: &[&str] = &[include_str!("migrations/0001_init.sql")];
