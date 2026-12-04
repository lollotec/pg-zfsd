//! Directory-backed ZFS emulation for tests and development on hosts without ZFS (milestone M1).
//!
//! Each dataset is a directory under `root` (named by its dataset path), snapshots are full copies
//! under `root/.snapshots/`, and clones copy the snapshot directory. Slow for large data, but it
//! gives the same observable semantics the daemon relies on: isolation, atomic snapshots of a
//! stopped cluster, `clones` tracking, and `destroy -r`.

use std::collections::BTreeMap;
use std::path::PathBuf;

use super::{DatasetInfo, Zfs};
use crate::{Error, Result};

#[derive(Debug, Clone)]
pub struct FakeZfs {
    pub root: PathBuf,
}

impl FakeZfs {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }
}

impl Zfs for FakeZfs {
    async fn create(&self, _dataset: &str, _props: &BTreeMap<String, String>) -> Result<()> {
        Err(Error::Unimplemented("FakeZfs::create"))
    }
    async fn snapshot(&self, _snapshot: &str) -> Result<()> {
        Err(Error::Unimplemented("FakeZfs::snapshot"))
    }
    async fn clone_snapshot(&self, _s: &str, _t: &str, _p: &BTreeMap<String, String>) -> Result<()> {
        Err(Error::Unimplemented("FakeZfs::clone_snapshot"))
    }
    async fn destroy_recursive(&self, _dataset: &str) -> Result<()> {
        Err(Error::Unimplemented("FakeZfs::destroy_recursive"))
    }
    async fn set(&self, _dataset: &str, _prop: &str, _value: &str) -> Result<()> {
        Err(Error::Unimplemented("FakeZfs::set"))
    }
    async fn mount(&self, _dataset: &str) -> Result<()> {
        Ok(())
    }
    async fn list(&self, _root: &str) -> Result<Vec<DatasetInfo>> {
        Err(Error::Unimplemented("FakeZfs::list"))
    }
    async fn clones_of(&self, _snapshot: &str) -> Result<Vec<String>> {
        Err(Error::Unimplemented("FakeZfs::clones_of"))
    }
    async fn mountpoint(&self, dataset: &str) -> Result<PathBuf> {
        Ok(self.root.join(dataset))
    }
}
