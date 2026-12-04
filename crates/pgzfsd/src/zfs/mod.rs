//! ZFS access behind a trait (DESIGN.md §2, §8). `CliZfs` shells out to `zfs -H -p`; `FakeZfs`
//! emulates datasets with plain directories so the whole lifecycle can be tested without ZFS.

pub mod cli;
pub mod fake;

use std::collections::BTreeMap;
use std::future::Future;
use std::path::PathBuf;

use crate::Result;

/// ZFS user properties set on every managed dataset.
pub mod props {
    pub const KIND: &str = "pgzfsd:kind";
    pub const ID: &str = "pgzfsd:id";
    pub const TEMPLATE: &str = "pgzfsd:template";
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatasetInfo {
    pub name: String,
    pub mounted: bool,
    pub mountpoint: Option<PathBuf>,
    /// Values of the `pgzfsd:*` user properties; absent when not set locally.
    pub user_props: BTreeMap<String, String>,
}

/// Dataset operations the daemon needs. All take full dataset names (`pool/pgzfsd/instances/x`).
/// Operations on a missing dataset or snapshot fail with [`crate::Error::DatasetNotFound`]
/// (except `destroy_recursive`, where it is a no-op).
pub trait Zfs: Send + Sync {
    fn create(
        &self,
        dataset: &str,
        props: &BTreeMap<String, String>,
    ) -> impl Future<Output = Result<()>> + Send;

    fn snapshot(&self, snapshot: &str) -> impl Future<Output = Result<()>> + Send;

    fn clone_snapshot(
        &self,
        snapshot: &str,
        target: &str,
        props: &BTreeMap<String, String>,
    ) -> impl Future<Output = Result<()>> + Send;

    /// `zfs destroy -r`. Destroying a dataset that does not exist is not an error.
    fn destroy_recursive(&self, dataset: &str) -> impl Future<Output = Result<()>> + Send;

    fn set(&self, dataset: &str, prop: &str, value: &str) -> impl Future<Output = Result<()>> + Send;

    fn mount(&self, dataset: &str) -> impl Future<Output = Result<()>> + Send;

    /// Filesystems at or below `root`.
    fn list(&self, root: &str) -> impl Future<Output = Result<Vec<DatasetInfo>>> + Send;

    /// Names of clones depending on `snapshot` (the `clones` property).
    fn clones_of(&self, snapshot: &str) -> impl Future<Output = Result<Vec<String>>> + Send;

    fn mountpoint(&self, dataset: &str) -> impl Future<Output = Result<PathBuf>> + Send;
}

/// Runtime-selected backend. `Zfs` is not dyn-compatible (`impl Future` methods), so the daemon
/// dispatches through this enum instead of `Box<dyn Zfs>`.
#[derive(Debug, Clone)]
pub enum AnyZfs {
    Cli(cli::CliZfs),
    Fake(fake::FakeZfs),
}

macro_rules! delegate {
    ($self:ident, $z:ident => $call:expr) => {
        match $self {
            AnyZfs::Cli($z) => $call.await,
            AnyZfs::Fake($z) => $call.await,
        }
    };
}

impl Zfs for AnyZfs {
    async fn create(&self, dataset: &str, props: &BTreeMap<String, String>) -> Result<()> {
        delegate!(self, z => z.create(dataset, props))
    }
    async fn snapshot(&self, snapshot: &str) -> Result<()> {
        delegate!(self, z => z.snapshot(snapshot))
    }
    async fn clone_snapshot(&self, snapshot: &str, target: &str, props: &BTreeMap<String, String>) -> Result<()> {
        delegate!(self, z => z.clone_snapshot(snapshot, target, props))
    }
    async fn destroy_recursive(&self, dataset: &str) -> Result<()> {
        delegate!(self, z => z.destroy_recursive(dataset))
    }
    async fn set(&self, dataset: &str, prop: &str, value: &str) -> Result<()> {
        delegate!(self, z => z.set(dataset, prop, value))
    }
    async fn mount(&self, dataset: &str) -> Result<()> {
        delegate!(self, z => z.mount(dataset))
    }
    async fn list(&self, root: &str) -> Result<Vec<DatasetInfo>> {
        delegate!(self, z => z.list(root))
    }
    async fn clones_of(&self, snapshot: &str) -> Result<Vec<String>> {
        delegate!(self, z => z.clones_of(snapshot))
    }
    async fn mountpoint(&self, dataset: &str) -> Result<PathBuf> {
        delegate!(self, z => z.mountpoint(dataset))
    }
}
