//! Lifecycle operations (DESIGN.md §4, §5). Each is idempotent and runs under the appropriate
//! lock from [`crate::locks`].

pub mod clone_start;
pub mod destroy;
pub mod gc;
pub mod import;
pub mod provision;
pub mod reaper;
pub mod reconcile;
pub mod refresh;
pub mod resources;
pub mod restart;
