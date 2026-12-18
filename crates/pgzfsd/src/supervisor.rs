//! Postmaster supervision and the daemon's background loops (DESIGN.md §1, §5).
//!
//! Liveness is polled, not watched: an instance is up when its `postmaster.pid` names a live
//! process whose cwd is the instance's `pgdata` ([`crate::pg::cluster::Cluster::running_pid`]).
//! That works the same for postmasters this daemon started and ones it adopted after a restart,
//! and needs no handle on the process. A failed connection is *not* taken as death: a server
//! at `max_connections`, or busy, refuses connections while perfectly alive.
//!
//! A dead instance is restarted after a backoff (`restart_backoff_base_ms`, doubling per
//! attempt, capped at 60 s), at most `max_restart_attempts` times; then it is marked `failed`
//! with the tail of its log, and only a refresh or destroy changes it. An instance that stays up
//! `restart_stable_secs` after a restart has its count reset. Attempts are persisted; the
//! timing is in memory, so after a daemon restart the clocks start again.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use pgzfs_types::InstanceStatus;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::daemon::Daemon;
use crate::ops::clone_start::OwnDataset;
use crate::ops::reconcile::ReconcileReport;
use crate::state::{Desired, InstanceRecord};
use crate::zfs::{DatasetInfo, Zfs};
use crate::Result;

/// Backoff before restart attempt `n` (1-based): `base`, 2×, 4×, ... capped at 64× and at 60s.
pub fn restart_backoff(attempt: u32, base: Duration) -> Duration {
    (base * (1u32 << attempt.saturating_sub(1).min(6))).min(Duration::from_secs(60))
}

/// In-memory restart timing for one instance.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Health {
    /// When the server was first seen dead since it was last seen up.
    dead_since: Option<Instant>,
    /// The supervisor's last restart attempt; after a daemon restart, when the instance was
    /// first seen up with attempts on record. Starts the stability clock.
    last_restart: Option<Instant>,
    /// Handed over by reconciliation: start without waiting out a backoff first.
    start_now: bool,
}

/// What one supervisor pass did, by instance name.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct HealthReport {
    pub restarted: Vec<String>,
    /// Dead, waiting out the backoff before the next attempt.
    pub waiting: Vec<String>,
    /// Out of restart attempts: now `failed`.
    pub gave_up: Vec<String>,
    pub lost: Vec<String>,
    /// Up long enough after a restart that the count was reset.
    pub stable: Vec<String>,
    /// Another operation held the instance lock.
    pub busy: Vec<String>,
    /// Up, with backends OOM-killed in its scope since the last pass.
    pub oom_killed: Vec<String>,
}

impl<Z: Zfs> Daemon<Z> {
    /// One supervisor pass over the `ready` instances that should be running. Instances whose
    /// lock is held (a refresh, say) are skipped rather than waited for.
    pub async fn check_health(&self) -> Result<HealthReport> {
        let mut report = HealthReport::default();
        let supervised = |i: &InstanceRecord| i.status == InstanceStatus::Ready && i.desired == Desired::Running;
        let instances: Vec<InstanceRecord> = self.state.instances()?.into_iter().filter(supervised).collect();
        if instances.is_empty() {
            return Ok(report);
        }
        // One `zfs` listing per pass, not one per instance. It is taken before the instance
        // locks, so it may be stale; check_one only trusts it for the healthy case.
        let listing: Option<HashMap<String, DatasetInfo>> = match self.zfs.list(&self.cfg.instances_dataset()).await {
            Ok(list) => Some(list.into_iter().map(|d| (d.name.clone(), d)).collect()),
            Err(e) => {
                tracing::warn!(error = %e, "listing instance datasets failed; checking one by one");
                None
            }
        };
        for inst in instances {
            let Some(_lock) = self.instance_locks.try_lock(&inst.name) else {
                report.busy.push(inst.name);
                continue;
            };
            // Re-read under the lock: it may have changed since the listing.
            let Some(inst) = self.state.instance(&inst.name)?.filter(supervised) else { continue };
            let listed =
                listing.as_ref().map(|l| OwnDataset::of(&inst, l.get(&self.instance_dataset(&inst.name)).cloned()));
            if let Err(e) = self.check_one(&inst, listed, &mut report).await {
                tracing::warn!(instance = %inst.name, error = %e, "health check failed");
            }
        }
        Ok(report)
    }

