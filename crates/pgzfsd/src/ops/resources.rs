//! Changing an instance's own resource limits (DESIGN.md §1, *Resource limits*).
//!
//! Validate → write the row → apply to the running scope with `systemctl set-property
//! --runtime`. The row comes first: every start creates the scope from it, so if the daemon stops
//! before the live change (or the change fails), the next start of the server applies it. No
//! intent state is needed beyond the row itself.

use crate::daemon::Daemon;
use crate::ops::clone_start::OwnDataset;
use crate::resources::{self, Limits};
use crate::state::InstanceRecord;
use crate::zfs::Zfs;
use crate::{names, Error, Result};

impl<Z: Zfs> Daemon<Z> {
    /// Replace `name`'s own limits with `own` and apply the result to its running server at
    /// once, without a restart. Lowering `memory_max` below what the server uses now is refused
    /// unless `force`.
    pub async fn set_resources(&self, name: &str, own: &Limits, force: bool) -> Result<InstanceRecord> {
        names::validate_name(name)?;
        let _lock = self.instance_locks.lock(name).await;
        let inst = self.state.instance(name)?.ok_or_else(|| Error::InstanceNotFound(name.to_owned()))?;
        self.cfg.resources.check_own(&inst.template_name, own, &self.cfg.instance_profile)?;
        let updated = InstanceRecord { resources: own.clone(), ..inst };
        let effective = self.effective_resources(&updated);

        // The server, if it runs inside its scope. Elsewhere (stopped, or started before
        // enforcement) the new limits apply at its next start.
        let confined = match (&self.systemd, self.own_dataset(&updated).await?) {
            (Some(_), OwnDataset::Present { mountpoint: Some(mp), mounted: true }) => {
                self.cluster_at(&mp).running_pid()?.filter(|pid| {
                    resources::unit_of(*pid).as_deref() == Some(resources::instance_scope_unit(name).as_str())
                })
            }
            _ => None,
        };
        if let (Some(pid), Some(max), false) = (confined, &effective.memory_max, force) {
            if let (Some(current), Some(max_bytes)) = (resources::memory_current(pid), resources::parse_memory(max)) {
                if max_bytes < current {
                    return Err(Error::InvalidResources(format!(
                        "memory_max = {max} is below the {current} bytes instance {name} uses now; the kernel would \
                         reclaim and then OOM-kill backends to get there (pass force to do it anyway)"
                    )));
                }
            }
        }

        self.state.set_instance_resources(name, own)?;
        if confined.is_some() {
            let unit = resources::instance_scope_unit(name);
            resources::set_properties(&unit, &resources::live_properties(&effective)).await.map_err(|e| {
                Error::Systemd(format!(
                    "limits saved, but not applied to the running server ({e}); its next start applies them"
                ))
            })?;
            tracing::info!(instance = %name, ?effective, "resource limits applied");
        } else {
            tracing::info!(instance = %name, ?effective, "resource limits saved; they apply at the next start");
        }
        Ok(self.state.instance(name)?.expect("row exists under our lock"))
    }
}
