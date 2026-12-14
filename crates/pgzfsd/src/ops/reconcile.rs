//! Startup reconciliation (DESIGN.md §5): bring state and the world back in line after the
//! daemon stopped (crash, upgrade, host reboot). Runs once, before anything else is served.
//!
//! - templates `importing` → stop the import server and leftover tools, destroy, mark `failed`;
//!   `failed` ones whose dataset is still there → destroy it; `gc` ones are finished by GC
//! - instances `provisioning` → destroy, delete the row (the client never got an answer)
//! - `destroying` → finish; `refreshing` → redo from `pending_source`
//! - `ready`/`stopped`: no dataset of ours → `lost`; server running → adopt; otherwise, if it
//!   should run, hand it to the supervisor, which starts it on its first pass (without backoff)
//!   and retries with backoff and a cap like any other restart. Reconciliation itself starts
//!   nothing, so the API comes up without waiting for every instance after a host reboot, and
//!   a single failed start (a port briefly taken, a slow recovery) is retried rather than
//!   final. With instance scopes, an adopted server outside its scope is reported as
//!   `unconfined`: moving a running process tree into a new scope is not worth it for what is
//!   an upgrade one-off, and `pgzfs restart` confines it
//! - tagged datasets without a row are orphans: reported, and with `orphan_policy = "destroy"`
//!   destroyed (instances first, then templates), except when state has no rows at all, which
//!   more likely means the wrong `state_dir` than a world of orphans. Untagged datasets are
//!   never touched.

use std::collections::{BTreeMap, BTreeSet};

use pgzfs_types::{InstanceStatus, TemplateStatus};
use uuid::Uuid;

use crate::config::OrphanPolicy;
use crate::daemon::Daemon;
use crate::ops::clone_start::OwnDataset;
use crate::pg::cluster::StopMode;
use crate::resources;
use crate::state::{Desired, InstanceRecord};
use crate::zfs::{props, DatasetInfo, Zfs};
use crate::{Error, Result};

/// What reconciliation found and did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ReconcileReport {
    /// Imports interrupted by the restart, now `failed`.
    pub imports_failed: Vec<Uuid>,
    /// Failed templates whose leftover dataset was destroyed.
    pub templates_cleaned: Vec<Uuid>,
    pub provisions_undone: Vec<String>,
    pub destroys_finished: Vec<String>,
    pub refreshes_redone: Vec<String>,
    /// Servers found running and kept.
    pub adopted: Vec<String>,
    /// Adopted servers running outside their scope (started before `[resources] enforcement`
    /// was `systemd`), so without limits until restarted.
    pub unconfined: Vec<String>,
    /// Not running but should be: left to the supervisor to start.
    pub to_supervisor: Vec<String>,
    pub lost: Vec<String>,
    /// Interrupted refreshes that could not be redone: `(name, error)`; they are now `failed`.
    pub failed: Vec<(String, String)>,
    /// Tagged datasets with no matching row.
    pub orphans: Vec<String>,
    pub orphans_destroyed: Vec<String>,
    /// Datasets under the pool root that carry no (or unexpected) tags.
    pub unmanaged: Vec<String>,
    /// Steps that failed and will be retried at the next start (or by destroy).
    pub errors: Vec<String>,
}

impl<Z: Zfs> Daemon<Z> {
    pub async fn reconcile(&self) -> Result<ReconcileReport> {
        let mut report = ReconcileReport::default();
        self.reconcile_templates(&mut report).await?;
        for inst in self.state.instances()? {
            let _lock = self.instance_locks.lock(&inst.name).await;
            let Some(inst) = self.state.instance(&inst.name)? else { continue };
            if let Err(e) = self.reconcile_instance(&inst, &mut report).await {
                tracing::error!(instance = %inst.name, error = %e, "reconciling instance failed");
                report.errors.push(format!("instance {}: {e}", inst.name));
            }
        }
        self.reconcile_orphans(&mut report).await?;
        tracing::info!(?report, "reconciliation done");
        Ok(report)
    }

