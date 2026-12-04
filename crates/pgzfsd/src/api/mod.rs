//! HTTP API (DESIGN.md §6). Milestone M4: axum router served on the Unix socket and, optionally,
//! a TCP listener that requires a bearer token (see [`auth`]).
//!
//! ```text
//! POST   /v1/templates/{name}/imports   GET /v1/imports/{job_id}   GET /v1/templates[/{name}]
//! POST   /v1/instances                  GET /v1/instances[/{name}]
//! POST   /v1/instances/{name}/refresh   POST /v1/instances/{name}/extend
//! DELETE /v1/instances/{name}           GET /healthz
//! ```

pub mod auth;
