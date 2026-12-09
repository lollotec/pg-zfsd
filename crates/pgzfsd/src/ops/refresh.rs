//! Refresh in `latest` or `origin` mode (DESIGN.md §4 Refresh).
//!
//! Validate (target template ready, its major version served, its snapshot present) → record
//! intent (`refreshing`, `pending_source`) → stop and destroy the clone → [`Daemon::clone_and_start`]
//! with the same port, password and name, so the `DATABASE_URL` is unchanged → `ready` → GC.
//!
//! A rejected refresh changes nothing. One that fails after the old clone is gone leaves the
//! instance `failed`; the next refresh (or a destroy) recovers it. Reconciliation redoes an
//! interrupted refresh with the same code ([`Daemon::redo_refresh`]).

use pgzfs_types::RefreshMode;

use crate::daemon::Daemon;
use crate::ops::provision::Provisioned;
use crate::pg::cluster::StopMode;
use crate::state::{InstanceRecord, TemplateRecord};
use crate::zfs::Zfs;
use crate::{names, Error, Result};

impl<Z: Zfs> Daemon<Z> {
    pub async fn refresh(&self, name: &str, mode: RefreshMode) -> Result<Provisioned> {
        names::validate_name(name)?;
        let refreshed = {
            let _lock = self.instance_locks.lock(name).await;
            let (_, target) = self.state.refresh_target(name, mode)?;
            self.check_clonable(&target).await?;
            let inst = self.state.begin_refresh(name, target.id)?;
            tracing::info!(instance = %name, ?mode, template = %target.id, "refreshing");
            self.redo_refresh(&inst, &target).await?
        };
        self.gc_quietly().await;
        let database_url = self.database_url(&refreshed);
        Ok(Provisioned { instance: refreshed, database_url, created: false })
    }

    /// Carry out a recorded refresh of `inst` (status `refreshing`) to `target`, its
    /// `pending_source`. The caller holds the instance lock.
    pub(crate) async fn redo_refresh(&self, inst: &InstanceRecord, target: &TemplateRecord) -> Result<InstanceRecord> {
        let result = async {
            self.stop_and_destroy_own(inst, StopMode::Fast).await?;
            self.health.lock().unwrap_or_else(|e| e.into_inner()).remove(&inst.name);
            self.clone_and_start(inst, target).await.map_err(|f| match f.cleanup_error {
                None => f.error,
                Some(ce) => Error::Zfs(format!("{}; cleanup failed: {ce}", f.error)),
            })?;
            self.state.finish_refresh(&inst.name)
        }
        .await;
        if let Err(e) = &result {
            tracing::warn!(instance = %inst.name, error = %e, "refresh failed");
            if let Err(se) = self.state.fail_refresh(&inst.name, &format!("refresh failed: {e}")) {
                tracing::error!(instance = %inst.name, error = %se, "could not record failed refresh");
            }
        }
        result
    }
}