    async fn reconcile_templates(&self, report: &mut ReconcileReport) -> Result<()> {
        for t in self.state.templates(None)? {
            match t.status {
                TemplateStatus::Importing => {
                    tracing::warn!(template = %t.id, name = %t.name, "import interrupted by restart");
                    if let Err(e) = self.destroy_template_dataset(&t.dataset, t.id).await {
                        report.errors.push(format!("template {}: {e}", t.id));
                    }
                    self.state.fail_template(t.id, "interrupted: the daemon stopped during the import", self.now())?;
                    report.imports_failed.push(t.id);
                }
                TemplateStatus::Failed => {
                    if self.dataset_info(&t.dataset).await?.is_some() {
                        match self.destroy_template_dataset(&t.dataset, t.id).await {
                            Ok(()) => report.templates_cleaned.push(t.id),
                            Err(e) => report.errors.push(format!("template {}: {e}", t.id)),
                        }
                    }
                }
                TemplateStatus::Ready | TemplateStatus::Gc => {}
            }
        }
        Ok(())
    }

    async fn reconcile_instance(&self, inst: &InstanceRecord, report: &mut ReconcileReport) -> Result<()> {
        let name = &inst.name;
        match inst.status {
            InstanceStatus::Provisioning => {
                tracing::warn!(instance = %name, "provision interrupted by restart; undoing");
                self.stop_and_destroy_own(inst, StopMode::Immediate).await?;
                self.state.delete_instance(name)?;
                report.provisions_undone.push(name.clone());
            }
            InstanceStatus::Destroying => {
                self.destroy_locked(inst, StopMode::Fast).await?;
                report.destroys_finished.push(name.clone());
            }
            InstanceStatus::Refreshing => {
                let target = match inst.pending_source {
                    Some(id) => self.state.template(id)?,
                    None => None,
                };
                let checked = match &target {
                    Some(t) if t.status == TemplateStatus::Ready => self.check_clonable(t).await,
                    _ => Err(Error::InvalidState("its target template is gone".into())),
                };
                if let Err(e) = checked {
                    let error = format!("refresh interrupted and cannot be redone: {e}");
                    self.state.fail_refresh(name, &error)?;
                    report.failed.push((name.clone(), error));
                    return Ok(());
                }
                tracing::warn!(instance = %name, "refresh interrupted by restart; redoing");
                match self.redo_refresh(inst, target.as_ref().expect("checked")).await {
                    Ok(_) => report.refreshes_redone.push(name.clone()),
                    Err(e) => report.failed.push((name.clone(), e.to_string())),
                }
            }
            InstanceStatus::Ready | InstanceStatus::Stopped => {
                let alive = match self.own_dataset(inst).await? {
                    OwnDataset::Missing | OwnDataset::Foreign => {
                        let error = format!("dataset {} is missing", self.instance_dataset(name));
                        let from = [InstanceStatus::Ready, InstanceStatus::Stopped];
                        if self.state.transition(name, &from, InstanceStatus::Lost, Some(&error))? {
                            tracing::error!(instance = %name, %error, "instance lost");
                            report.lost.push(name.clone());
                        }
                        return Ok(());
                    }
                    OwnDataset::Present { mountpoint: Some(mp), mounted: true } => {
                        self.cluster_at(&mp).running_pid()?
                    }
                    OwnDataset::Present { .. } => None,
                };
                if let Some(pid) = alive {
                    tracing::info!(instance = %name, "adopting running server");
                    report.adopted.push(name.clone());
                    if let Some(scope) = self.instance_scope(name) {
                        let unit = resources::unit_of(pid);
                        if unit.as_deref() != Some(scope.unit.as_str()) {
                            tracing::warn!(
                                instance = %name,
                                unit = unit.as_deref().unwrap_or("unknown"),
                                "server runs outside its scope, without limits; `pgzfs restart` confines it"
                            );
                            report.unconfined.push(name.clone());
                        }
                    }
                } else if inst.desired == Desired::Running {
                    self.state.transition(name, &[InstanceStatus::Stopped], InstanceStatus::Ready, None)?;
                    self.hand_over(name);
                    tracing::info!(instance = %name, "not running; the supervisor will start it");
                    report.to_supervisor.push(name.clone());
                }
            }
            InstanceStatus::Failed | InstanceStatus::Lost => {}
        }
        Ok(())
    }

