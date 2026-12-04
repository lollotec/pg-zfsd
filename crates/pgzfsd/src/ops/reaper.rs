//! TTL reaper (DESIGN.md §4): destroys instances past `expires_at`; `extend` pushes the expiry.
//!
//! The expiry is re-checked under the instance lock, which `extend` also takes, so an instance
//! extended after the reaper listed it survives. Instances busy with another operation are
//! skipped until the next pass.

use crate::daemon::Daemon;
use crate::pg::cluster::StopMode;
use crate::state::InstanceRecord;
use crate::zfs::Zfs;
use crate::{names, Error, Result};

impl<Z: Zfs> Daemon<Z> {
    /// Destroy every instance expired now. Returns their names.
    pub async fn reap_expired(&self) -> Result<Vec<String>> {
        self.reap_expired_at(self.now()).await
    }

    /// Destroy every instance whose `expires_at` is at or before `now`.
    pub async fn reap_expired_at(&self, now: i64) -> Result<Vec<String>> {
        let mut reaped = Vec::new();
        for name in self.state.expired(now)? {
            let Some(_lock) = self.instance_locks.try_lock(&name) else {
                tracing::debug!(instance = %name, "expired but busy; next pass");
                continue;
            };
            let Some(inst) = self.state.instance(&name)? else { continue };
            if !inst.expires_at.is_some_and(|at| at <= now) {
                continue;
            }
            tracing::info!(instance = %name, "expired; destroying");
            match self.destroy_locked(&inst, StopMode::Fast).await {
                Ok(()) => reaped.push(name),
                Err(e) => tracing::warn!(instance = %name, error = %e, "destroying expired instance failed"),
            }
        }
        if !reaped.is_empty() {
            self.gc_quietly().await;
        }
        Ok(reaped)
    }

    /// Set the instance to expire `ttl_secs` from now (also for one that had no TTL).
    pub async fn extend(&self, name: &str, ttl_secs: u64) -> Result<InstanceRecord> {
        names::validate_name(name)?;
        let _lock = self.instance_locks.lock(name).await;
        if self.state.instance(name)?.is_none() {
            return Err(Error::InstanceNotFound(name.to_owned()));
        }
        // As at create, a TTL of 0 means no expiry.
        let expires_at = (ttl_secs > 0).then(|| self.now().saturating_add(i64::try_from(ttl_secs).unwrap_or(i64::MAX)));
        self.state.set_expiry(name, expires_at)?;
        Ok(self.state.instance(name)?.expect("row exists under our lock"))
    }
}
