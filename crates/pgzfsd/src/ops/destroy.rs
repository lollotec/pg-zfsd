//! Destroy (DESIGN.md §4 Destroy): record intent, stop (fast → immediate → SIGKILL) and kill
//! leftover tools, `zfs destroy -r`, delete the row, then template GC. Works on rows in any
//! state, including ones left in `provisioning` or `destroying` by a crash.

use pgzfs_types::InstanceStatus;

use crate::daemon::Daemon;
use crate::pg::cluster::StopMode;
use crate::state::InstanceRecord;
use crate::zfs::Zfs;
use crate::{names, Error, Result};

impl<Z: Zfs> Daemon<Z> {
    pub async fn destroy(&self, name: &str) -> Result<()> {
        names::validate_name(name)?;
        {
            let _lock = self.instance_locks.lock(name).await;
            let inst = self.state.instance(name)?.ok_or_else(|| Error::InstanceNotFound(name.to_owned()))?;
            self.destroy_locked(&inst, StopMode::Fast).await?;
        }
        self.gc_quietly().await;
        Ok(())
    }

    /// Destroy with the instance lock already held.
    pub(crate) async fn destroy_locked(&self, inst: &InstanceRecord, mode: StopMode) -> Result<()> {
        self.state.set_instance_status(&inst.name, InstanceStatus::Destroying, None)?;
        self.stop_and_destroy_own(inst, mode).await?;
        self.state.delete_instance(&inst.name)?;
        self.health.lock().unwrap_or_else(|e| e.into_inner()).remove(&inst.name);
        self.seen_oom_kills(&inst.name, None);
        tracing::info!(instance = %inst.name, "destroyed");
        Ok(())
    }
}