    async fn reconcile_orphans(&self, report: &mut ReconcileReport) -> Result<()> {
        let instances_ds = self.cfg.instances_dataset();
        let templates_ds = self.cfg.templates_dataset();
        let instance_ids: BTreeMap<String, String> =
            self.state.instances()?.into_iter().map(|i| (i.name, i.id.to_string())).collect();
        let templates = self.state.templates(None)?;
        let template_ids: BTreeSet<String> = templates.iter().map(|t| t.id.to_string()).collect();

        let mut orphan_instances = Vec::new();
        let mut orphan_templates = Vec::new();
        for info in self.zfs.list(&self.cfg.pool_root).await? {
            if [&self.cfg.pool_root, &instances_ds, &templates_ds].contains(&&info.name) {
                continue;
            }
            let kind = info.user_props.get(props::KIND).map(String::as_str);
            let id = info.user_props.get(props::ID);
            let (parent, leaf) = info.name.rsplit_once('/').unwrap_or(("", &info.name));
            match (kind, id) {
                (Some("instance"), Some(id)) if parent == instances_ds => {
                    if instance_ids.get(leaf) != Some(id) {
                        orphan_instances.push(info);
                    }
                }
                (Some("template"), Some(id)) if parent == templates_ds => {
                    if !(template_ids.contains(id) && leaf == id) {
                        orphan_templates.push(info);
                    }
                }
                _ => report.unmanaged.push(info.name),
            }
        }
        report.orphans = orphan_instances.iter().chain(&orphan_templates).map(|d| d.name.clone()).collect();
        if !report.orphans.is_empty() {
            tracing::warn!(orphans = ?report.orphans, "tagged datasets with no row in state");
        }
        if !report.unmanaged.is_empty() {
            tracing::info!(datasets = ?report.unmanaged, "datasets not managed by pgzfsd");
        }

        if self.cfg.orphan_policy != OrphanPolicy::Destroy || report.orphans.is_empty() {
            return Ok(());
        }
        if instance_ids.is_empty() && templates.is_empty() {
            tracing::error!(
                "orphan_policy is destroy, but state has no rows at all: not destroying anything \
                 (is state_dir right?)"
            );
            report.errors.push("orphans kept: state is empty".into());
            return Ok(());
        }
        // Instances first: they may be clones of orphan templates.
        for info in orphan_instances.iter().chain(&orphan_templates) {
            match self.stop_and_destroy_info(info).await {
                Ok(()) => {
                    tracing::warn!(dataset = %info.name, "orphan destroyed");
                    report.orphans_destroyed.push(info.name.clone());
                }
                Err(e) => report.errors.push(format!("orphan {}: {e}", info.name)),
            }
        }
        Ok(())
    }

    /// The dataset's entry, or `None` if it does not exist.
    pub(crate) async fn dataset_info(&self, dataset: &str) -> Result<Option<DatasetInfo>> {
        match self.zfs.list(dataset).await {
            Ok(list) => Ok(list.into_iter().find(|d| d.name == dataset)),
            Err(Error::DatasetNotFound(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Stop any server and OS-user tools in the dataset (if mounted), then destroy it.
    pub(crate) async fn stop_and_destroy_info(&self, info: &DatasetInfo) -> Result<()> {
        if let (Some(mp), true) = (&info.mountpoint, info.mounted) {
            let cluster = self.cluster_at(mp);
            cluster.stop(StopMode::Immediate, self.stop_timeout()).await?;
            cluster.kill_tools().await?;
        }
        self.zfs.destroy_recursive(&info.name).await
    }

    /// Destroy template `id`'s dataset, stopping whatever an import left running in it. A
    /// missing dataset is already destroyed; one tagged with another id is refused.
    pub(crate) async fn destroy_template_dataset(&self, dataset: &str, id: Uuid) -> Result<()> {
        let Some(info) = self.dataset_info(dataset).await? else { return Ok(()) };
        if info.user_props.get(props::ID) != Some(&id.to_string()) {
            return Err(Error::InvalidState(format!("{dataset} is not tagged as template {id}")));
        }
        self.stop_and_destroy_info(&info).await
    }
}
