//! Client library and command line for the pg-zfsd API (DESIGN.md §6).

pub mod cli;
pub mod client;

pub use client::{Client, ClientError, Endpoint};
