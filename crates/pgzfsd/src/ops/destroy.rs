//! Destroy (DESIGN.md §4 Destroy): record intent, stop (fast → immediate → SIGKILL),
//! `zfs destroy -r`, delete the row. Works on rows in any state, including ones left in
//! `provisioning` or `destroying` by a crash. Template GC is triggered from M3 on.

use pgzfs_types::InstanceStatus;

use crate::daemon::Daemon;
use crate::pg::cluster::StopMode;
use crate::zfs::Zfs;
use crate::{names, Error, Result};

impl<Z: Zfs> Daemon<Z> {
    pub async fn destroy(&self, name: &str) -> Result<()> {
        names::validate_name(name)?;
        let _lock = self.instance_locks.lock(name).await;
        if self.state.instance(name)?.is_none() {
            return Err(Error::InstanceNotFound(name.to_owned()));
        }
        self.state.set_instance_status(name, InstanceStatus::Destroying, None)?;
        self.stop_and_destroy_dataset(name, StopMode::Fast).await?;
        self.state.delete_instance(name)?;
        tracing::info!(instance = %name, "destroyed");
        Ok(())
    }
}
