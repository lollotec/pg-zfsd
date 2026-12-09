//! Provision (DESIGN.md §4 Provision).
//!
//! The instance lock is taken before the row is inserted, so nothing (a destroy, say) can act on
//! the row between its insert and the clone. Reading `template_heads` and inserting the row
//! happen in one transaction, so GC can never remove a template from under a provision.
//!
//! Provisioning a named instance is idempotent: if an instance of that name already exists, its
//! details are returned (with `created: false`) and nothing else is done. The check is made under
//! the instance lock, so a concurrent provision of the same name is waited for, not reported
//! half-done.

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
    /// `false` if the instance already existed and was returned as is.
    pub created: bool,
}

impl<Z: Zfs> Daemon<Z> {
    pub async fn provision(&self, req: &CreateInstanceRequest) -> Result<Provisioned> {
        // An existing named instance is returned before the template is resolved or a provision
        // slot taken: the request's other fields don't matter for it.
        if let Some(name) = &req.name {
            names::validate_name(name)?;
            let _lock = self.instance_locks.lock(name).await;
            if let Some(existing) = self.existing(name)? {
                return Ok(existing);
            }
        }
        let template_name = req
            .template
            .clone()
            .or_else(|| self.cfg.default_template.clone())
            .ok_or_else(|| Error::NoTemplate("(none given and no default_template configured)".into()))?;
        names::validate_name(&template_name)?;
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
                // Created by someone else since the check above; we hold its lock now.
                Err(Error::InstanceExists(_)) if req.name.is_some() => {
                    return self.existing(&name)?.ok_or_else(|| Error::State(format!("instance {name:?} vanished")))
                }
                Err(Error::InstanceExists(_)) if attempt < NAME_ATTEMPTS => continue,
                Err(e) => return Err(e),
            }
        }
        unreachable!("the last attempt returns")
    }

    /// The instance named `name`, if it exists, as an already-provisioned result. The caller
    /// holds the instance lock, so the row is not mid-operation.
    fn existing(&self, name: &str) -> Result<Option<Provisioned>> {
        Ok(self.state.instance(name)?.map(|instance| {
            tracing::info!(instance = %instance.name, status = ?instance.status, "instance exists; returning it");
            let database_url = self.database_url(&instance);
            Provisioned { instance, database_url, created: false }
        }))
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
        Ok(Provisioned { instance, database_url, created: true })
    }
}
