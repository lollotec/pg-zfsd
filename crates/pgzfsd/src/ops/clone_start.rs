//! Shared by provision, both refresh modes, the supervisor and reconciliation (DESIGN.md §4):
//! clone a template's `@ready` snapshot into the instance dataset, start the postmaster with
//! per-instance `-c` settings and set the app role's password; and the reverse.
//!
//! An instance row's dataset is found by name *and* its `pgzfsd:id` tag ([`Daemon::own_dataset`]):
//! a dataset of the right name with another (or no) tag is somebody else's, and nothing here
//! starts, stops or destroys it.

use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::daemon::Daemon;
use crate::pg::cluster::{Cluster, StopMode};
use crate::pg::settings;
use crate::pg::sql::{quote_ident, quote_literal};
use crate::state::{InstanceRecord, TemplateRecord};
use crate::zfs::{props, DatasetInfo, Zfs};
use crate::{Error, Result};

/// Why [`Daemon::clone_and_start`] failed, and whether everything it created is gone again.
#[derive(Debug)]
pub(crate) struct StartFailure {
    pub error: Error,
    /// `Some` when undoing the clone failed too: a dataset (and maybe a server) is left behind,
    /// so the instance row must stay for a later destroy to retry.
    /// Boxed: two `Error`s would make every `Result` carrying this one large.
    pub cleanup_error: Option<Box<Error>>,
}

impl From<Error> for StartFailure {
    fn from(error: Error) -> Self {
        Self { error, cleanup_error: None }
    }
}

/// What is at an instance row's dataset name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnDataset {
    /// No dataset of that name.
    Missing,
    /// A dataset of that name whose `pgzfsd:id` is not the row's: not ours to touch.
    Foreign,
    /// The row's dataset. `mountpoint` is `None` for `mountpoint=none|legacy`.
    Present { mountpoint: Option<PathBuf>, mounted: bool },
}

impl OwnDataset {
    /// Classify the listed entry (if any) at `inst`'s dataset name.
    pub fn of(inst: &InstanceRecord, info: Option<DatasetInfo>) -> Self {
        match info {
            None => Self::Missing,
            Some(info) if info.user_props.get(props::ID) != Some(&inst.id.to_string()) => Self::Foreign,
            Some(info) => Self::Present { mountpoint: info.mountpoint, mounted: info.mounted },
        }
    }
}

impl<Z: Zfs> Daemon<Z> {
    /// Look up `inst`'s dataset, checking its `pgzfsd:id` tag.
    pub async fn own_dataset(&self, inst: &InstanceRecord) -> Result<OwnDataset> {
        let dataset = self.instance_dataset(&inst.name);
        let list = match self.zfs.list(&dataset).await {
            Ok(list) => list,
            Err(Error::DatasetNotFound(_)) => return Ok(OwnDataset::Missing),
            Err(e) => return Err(e),
        };
        Ok(OwnDataset::of(inst, list.into_iter().find(|d| d.name == dataset)))
    }

    /// `dataset`'s mountpoint, provided it is mounted. An unmounted dataset gets one
    /// `zfs mount`; a bare mountpoint directory is never returned (anything written there would
    /// be hidden by, or block, the real mount).
    pub(crate) async fn mounted_mountpoint(&self, dataset: &str) -> Result<PathBuf> {
        let mut tried_mount = false;
        loop {
            let info = self.dataset_info(dataset).await?.ok_or_else(|| Error::DatasetNotFound(dataset.to_owned()))?;
            match (info.mountpoint, info.mounted) {
                (None, _) => return Err(Error::Zfs(format!("{dataset} has no mountpoint"))),
                (Some(mp), true) => return Ok(mp),
                (Some(_), false) if !tried_mount => {
                    tried_mount = true;
                    tracing::warn!(%dataset, "dataset not mounted; mounting");
                    if let Err(e) = self.zfs.mount(dataset).await {
                        return Err(Error::Zfs(format!("{dataset} is not mounted, and mounting failed: {e}")));
                    }
                }
                (Some(_), false) => return Err(Error::Zfs(format!("{dataset} is still not mounted after zfs mount"))),
            }
        }
    }

    /// Check that `template` can be cloned now: binaries of its major version and a `@ready`
    /// snapshot. Callers validate before destroying anything.
    pub(crate) async fn check_clonable(&self, template: &TemplateRecord) -> Result<()> {
        if template.pg_major != self.bins.major {
            return Err(Error::PgMajorMismatch { template: template.pg_major, binaries: self.bins.major });
        }
        self.zfs.clones_of(&template.snapshot).await.map(drop)
    }

