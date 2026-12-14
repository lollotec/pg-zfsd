//! Provision (DESIGN.md §4 Provision).
//!
//! The instance lock is taken before the row is inserted, so nothing (a destroy, say) can act on
//! the row between its insert and the clone. Reading `template_heads` and inserting the row
//! happen in one transaction, so GC can never remove a template from under a provision.
//!
//! Provisioning a named instance is idempotent: if an instance of that name already exists, its
//! details are returned (with `created: false`) and nothing else is done. The lock is held from
//! that check to the end of the provision, so a concurrent provision of the same name waits for
//! this one to finish and then returns its instance, whatever its own request's other fields say.
//!
//! A dataset already at the new instance's name is a leftover when it carries `pgzfsd` instance
//! tags ([`Daemon::clear_leftover`]): it is destroyed and the provision goes on. An untagged one
//! is never touched, and the provision fails with [`Error::DatasetExists`].

use pgzfs_types::{CreateInstanceRequest, InstanceStatus};
use uuid::Uuid;

use crate::daemon::Daemon;
use crate::state::{InstanceRecord, Limits, NewInstance};
use crate::zfs::{props, Zfs};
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
        // A named create holds the name's lock throughout. An existing instance is returned before
        // the template is resolved or a provision slot taken (the request's other fields don't
        // matter for it), and a concurrent create of the same name waits here until this one has
        // finished, then finds its instance.
        let named = match &req.name {
            Some(name) => {
                names::validate_name(name)?;
                let lock = self.instance_locks.lock(name).await;
                if let Some(existing) = self.existing(name)? {
                    return Ok(existing);
                }
                Some((name.clone(), lock))
            }
            None => None,
        };
        let template_name = req
            .template
            .clone()
            .or_else(|| self.cfg.default_template.clone())
            .ok_or_else(|| Error::NoTemplate("(none given and no default_template configured)".into()))?;
        names::validate_name(&template_name)?;
        self.cfg.resources.check_own(&template_name, &req.resources, &self.cfg.instance_profile)?;
        let ttl = req.ttl_secs.or(self.cfg.default_ttl_secs).filter(|t| *t > 0);
        let _slot = self.provision_slots.acquire().await.expect("semaphore never closed");

        let probe_tcp = !self.cfg.instance_listen_addresses.trim().is_empty();
        let port_usable = |port: u16| !probe_tcp || ports::tcp_port_free(port);
        let limits = Limits {
            port_range: self.cfg.port_range.range(),
            max_instances: self.cfg.max_instances,
            port_usable: &port_usable,
        };
        let new_instance = |name: String| {
            let now = self.now();
            NewInstance {
                id: Uuid::new_v4(),
                name,
                template_name: template_name.clone(),
                password: names::generate_password(),
                expires_at: ttl.map(|t| now.saturating_add(t as i64)),
                created_at: now,
                resources: req.resources.clone(),
            }
        };

        if let Some((name, _lock)) = named {
            // We have held the lock since finding no such instance, so the insert can't collide.
            let inst = self.state.create_instance(&new_instance(name), &limits)?;
            return self.finish_provision(inst).await;
        }
        let mut collision = None;
        for _ in 0..NAME_ATTEMPTS {
            let name = names::generate_instance_name(&template_name);
            // Never wait for a generated name's lock while holding a provision slot: a named
            // create can hold its name's lock while it waits for a slot. A held name is taken.
            let Some(_lock) = self.instance_locks.try_lock(&name) else {
                collision = Some(Error::InstanceExists(name));
                continue;
            };
            match self.state.create_instance(&new_instance(name), &limits) {
                Ok(inst) => return self.finish_provision(inst).await,
                Err(e @ Error::InstanceExists(_)) => collision = Some(e),
                Err(e) => return Err(e),
            }
        }
        Err(collision.expect("NAME_ATTEMPTS > 0"))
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

    /// Clear any leftover at a freshly inserted `provisioning` row's dataset name, then clone and
    /// start it. On failure the row is deleted if everything was cleaned up; otherwise it is kept
    /// as `failed`, so `destroy` can retry the cleanup (deleting it would strand a dataset no
    /// command could reach). The caller holds the instance lock.
    async fn finish_provision(&self, inst: InstanceRecord) -> Result<Provisioned> {
        let template = self
            .state
            .template(inst.template_id)?
            .ok_or_else(|| Error::State(format!("template {} vanished", inst.template_id)))?;
        tracing::info!(instance = %inst.name, template = %template.id, port = inst.port, "provisioning");
        let started = match self.clear_leftover(&inst).await {
            Ok(()) => self.clone_and_start(&inst, &template).await,
            // Nothing of this attempt's exists yet, so there is nothing to clean up.
            Err(error) => Err(error.into()),
        };
        if let Err(failure) = started {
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

    /// Make way for `inst`'s new clone. A dataset already at its name is a leftover (of a
    /// provision whose cleanup was interrupted, say) when it is tagged as an instance: the caller
    /// holds the name's lock and has just inserted the only row of that name, so no live instance
    /// can own it, and it is destroyed like an orphan (DESIGN.md §5), its server and tools stopped
    /// first. A dataset without those tags is not pgzfsd's and is never touched.
    async fn clear_leftover(&self, inst: &InstanceRecord) -> Result<()> {
        let dataset = self.instance_dataset(&inst.name);
        let Some(info) = self.dataset_info(&dataset).await? else { return Ok(()) };
        let tagged = info.user_props.get(props::KIND).map(String::as_str) == Some("instance")
            && info.user_props.get(props::ID).is_some_and(|id| *id != inst.id.to_string());
        if !tagged {
            return Err(Error::DatasetExists(dataset));
        }
        tracing::warn!(instance = %inst.name, %dataset, "leftover dataset with no instance row; destroying it");
        self.stop_and_destroy_info(&info).await
    }
}
