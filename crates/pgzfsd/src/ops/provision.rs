//! Provision (DESIGN.md §4 Provision).
//!
//! The instance lock is taken before the row is inserted, so nothing (a destroy, say) can act on
//! the row between its insert and the clone. Reading `template_heads` and inserting the row
//! happen in one transaction, so GC can never remove a template from under a provision.

use pgzfs_types::{CreateInstanceRequest, InstanceStatus};
use uuid::Uuid;

use crate::daemon::Daemon;
use crate::state::{InstanceRecord, Limits, NewInstance};
use crate::zfs::Zfs;
use crate::{names, ports, Error, Result};

/// Attempts at finding an unused generated name before giving up.
const NAME_ATTEMPTS: usize = 5;

#[derive(Debug, Clone)]
pub struct Provisioned {
    pub instance: InstanceRecord,
    pub database_url: String,
}

impl<Z: Zfs> Daemon<Z> {
    pub async fn provision(&self, req: &CreateInstanceRequest) -> Result<Provisioned> {
        let template_name = req
            .template
            .clone()
            .or_else(|| self.cfg.default_template.clone())
            .ok_or_else(|| Error::NoTemplate("(none given and no default_template configured)".into()))?;
        names::validate_name(&template_name)?;
        if let Some(name) = &req.name {
            names::validate_name(name)?;
        }
        let ttl = req.ttl_secs.or(self.cfg.default_ttl_secs).filter(|t| *t > 0);
        let _slot = self.provision_slots.acquire().await.expect("semaphore never closed");

        let probe_tcp = !self.cfg.instance_listen_addresses.trim().is_empty();
        let port_usable = |port: u16| !probe_tcp || ports::tcp_port_free(port);
        let limits = Limits {
            port_range: self.cfg.port_range.range(),
            max_instances: self.cfg.max_instances,
            port_usable: &port_usable,
        };

        for attempt in 1..=NAME_ATTEMPTS {
            let name = req.name.clone().unwrap_or_else(|| names::generate_instance_name(&template_name));
            let _lock = self.instance_locks.lock(&name).await;
            let now = self.now();
            let new = NewInstance {
                id: Uuid::new_v4(),
                name: name.clone(),
                template_name: template_name.clone(),
                password: names::generate_password(),
                expires_at: ttl.map(|t| now.saturating_add(t as i64)),
                created_at: now,
            };
            match self.state.create_instance(&new, &limits) {
                Ok(inst) => return self.finish_provision(inst).await,
                Err(Error::InstanceExists(_)) if req.name.is_none() && attempt < NAME_ATTEMPTS => continue,
                Err(e) => return Err(e),
            }
        }
        unreachable!("the last attempt returns")
    }

    /// Clone and start a freshly inserted `provisioning` row. On failure the row is deleted if
    /// everything was cleaned up; otherwise it is kept as `failed`, so `destroy` can retry the
    /// cleanup (deleting it would strand a dataset no command could reach). The caller holds the
    /// instance lock.
    async fn finish_provision(&self, inst: InstanceRecord) -> Result<Provisioned> {
        let template = self
            .state
            .template(inst.template_id)?
            .ok_or_else(|| Error::State(format!("template {} vanished", inst.template_id)))?;
        tracing::info!(instance = %inst.name, template = %template.id, port = inst.port, "provisioning");
        if let Err(failure) = self.clone_and_start(&inst, &template).await {
            let recorded = match &failure.cleanup_error {
                None => self.state.delete_instance(&inst.name).map(drop),
                Some(ce) => self.state.set_instance_status(
                    &inst.name,
                    InstanceStatus::Failed,
                    Some(&format!("provision failed: {}; cleanup failed: {ce}", failure.error)),
                ),
            };
            if let Err(se) = recorded {
                tracing::error!(instance = %inst.name, error = %se, "could not record failed provision");
            }
            return Err(failure.error);
        }
        self.state.set_instance_status(&inst.name, InstanceStatus::Ready, None)?;
        let instance = self.state.instance(&inst.name)?.expect("row exists under our lock");
        let database_url = self.database_url(&instance);
        Ok(Provisioned { instance, database_url })
    }
}
