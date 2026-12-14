//! Restart (DESIGN.md §4 Restart): stop an instance's server cleanly and start it again in the
//! same dataset, with the daemon's current `[instance_profile]`, listen addresses and HBA rules.
//! The data is kept, unlike refresh.
//!
//! Validate (restartable status, a mounted dataset of its own) → record intent (`ready`,
//! desired `running`, restart count 0) → fast stop → [`Daemon::start_instance`]. A rejected
//! restart changes nothing. One whose start fails leaves the instance `failed` with the reason;
//! the next restart (once the cause is fixed), a refresh or a destroy recovers it. Interrupted,
//! it leaves a `ready` instance whose server is down, which reconciliation hands to the
//! supervisor like any other, so no state of its own is needed.

use pgzfs_types::InstanceStatus;

use crate::daemon::Daemon;
use crate::pg::cluster::StopMode;
use crate::state::{restartable, InstanceRecord};
use crate::zfs::Zfs;
use crate::{names, Error, Result};

impl<Z: Zfs> Daemon<Z> {
    pub async fn restart(&self, name: &str) -> Result<InstanceRecord> {
        names::validate_name(name)?;
        let _lock = self.instance_locks.lock(name).await;
        let inst = self.state.instance(name)?.ok_or_else(|| Error::InstanceNotFound(name.to_owned()))?;
        restartable(&inst)?;
        let cluster = self.mounted_cluster(&inst).await.map_err(|e| match e {
            Error::DatasetNotFound(ds) => {
                Error::InvalidState(format!("instance {name} has no dataset ({ds}); refresh it instead"))
            }
            e => e,
        })?;
        let inst = self.state.begin_restart(name)?;
        self.health.lock().unwrap_or_else(|e| e.into_inner()).remove(name);
        tracing::info!(instance = %name, "restarting");

        let result = async {
            // A clean shutdown first: with the default profile (fsync=off) only that keeps the
            // data safe. start_instance then escalates on anything left over.
            cluster.stop(StopMode::Fast, self.stop_timeout()).await?;
            self.start_instance(&inst).await
        }
        .await;
        if let Err(e) = result {
            tracing::warn!(instance = %name, error = %e, "restart failed");
            let error = format!("restart failed: {e}");
            if let Err(se) = self.state.transition(name, &[InstanceStatus::Ready], InstanceStatus::Failed, Some(&error))
            {
                tracing::error!(instance = %name, error = %se, "could not record failed restart");
            }
            return Err(e);
        }
        tracing::info!(instance = %name, "restarted");
        Ok(self.state.instance(name)?.expect("row exists under our lock"))
    }
}