    /// Clone `template` into `inst`'s dataset (which must not exist: provision clears leftovers
    /// first) and start it. On failure, undoes only what this call created: if the clone itself
    /// fails (for example because a dataset of that name already exists), nothing is destroyed.
    pub(crate) async fn clone_and_start(
        &self,
        inst: &InstanceRecord,
        template: &TemplateRecord,
    ) -> std::result::Result<(), StartFailure> {
        if template.pg_major != self.bins.major {
            return Err(Error::PgMajorMismatch { template: template.pg_major, binaries: self.bins.major }.into());
        }
        let dataset = self.instance_dataset(&inst.name);
        let mut dataset_props = BTreeMap::from([
            (props::KIND.to_owned(), "instance".to_owned()),
            (props::ID.to_owned(), inst.id.to_string()),
            (props::TEMPLATE.to_owned(), inst.template_name.clone()),
        ]);
        if let Some(quota) = &self.cfg.instance_refquota {
            dataset_props.insert("refquota".into(), quota.clone());
        }
        self.zfs.clone_snapshot(&template.snapshot, &dataset, &dataset_props).await?;

        let Err(error) = self.start_instance(inst).await else {
            return Ok(());
        };
        tracing::warn!(instance = %inst.name, %error, "start failed; destroying the new clone");
        let cleanup_error = self.stop_and_destroy_own(inst, StopMode::Immediate).await.err().map(Box::new);
        if let Some(ce) = &cleanup_error {
            tracing::error!(instance = %inst.name, error = %ce, "cleanup of failed clone failed");
        }
        Err(StartFailure { error, cleanup_error })
    }

    /// The cluster in `inst`'s dataset, provided it is ours and mounted. An unmounted dataset
    /// gets one `zfs mount`. Never returns a bare mountpoint directory: writing fix-ups there
    /// would put files under the mountpoint, which can block the real mount later.
    pub(crate) async fn mounted_cluster(&self, inst: &InstanceRecord) -> Result<Cluster> {
        let dataset = self.instance_dataset(&inst.name);
        let mut tried_mount = false;
        loop {
            match self.own_dataset(inst).await? {
                OwnDataset::Missing => return Err(Error::DatasetNotFound(dataset)),
                OwnDataset::Foreign => {
                    return Err(Error::InvalidState(format!("{dataset} does not belong to instance {}", inst.name)))
                }
                OwnDataset::Present { mountpoint: Some(mp), mounted: true } => return Ok(self.cluster_at(&mp)),
                OwnDataset::Present { mountpoint: None, .. } => {
                    return Err(Error::Zfs(format!("{dataset} has no mountpoint")))
                }
                OwnDataset::Present { mounted: false, .. } if !tried_mount => {
                    tried_mount = true;
                    tracing::warn!(%dataset, "dataset not mounted; mounting");
                    if let Err(e) = self.zfs.mount(&dataset).await {
                        return Err(Error::Zfs(format!("{dataset} is not mounted, and mounting failed: {e}")));
                    }
                }
                OwnDataset::Present { mounted: false, .. } => {
                    return Err(Error::Zfs(format!("{dataset} is still not mounted after zfs mount")))
                }
            }
        }
    }

    /// Start `inst`'s server in its existing dataset and set the app role's password. Used for
    /// fresh clones, restarts and host reboots alike. Leftovers of a previous server (backends
    /// can outlive a killed postmaster) are stopped first, so they can't block the start.
    pub(crate) async fn start_instance(&self, inst: &InstanceRecord) -> Result<()> {
        let cluster = self.mounted_cluster(inst).await?;
        cluster.stop(StopMode::Immediate, self.stop_timeout()).await?;
        cluster.prepare(&self.hba(), &self.ident())?;
        let settings = settings::instance_settings(
            inst.port,
            &cluster.layout.run_dir(),
            &cluster.layout.conf_dir(),
            &self.cfg.instance_listen_addresses,
            &self.cfg.instance_profile,
        );
        cluster.start_in(&settings, self.start_timeout(), self.instance_scope(inst).as_ref()).await?;
        // A new scope: its OOM kills count from zero, and the supervisor reports each one.
        self.seen_oom_kills(&inst.name, Some(0));

        // Send a SCRAM verifier, not the password: the plaintext never reaches the server (or
        // its logs).
        let verifier = postgres_protocol::password::scram_sha_256(inst.password.as_bytes());
        let set_password = async {
            let client = cluster.connect(inst.port, "postgres").await?;
            client
                .batch_execute(&format!(
                    "ALTER ROLE {} PASSWORD {}",
                    quote_ident(&self.cfg.app_role),
                    quote_literal(&verifier)
                ))
                .await?;
            Ok::<_, Error>(())
        };
        if let Err(e) = set_password.await {
            // Err from here means "not running", as for Cluster::start.
            let _ = cluster.stop(StopMode::Immediate, self.stop_timeout()).await;
            return Err(e);
        }
        Ok(())
    }

    /// Stop `inst`'s server and any leftover tools in its dataset, then destroy the dataset.
    /// Idempotent: a missing dataset is already destroyed, and a foreign one is not ours, so
    /// both count as done.
    pub(crate) async fn stop_and_destroy_own(&self, inst: &InstanceRecord, mode: StopMode) -> Result<()> {
        let dataset = self.instance_dataset(&inst.name);
        match self.own_dataset(inst).await? {
            OwnDataset::Missing => Ok(()),
            OwnDataset::Foreign => {
                tracing::warn!(%dataset, instance = %inst.name, "dataset is not this instance's; leaving it");
                Ok(())
            }
            OwnDataset::Present { mountpoint, mounted } => {
                if let (Some(mp), true) = (mountpoint, mounted) {
                    let cluster = self.cluster_at(&mp);
                    cluster.stop(mode, self.stop_timeout()).await?;
                    cluster.kill_tools().await?;
                }
                self.zfs.destroy_recursive(&dataset).await
            }
        }
    }
}