    /// `listed` is the instance's entry in this pass's listing, if there is one.
    async fn check_one(
        &self,
        inst: &InstanceRecord,
        listed: Option<OwnDataset>,
        report: &mut HealthReport,
    ) -> Result<()> {
        let name = &inst.name;
        let own = match listed {
            Some(own @ OwnDataset::Present { mountpoint: Some(_), mounted: true }) => own,
            // Anything else is acted on, so look again: the listing predates the lock, and an
            // operation that held it may have replaced the dataset since.
            _ => self.own_dataset(inst).await?,
        };
        let cluster = match own {
            OwnDataset::Missing | OwnDataset::Foreign => {
                let error = format!("dataset {} is missing", self.instance_dataset(name));
                if self.state.transition(name, &[InstanceStatus::Ready], InstanceStatus::Lost, Some(&error))? {
                    tracing::error!(instance = %name, %error, "instance lost");
                    report.lost.push(name.clone());
                }
                self.set_health(name, None);
                return Ok(());
            }
            OwnDataset::Present { mountpoint: Some(mp), mounted: true } => Some(self.cluster_at(&mp)),
            OwnDataset::Present { .. } => None,
        };
        let alive = match &cluster {
            Some(c) => c.running_pid()?.is_some(),
            None => false,
        };
        let now = Instant::now();
        let mut health = self.get_health(name);

        if alive {
            self.check_oom_kills(inst, report);
            health.dead_since = None;
            if inst.restart_attempts == 0 {
                self.set_health(name, None);
                return Ok(());
            }
            let since = *health.last_restart.get_or_insert(now);
            if now.duration_since(since) >= Duration::from_secs(self.cfg.restart_stable_secs) {
                self.state.reset_restart_attempts(name)?;
                tracing::info!(instance = %name, "stable again; restart count reset");
                report.stable.push(name.clone());
                self.set_health(name, None);
            } else {
                self.set_health(name, Some(health));
            }
            return Ok(());
        }

        if inst.restart_attempts >= self.cfg.max_restart_attempts {
            self.give_up(inst, cluster.as_ref().map(|c| c.log_tail(20)), report)?;
            return Ok(());
        }
        let dead_since = *health.dead_since.get_or_insert(now);
        let attempt = inst.restart_attempts + 1;
        let wait = restart_backoff(attempt, Duration::from_millis(self.cfg.restart_backoff_base_ms));
        if !health.start_now && now < health.last_restart.unwrap_or(dead_since) + wait {
            report.waiting.push(name.clone());
            self.set_health(name, Some(health));
            return Ok(());
        }

        let attempts = self.state.bump_restart_attempts(name)?;
        health.last_restart = Some(now);
        health.start_now = false;
        self.set_health(name, Some(health));
        tracing::warn!(instance = %name, attempt = attempts, "server is not running; restarting");
        match self.start_instance(inst).await {
            Ok(()) => {
                tracing::info!(instance = %name, "restarted");
                report.restarted.push(name.clone());
            }
            Err(e) => {
                tracing::warn!(instance = %name, attempt = attempts, error = %e, "restart failed");
                if attempts >= self.cfg.max_restart_attempts {
                    self.give_up(inst, Some(e.to_string()), report)?;
                }
            }
        }
        Ok(())
    }

    fn give_up(&self, inst: &InstanceRecord, detail: Option<String>, report: &mut HealthReport) -> Result<()> {
        let error = format!(
            "server stopped; gave up after {} restart attempts: {}",
            self.cfg.max_restart_attempts,
            detail.unwrap_or_else(|| "dataset not mounted".into())
        );
        if self.state.transition(&inst.name, &[InstanceStatus::Ready], InstanceStatus::Failed, Some(&error))? {
            tracing::error!(instance = %inst.name, %error, "instance failed");
            report.gave_up.push(inst.name.clone());
        }
        self.set_health(&inst.name, None);
        Ok(())
    }

    /// Warn about backends OOM-killed in `name`'s scope since the last look. Postgres restarts
    /// its backends itself, so this is only reported. The first look at a server this daemon
    /// didn't start (one adopted) only takes the count.
    fn check_oom_kills(&self, inst: &InstanceRecord, report: &mut HealthReport) {
        let name = &inst.name;
        let Some(usage) = self.systemd.as_ref().and_then(|_| crate::resources::instance_usage(name)) else {
            return;
        };
        let kills = usage.oom_kills;
        match self.seen_oom_kills(name, Some(kills)) {
            Some(seen) if kills > seen => {
                tracing::warn!(
                    instance = %name,
                    oom_kills = kills - seen,
                    memory_max = ?self.effective_resources(inst).memory_max,
                    "backends OOM-killed at the instance's memory_max; Postgres restarted them"
                );
                report.oom_killed.push(name.to_owned());
            }
            _ => {}
        }
    }

