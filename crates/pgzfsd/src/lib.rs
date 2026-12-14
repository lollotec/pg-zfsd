//! pg-zfsd: provisions isolated PostgreSQL instances from ZFS clones of imported template
//! databases. The architecture is described in docs/DESIGN.md; module docs reference its sections.

pub mod api;
pub mod config;
pub mod daemon;
pub mod error;
pub mod locks;
pub mod names;
pub mod ops;
pub mod pg;
pub mod ports;
pub mod procfs;
pub mod resources;
pub mod state;
pub mod supervisor;
pub mod systemd;
pub mod zfs;

pub use error::{Error, Result};
