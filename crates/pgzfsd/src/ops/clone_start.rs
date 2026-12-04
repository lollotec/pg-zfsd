//! Shared by provision and both refresh modes (DESIGN.md §4): clone a template's `@ready`
//! snapshot into the instance dataset, apply fix-ups, start the postmaster with per-instance
//! `-c` settings, and set the app role's password.

use std::collections::BTreeMap;

use crate::daemon::Daemon;
use crate::pg::cluster::StopMode;
use crate::pg::settings;
use crate::pg::sql::{quote_ident, quote_literal};
use crate::state::{InstanceRecord, TemplateRecord};
use crate::zfs::{props, Zfs};
use crate::{Error, Result};

/// Why [`Daemon::clone_and_start`] failed, and whether everything it created is gone again.
#[derive(Debug)]
pub(crate) struct StartFailure {
    pub error: Error,
    /// `Some` when undoing the clone failed too: a dataset (and maybe a server) is left behind,
    /// so the instance row must stay for a later destroy to retry.
    pub cleanup_error: Option<Error>,
}

impl From<Error> for StartFailure {
    fn from(error: Error) -> Self {
        Self { error, cleanup_error: None }
    }
}

impl<Z: Zfs> Daemon<Z> {
    /// Clone `template` into `inst`'s dataset (which must not exist) and start it. On failure,
    /// undoes only what this call created: if the clone itself fails (for example because a
    /// dataset of that name already exists), nothing is destroyed.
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

        let Err(error) = self.start_clone(inst, &dataset).await else {
            return Ok(());
        };
        tracing::warn!(instance = %inst.name, %error, "start failed; destroying the new clone");
        let cleanup_error = self.stop_and_destroy_dataset(&inst.name, StopMode::Immediate).await.err();
        if let Some(ce) = &cleanup_error {
            tracing::error!(instance = %inst.name, error = %ce, "cleanup of failed clone failed");
        }
        Err(StartFailure { error, cleanup_error })
    }

    async fn start_clone(&self, inst: &InstanceRecord, dataset: &str) -> Result<()> {
        let cluster = self.cluster_at(&self.zfs.mountpoint(dataset).await?);
        cluster.prepare(&self.hba(), &self.ident())?;
        let settings = settings::instance_settings(
            inst.port,
            &cluster.layout.run_dir(),
            &cluster.layout.conf_dir(),
            &self.cfg.instance_listen_addresses,
            &self.cfg.instance_profile,
        );
        cluster.start(&settings, self.start_timeout()).await?;

        // Send a SCRAM verifier, not the password: the plaintext never reaches the server (or
        // its logs).
        let verifier = postgres_protocol::password::scram_sha_256(inst.password.as_bytes());
        let client = cluster.connect(inst.port, "postgres").await?;
        client
            .batch_execute(&format!(
                "ALTER ROLE {} PASSWORD {}",
                quote_ident(&self.cfg.app_role),
                quote_literal(&verifier)
            ))
            .await?;
        Ok(())
    }

    /// Stop the instance's server (if any) and destroy its dataset. Idempotent: a missing
    /// dataset is already destroyed.
    pub(crate) async fn stop_and_destroy_dataset(&self, name: &str, mode: StopMode) -> Result<()> {
        let dataset = self.instance_dataset(name);
        match self.zfs.mountpoint(&dataset).await {
            Ok(mountpoint) => {
                self.cluster_at(&mountpoint).stop(mode, self.stop_timeout()).await?;
                self.zfs.destroy_recursive(&dataset).await
            }
            Err(Error::DatasetNotFound(_)) => Ok(()),
            Err(e) => Err(e),
        }
    }
}