    /// Set (or with `None`, forget) the OOM kill count last seen for `name`; returns the one
    /// before.
    pub(crate) fn seen_oom_kills(&self, name: &str, kills: Option<u64>) -> Option<u64> {
        let mut map = self.oom_kills.lock().unwrap_or_else(|e| e.into_inner());
        match kills {
            Some(k) => map.insert(name.to_owned(), k),
            None => map.remove(name),
        }
    }

    /// Have the next pass start `name` (dead at daemon startup) without a backoff first.
    pub(crate) fn hand_over(&self, name: &str) {
        self.set_health(name, Some(Health { start_now: true, ..Health::default() }));
    }

    fn get_health(&self, name: &str) -> Health {
        self.health.lock().unwrap_or_else(|e| e.into_inner()).get(name).cloned().unwrap_or_default()
    }

    fn set_health(&self, name: &str, health: Option<Health>) {
        let mut map = self.health.lock().unwrap_or_else(|e| e.into_inner());
        match health {
            Some(h) => map.insert(name.to_owned(), h),
            None => map.remove(name),
        };
    }

    /// Startup recovery: [`Daemon::reconcile`], then a GC pass. Call once, before serving.
    pub async fn recover(&self) -> Result<ReconcileReport> {
        let report = self.reconcile().await?;
        self.gc_quietly().await;
        Ok(report)
    }
}

/// The reaper and supervisor loops. Stopping lets a pass in progress finish: operations are not
/// cancel-safe, so they are never aborted midway.
pub struct Background {
    stop: watch::Sender<bool>,
    handles: Vec<JoinHandle<()>>,
}

impl Background {
    /// Signal the loops to stop and wait for them.
    pub async fn shutdown(mut self) {
        let _ = self.stop.send(true);
        for h in std::mem::take(&mut self.handles) {
            let _ = h.await;
        }
    }
}

impl Drop for Background {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
    }
}

impl<Z: Zfs + 'static> Daemon<Z> {
    /// Start the TTL reaper and the supervisor.
    pub fn spawn_background(self: &Arc<Self>) -> Background {
        let (stop, rx) = watch::channel(false);
        let reaper = {
            let d = Arc::clone(self);
            every(Duration::from_secs(self.cfg.reap_interval_secs), rx.clone(), move || {
                let d = Arc::clone(&d);
                async move {
                    if let Err(e) = d.reap_expired().await {
                        tracing::warn!(error = %e, "reaper pass failed");
                    }
                }
            })
        };
        let supervisor = {
            let d = Arc::clone(self);
            every(Duration::from_secs(self.cfg.health_interval_secs), rx, move || {
                let d = Arc::clone(&d);
                async move {
                    if let Err(e) = d.check_health().await {
                        tracing::warn!(error = %e, "supervisor pass failed");
                    }
                }
            })
        };
        Background { stop, handles: vec![reaper, supervisor] }
    }
}

/// Run `pass` every `period` until `stop` turns true (or its sender goes away). Only the wait
/// between passes is interrupted.
fn every<F, Fut>(period: Duration, mut stop: watch::Receiver<bool>, mut pass: F) -> JoinHandle<()>
where
    F: FnMut() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(period.max(Duration::from_millis(100)));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                changed = stop.changed() => {
                    if changed.is_err() || *stop.borrow() {
                        return;
                    }
                    continue;
                }
            }
            if *stop.borrow() {
                return;
            }
            pass().await;
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_grows_and_caps() {
        let s = Duration::from_secs(1);
        assert_eq!(restart_backoff(1, s), Duration::from_secs(1));
        assert_eq!(restart_backoff(3, s), Duration::from_secs(4));
        assert_eq!(restart_backoff(20, s), Duration::from_secs(60));
        assert_eq!(restart_backoff(3, Duration::from_millis(10)), Duration::from_millis(40));
    }

    #[tokio::test]
    async fn loops_run_and_stop_between_passes() {
        let (stop, rx) = watch::channel(false);
        let count = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let c = Arc::clone(&count);
        let h = every(Duration::from_millis(100), rx, move || {
            let c = Arc::clone(&c);
            async move {
                c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        });
        tokio::time::sleep(Duration::from_millis(250)).await;
        stop.send(true).unwrap();
        h.await.unwrap();
        let n = count.load(std::sync::atomic::Ordering::SeqCst);
        assert!((2..=4).contains(&n), "{n}");
    }
}
