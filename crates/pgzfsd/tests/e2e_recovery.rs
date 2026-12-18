//! End-to-end tests of refresh, template GC, the TTL reaper, startup reconciliation and the
//! supervisor (DESIGN.md §4, §5) with real PostgreSQL, on FakeZfs or (with PGZFSD_TEST_ZFS_PARENT) real ZFS. Crashes are simulated by
//! aborting operations at an injected pause and reopening the daemon, with servers left running
//! as `KillMode=process` leaves them. Run as root: `cargo test -p pgzfsd --features e2e`.
#![cfg(feature = "e2e")]

mod common;

use std::collections::BTreeMap;
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::env::*;
use common::*;
use pgzfs_types::{CreateInstanceRequest, InstanceStatus, RefreshMode, TemplateStatus};
use pgzfsd::supervisor::HealthReport;
use pgzfsd::zfs::{props, Zfs};
use pgzfsd::Error;
use uuid::Uuid;

const SHOP_V3: &str = "CREATE TABLE items (id int); INSERT INTO items SELECT generate_series(1, 3);";

fn tags(kind: &str, id: &str) -> BTreeMap<String, String> {
    BTreeMap::from([(props::KIND.to_owned(), kind.to_owned()), (props::ID.to_owned(), id.to_owned())])
}

fn sigkill(pid: u32) {
    nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), nix::sys::signal::Signal::SIGKILL).unwrap();
}

/// Kill an instance's postmaster outright and wait until it is gone.
async fn kill_postmaster(env: &Env, name: &str) {
    let cluster = env.cluster_of(name).await;
    sigkill(cluster.running_pid().unwrap().expect("server running"));
    wait_until("postmaster gone", || cluster.running_pid().unwrap().is_none()).await;
}

async fn wait_until(what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !cond() {
        assert!(Instant::now() < deadline, "timed out waiting for: {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn status(env: &Env, name: &str) -> InstanceStatus {
    env.d().state.instance(name).unwrap().unwrap_or_else(|| panic!("no row {name}")).status
}

#[tokio::test(flavor = "multi_thread")]
async fn refresh_in_both_modes_and_template_gc() {
    let env = Env::new(16800, "keep_previous = 0", "").await;
    let d = env.d();
    env.make_dump("seven.dump", SHOP_V2).await;
    env.make_dump("three.dump", SHOP_V3).await;
    let v1 = env.import("app", "seven.dump").await.unwrap();
    let a = d.provision(&req(Some("a"))).await.unwrap();
    connect(&a.database_url).await.unwrap().execute("DELETE FROM items", &[]).await.unwrap();

    // Origin: back to the template's data, with the same URL.
    let r = d.refresh("a", RefreshMode::Origin).await.unwrap();
    assert_eq!(r.database_url, a.database_url);
    assert_eq!((r.instance.status, r.instance.template_id), (InstanceStatus::Ready, v1));
    assert_eq!(count_items(&connect(&a.database_url).await.unwrap()).await, 7);

    // A new head. "a" still pins v1, so GC (after the import) keeps it, and origin stays v1.
    let v2 = env.import("app", "three.dump").await.unwrap();
    assert_eq!(d.state.template(v1).unwrap().unwrap().status, TemplateStatus::Ready);
    assert_eq!(d.refresh("a", RefreshMode::Origin).await.unwrap().instance.template_id, v1);

    // Latest moves current and origin to v2, releasing v1, which GC destroys.
    let r = d.refresh("a", RefreshMode::Latest).await.unwrap();
    assert_eq!((r.instance.template_id, r.instance.origin_template_id), (v2, v2));
    assert_eq!(count_items(&connect(&a.database_url).await.unwrap()).await, 3);
    assert!(d.state.template(v1).unwrap().is_none());
    assert_eq!(env.datasets("templates").await, [d.template_dataset(v2)]);

    // GC cross-checks ZFS: a clone state knows nothing of keeps a template.
    let v3 = env.import("app", "seven.dump").await.unwrap();
    let t2 = d.state.template(v2).unwrap().unwrap();
    let stray = format!("{}/stray", env.pool_root());
    d.zfs.clone_snapshot(&t2.snapshot, &stray, &BTreeMap::new()).await.unwrap();
    d.destroy("a").await.unwrap();
    assert_eq!(d.state.template(v2).unwrap().unwrap().status, TemplateStatus::Ready);
    assert!(d.gc().await.unwrap().is_empty());
    d.zfs.destroy_recursive(&stray).await.unwrap();
    assert_eq!(d.gc().await.unwrap(), [v2]);
    assert_eq!(env.datasets("templates").await, [d.template_dataset(v3)]);
    env.assert_no_servers();
}

#[tokio::test(flavor = "multi_thread")]
async fn refresh_validation_and_failure_recovery() {
    let env = Env::new(16900, "", "").await;
    let d = env.d();
    env.make_dump("seven.dump", SHOP_V2).await;
    let v1 = env.import("app", "seven.dump").await.unwrap();
    let a = d.provision(&req(Some("a"))).await.unwrap();
    let client = connect(&a.database_url).await.unwrap();
    client.execute("INSERT INTO items (name) VALUES ('mine')", &[]).await.unwrap();
    assert!(matches!(d.refresh("zz", RefreshMode::Latest).await, Err(Error::InstanceNotFound(_))));

    // Rejected before anything is destroyed: the new head needs other binaries.
    let v2 = env.import("app", "seven.dump").await.unwrap();
    let major = pg_major();
    env.tamper(&format!("UPDATE templates SET pg_major = {} WHERE id = '{v2}'", major - 1));
    let err = d.refresh("a", RefreshMode::Latest).await.unwrap_err();
    assert!(
        matches!(err, Error::PgMajorMismatch { template, binaries } if template == major - 1 && binaries == major),
        "{err}"
    );
    let row = d.state.instance("a").unwrap().unwrap();
    assert_eq!((row.status, row.pending_source, row.template_id), (InstanceStatus::Ready, None, v1));
    assert_eq!(count_items(&client).await, 8, "instance untouched");
    env.tamper(&format!("UPDATE templates SET pg_major = {major} WHERE id = '{v2}'"));
    drop(client);

    // Failing after the old clone is gone: `failed`, left alone by the supervisor, and the next
    // refresh recovers it.
    Faults::set(&env.faults.fail_clone, true);
    let err = d.refresh("a", RefreshMode::Latest).await.unwrap_err();
    assert!(err.to_string().contains("injected"), "{err}");
    let row = d.state.instance("a").unwrap().unwrap();
    assert_eq!((row.status, row.pending_source), (InstanceStatus::Failed, None));
    assert!(row.error.as_deref().unwrap().starts_with("refresh failed"), "{:?}", row.error);
    assert!(connect(&a.database_url).await.is_err());
    assert_eq!(d.check_health().await.unwrap(), HealthReport::default());
    Faults::set(&env.faults.fail_clone, false);
    let r = d.refresh("a", RefreshMode::Origin).await.unwrap();
    assert_eq!((r.instance.status, r.instance.template_id, r.instance.error), (InstanceStatus::Ready, v1, None));
    assert_eq!(count_items(&connect(&a.database_url).await.unwrap()).await, 7);

    // A dataset destroyed behind the daemon's back: the supervisor marks the instance lost, and
    // a refresh brings it back.
    stop(&env.cluster_of("a").await).await;
    d.zfs.destroy_recursive(&d.instance_dataset("a")).await.unwrap();
    assert_eq!(d.check_health().await.unwrap().lost, ["a"]);
    assert_eq!(status(&env, "a"), InstanceStatus::Lost);
    let r = d.refresh("a", RefreshMode::Latest).await.unwrap();
    assert_eq!((r.instance.status, r.instance.template_id), (InstanceStatus::Ready, v2));
    assert_eq!(count_items(&connect(&a.database_url).await.unwrap()).await, 7);
    d.destroy("a").await.unwrap();
    env.assert_no_servers();
}

#[tokio::test(flavor = "multi_thread")]
async fn reaper_and_extend() {
    let env = Env::new(17000, "", "").await;
    let d = env.d();
    env.make_dump("seven.dump", SHOP_V2).await;
    env.import("app", "seven.dump").await.unwrap();
    let ttl = |name| CreateInstanceRequest { ttl_secs: Some(100), ..req(Some(name)) };
    let a = d.provision(&ttl("a")).await.unwrap();
    d.provision(&ttl("b")).await.unwrap();
    d.provision(&req(Some("c"))).await.unwrap();
    let t0 = a.instance.created_at;

    assert!(d.reap_expired_at(t0 + 50).await.unwrap().is_empty());
    let b = d.extend("b", 1000).await.unwrap();
    assert!(b.expires_at.unwrap() >= t0 + 1000);
    assert!(matches!(d.extend("zz", 5).await, Err(Error::InstanceNotFound(_))));

    assert_eq!(d.reap_expired_at(t0 + 200).await.unwrap(), ["a"]);
    assert!(d.state.instance("a").unwrap().is_none());
    assert!(connect(&a.database_url).await.is_err());
    assert_eq!(env.datasets("instances").await.len(), 2);

    // Extending an instance without a TTL gives it one; a TTL of 0 clears it again.
    assert!(d.extend("c", 10).await.unwrap().expires_at.is_some());
    assert_eq!(d.extend("c", 0).await.unwrap().expires_at, None);
    assert!(d.reap_expired_at(t0 + 500).await.unwrap().is_empty()); // b expires at t0 + 1000
    d.extend("c", 10).await.unwrap();

    // An instance busy with another operation is skipped, not waited for.
    Faults::set(&env.faults.pause_after_clone, true);
    let task = tokio::spawn({
        let d = Arc::clone(d);
        async move { d.refresh("b", RefreshMode::Origin).await }
    });
    env.faults.clone_paused.notified().await;
    assert_eq!(d.reap_expired_at(i64::MAX).await.unwrap(), ["c"]);
    // That refresh dies midway; the reaper then destroys what it left.
    task.abort();
    let _ = task.await;
    Faults::set(&env.faults.pause_after_clone, false);
    assert_eq!(status(&env, "b"), InstanceStatus::Refreshing);
    assert_eq!(d.reap_expired_at(i64::MAX).await.unwrap(), ["b"]);
    assert!(env.datasets("instances").await.is_empty());
    env.assert_no_servers();
}

/// Kill the daemon in the middle of each multi-step operation, restart it, and check that
/// reconciliation rolls each forward or back.
#[tokio::test(flavor = "multi_thread")]
async fn reconcile_finishes_interrupted_operations() {
    let hook = std::env::temp_dir().join(format!("pgzfsd-hook-{}-17100.sql", std::process::id()));
    std::fs::write(&hook, "SELECT 1").unwrap();
    let mut env = Env::new(17100, &format!(r#"post_restore_sql = ["{}"]"#, hook.display()), "").await;
    env.make_dump("seven.dump", SHOP_V2).await;
    env.make_dump("three.dump", SHOP_V3).await;
    let d = Arc::clone(env.d());
    env.import("app", "seven.dump").await.unwrap();
    let aux1 = env.import("aux", "seven.dump").await.unwrap();
    env.import("aux", "seven.dump").await.unwrap();
    let r = d.provision(&req(Some("r"))).await.unwrap();
    d.provision(&req(Some("x"))).await.unwrap();
    let v2 = env.import("app", "three.dump").await.unwrap();

    // A provision killed after the clone, before the server started.
    Faults::set(&env.faults.pause_after_clone, true);
    let task = tokio::spawn({
        let d = Arc::clone(&d);
        async move { d.provision(&req(Some("p"))).await }
    });
    env.faults.clone_paused.notified().await;
    task.abort();
    let _ = task.await;
    assert_eq!(status(&env, "p"), InstanceStatus::Provisioning);

    // A refresh killed after the old clone was destroyed and the new one made.
    let task = tokio::spawn({
        let d = Arc::clone(&d);
        async move { d.refresh("r", RefreshMode::Latest).await }
    });
    env.faults.clone_paused.notified().await;
    task.abort();
    let _ = task.await;
    Faults::set(&env.faults.pause_after_clone, false);
    assert_eq!(d.state.instance("r").unwrap().unwrap().pending_source, Some(v2));

    // A destroy killed after recording its intent, with the server still up.
    d.state.set_instance_status("x", InstanceStatus::Destroying, None).unwrap();

    // GC killed after recording its intent.
    d.state.mark_template_gc(aux1).unwrap();

    // An import killed while its server runs a hook, leaving a tool behind in the dataset.
    std::fs::write(&hook, "SELECT pg_sleep(600)").unwrap();
    let started = d.start_import("app", Path::new("seven.dump")).unwrap();
    let job = d.state.import_job(started.job_id).unwrap().unwrap();
    wait_until("import hook running", || {
        std::fs::read_to_string(&job.log_path).unwrap_or_default().contains(&format!("running {}", hook.display()))
    })
    .await;
    started.handle.abort();
    let _ = started.handle.await;
    let import_mp = d.zfs.mountpoint(&d.template_dataset(started.template_id)).await.unwrap();
    let user = pg_user();
    let mut tool = std::process::Command::new("sleep")
        .arg("600")
        .current_dir(&import_mp)
        .uid(user.uid)
        .gid(user.gid)
        .spawn()
        .unwrap();

    drop(d);
    env.restart().await;
    let d = env.d();
    let report = d.recover().await.unwrap();
    assert_eq!(report.provisions_undone, ["p"]);
    assert_eq!(report.refreshes_redone, ["r"]);
    assert_eq!(report.destroys_finished, ["x"]);
    assert_eq!(report.imports_failed, [started.template_id]);
    assert!(report.failed.is_empty() && report.errors.is_empty() && report.orphans.is_empty(), "{report:?}");

    // The refresh completed: on the new head, same URL.
    let row = d.state.instance("r").unwrap().unwrap();
    assert_eq!((row.status, row.template_id, row.pending_source), (InstanceStatus::Ready, v2, None));
    assert_eq!(count_items(&connect(&r.database_url).await.unwrap()).await, 3);
    assert!(d.state.instance("p").unwrap().is_none() && d.state.instance("x").unwrap().is_none());
    assert_eq!(env.datasets("instances").await, [d.instance_dataset("r")]);

    // The import is failed, its server and the leftover tool are gone, and so is its dataset.
    let t = d.state.template(started.template_id).unwrap().unwrap();
    assert_eq!(t.status, TemplateStatus::Failed);
    assert!(t.error.as_deref().unwrap().contains("interrupted"));
    assert_eq!(tool.wait().unwrap().signal(), Some(9));
    let templates = env.datasets("templates").await;
    assert!(!templates.contains(&t.dataset));
    // The interrupted GC was finished.
    assert!(d.state.template(aux1).unwrap().is_none());
    assert!(!templates.contains(&d.template_dataset(aux1)));

    d.destroy("r").await.unwrap();
    env.assert_no_servers();
    std::fs::remove_file(&hook).unwrap();
}

/// After a restart (or host reboot): running servers are adopted, stopped ones handed to the
/// supervisor (which starts them at once, or gives up on unmountable ones), missing datasets
/// reported lost, and orphans reported but kept.
#[tokio::test(flavor = "multi_thread")]
async fn reconcile_adopts_hands_over_and_reports() {
    let mut env = Env::new(17200, "max_restart_attempts = 1", "").await;
    env.make_dump("seven.dump", SHOP_V2).await;
    env.import("app", "seven.dump").await.unwrap();
    let d = Arc::clone(env.d());
    let mut urls = BTreeMap::new();
    for name in ["live", "reboot", "gone", "unm"] {
        urls.insert(name, d.provision(&req(Some(name))).await.unwrap().database_url);
    }
    let live_pid = env.cluster_of("live").await.running_pid().unwrap().unwrap();
    let live_client = connect(&urls["live"]).await.unwrap();
    stop(&env.cluster_of("reboot").await).await;
    stop(&env.cluster_of("gone").await).await;
    d.zfs.destroy_recursive(&d.instance_dataset("gone")).await.unwrap();
    stop(&env.cluster_of("unm").await).await;
    env.faults.unmount(&d.instance_dataset("unm"));
    Faults::set(&env.faults.fail_mount, true);

    let ghost = d.instance_dataset("ghost");
    d.zfs.create(&ghost, &tags("instance", &Uuid::new_v4().to_string())).await.unwrap();
    let stray_id = Uuid::new_v4();
    let stray = d.template_dataset(stray_id);
    d.zfs.create(&stray, &tags("template", &stray_id.to_string())).await.unwrap();
    let manual = d.instance_dataset("manual");
    d.zfs.create(&manual, &BTreeMap::new()).await.unwrap();

    drop(d);
    env.restart().await;
    let d = env.d();
    let report = d.recover().await.unwrap();
    assert_eq!(report.adopted, ["live"]);
    assert_eq!(report.to_supervisor, ["reboot", "unm"]);
    assert_eq!(report.lost, ["gone"]);
    assert!(report.failed.is_empty(), "{report:?}");
    // Reconciliation started nothing; the supervisor's first pass does, without a backoff.
    assert!(connect(&urls["reboot"]).await.is_err());
    let health = d.check_health().await.unwrap();
    assert_eq!(health.restarted, ["reboot"]);
    assert_eq!(health.gave_up, ["unm"]);
    let error = d.state.instance("unm").unwrap().unwrap().error.unwrap();
    assert!(error.contains("mount"), "{error}");
    assert_eq!(report.orphans, [ghost.clone(), stray.clone()]);
    assert_eq!(report.unmanaged, std::slice::from_ref(&manual));
    assert!(report.orphans_destroyed.is_empty() && report.errors.is_empty(), "{report:?}");

    // The adopted server was never restarted: same postmaster, same connection.
    assert_eq!(env.cluster_of("live").await.running_pid().unwrap(), Some(live_pid));
    assert_eq!(count_items(&live_client).await, 7);
    assert_eq!(count_items(&connect(&urls["reboot"]).await.unwrap()).await, 7);
    assert_eq!(status(&env, "gone"), InstanceStatus::Lost);
    assert_eq!(status(&env, "unm"), InstanceStatus::Failed);

    // Refresh recovers both. The new clone of "unm" is reported unmounted too, and mounted.
    Faults::set(&env.faults.fail_mount, false);
    for name in ["gone", "unm"] {
        d.refresh(name, RefreshMode::Origin).await.unwrap();
        assert_eq!(count_items(&connect(&urls[name]).await.unwrap()).await, 7);
    }
    let health = d.check_health().await.unwrap();
    assert!(health.restarted.is_empty() && health.lost.is_empty() && health.gave_up.is_empty(), "{health:?}");

    drop(live_client);
    for name in ["live", "reboot", "gone", "unm"] {
        d.destroy(name).await.unwrap();
    }
    // orphan_policy = "warn": orphans and unmanaged datasets stay.
    let left = env.datasets("instances").await;
    assert!(left.contains(&ghost) && left.contains(&manual), "{left:?}");
    env.assert_no_servers();
}

#[tokio::test(flavor = "multi_thread")]
async fn orphan_policy_destroy() {
    let env = Env::new(17300, r#"orphan_policy = "destroy""#, "").await;
    let d = env.d();
    // An orphan template with an orphan clone of it, and an untagged dataset.
    let stray_id = Uuid::new_v4();
    let stray = d.template_dataset(stray_id);
    d.zfs.create(&stray, &tags("template", &stray_id.to_string())).await.unwrap();
    d.zfs.snapshot(&format!("{stray}@ready")).await.unwrap();
    let ghost = d.instance_dataset("ghost");
    d.zfs
        .clone_snapshot(&format!("{stray}@ready"), &ghost, &tags("instance", &Uuid::new_v4().to_string()))
        .await
        .unwrap();
    let manual = d.instance_dataset("manual");
    d.zfs.create(&manual, &BTreeMap::new()).await.unwrap();

    // With no rows in state at all, nothing is destroyed whatever the policy.
    let report = d.reconcile().await.unwrap();
    assert_eq!(report.orphans, [ghost.clone(), stray.clone()]);
    assert!(report.orphans_destroyed.is_empty());
    assert_eq!(report.errors.len(), 1, "{report:?}");

    // With rows, orphans go, instances before the templates they were cloned from. One of them
    // is a running instance whose row vanished: its server is stopped first.
    env.make_dump("seven.dump", SHOP_V2).await;
    env.import("app", "seven.dump").await.unwrap();
    d.provision(&req(Some("a"))).await.unwrap();
    env.tamper("DELETE FROM instances WHERE name = 'a'");
    let report = d.reconcile().await.unwrap();
    let a = d.instance_dataset("a");
    assert_eq!(report.orphans, [a.clone(), ghost.clone(), stray.clone()]);
    assert_eq!(report.orphans_destroyed, report.orphans);
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(report.unmanaged, std::slice::from_ref(&manual));
    assert_eq!(env.datasets("instances").await, [manual]);
    env.assert_no_servers();
}

#[tokio::test(flavor = "multi_thread")]
async fn supervisor_restarts_with_backoff_then_gives_up() {
    let env =
        Env::new(17400, "restart_backoff_base_ms = 300\nmax_restart_attempts = 2\nrestart_stable_secs = 2", "").await;
    let d = env.d();
    env.make_dump("seven.dump", SHOP_V2).await;
    env.import("app", "seven.dump").await.unwrap();
    let a = d.provision(&req(Some("a"))).await.unwrap();
    assert_eq!(d.check_health().await.unwrap(), HealthReport::default());

    // Killed with a client connected (its backend outlives the postmaster): waits out the
    // backoff, then restarts.
    let client = connect(&a.database_url).await.unwrap();
    kill_postmaster(&env, "a").await;
    assert_eq!(d.check_health().await.unwrap().waiting, ["a"]);
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(d.check_health().await.unwrap().restarted, ["a"]);
    assert_eq!(d.state.instance("a").unwrap().unwrap().restart_attempts, 1);
    assert!(client.is_closed() || client.simple_query("SELECT 1").await.is_err());
    assert_eq!(count_items(&connect(&a.database_url).await.unwrap()).await, 7);

    // Up for restart_stable_secs: the count is reset.
    assert_eq!(d.check_health().await.unwrap(), HealthReport::default());
    tokio::time::sleep(Duration::from_millis(2100)).await;
    assert_eq!(d.check_health().await.unwrap().stable, ["a"]);
    assert_eq!(d.state.instance("a").unwrap().unwrap().restart_attempts, 0);

    // A server that can no longer start: after max_restart_attempts the instance is failed,
    // with the reason.
    let cluster = env.cluster_of("a").await;
    std::fs::write(cluster.layout.pgdata().join("postgresql.auto.conf"), "max_wal_size = 'bogus'\n").unwrap();
    kill_postmaster(&env, "a").await;
    let deadline = Instant::now() + Duration::from_secs(60);
    while d.check_health().await.unwrap().gave_up.is_empty() {
        assert!(Instant::now() < deadline, "supervisor never gave up");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let row = d.state.instance("a").unwrap().unwrap();
    assert_eq!((row.status, row.restart_attempts), (InstanceStatus::Failed, 2));
    let error = row.error.unwrap();
    assert!(error.contains("gave up after 2") && error.contains("max_wal_size"), "{error}");

    // Failed instances are left alone; refresh recovers.
    assert_eq!(d.check_health().await.unwrap(), HealthReport::default());
    let r = d.refresh("a", RefreshMode::Origin).await.unwrap();
    assert_eq!((r.instance.status, r.instance.restart_attempts), (InstanceStatus::Ready, 0));
    assert_eq!(count_items(&connect(&a.database_url).await.unwrap()).await, 7);
    d.destroy("a").await.unwrap();
    env.assert_no_servers();
}

#[tokio::test(flavor = "multi_thread")]
async fn background_loops_reap_and_restart() {
    let env =
        Env::new(17500, "health_interval_secs = 1\nreap_interval_secs = 1\nrestart_backoff_base_ms = 100", "").await;
    let d = env.d();
    env.make_dump("seven.dump", SHOP_V2).await;
    env.import("app", "seven.dump").await.unwrap();
    d.provision(&CreateInstanceRequest { ttl_secs: Some(1), ..req(Some("short")) }).await.unwrap();
    let kept = d.provision(&req(Some("kept"))).await.unwrap();

    let background = d.spawn_background();
    kill_postmaster(&env, "kept").await;
    let cluster = env.cluster_of("kept").await;
    wait_until("reaped and restarted", || {
        d.state.instance("short").unwrap().is_none() && cluster.running_pid().unwrap().is_some()
    })
    .await;
    background.shutdown().await;
    assert_eq!(d.state.instance("kept").unwrap().unwrap().restart_attempts, 1);
    assert_eq!(count_items(&connect(&kept.database_url).await.unwrap()).await, 7);
    d.destroy("kept").await.unwrap();
    env.assert_no_servers();
}

/// The safety property behind matching datasets by tag: a dataset with an instance's name but
/// not its `pgzfsd:id` (untagged, or another id) is never started, stopped or destroyed on the
/// row's behalf.
#[tokio::test(flavor = "multi_thread")]
async fn foreign_dataset_of_the_same_name_is_never_touched() {
    let mut env = Env::new(17600, "", "").await;
    env.make_dump("seven.dump", SHOP_V2).await;
    env.import("app", "seven.dump").await.unwrap();
    let d = Arc::clone(env.d());
    let mut foreign = BTreeMap::new();
    for (name, props) in [("a", BTreeMap::new()), ("b", tags("instance", &Uuid::new_v4().to_string()))] {
        d.provision(&req(Some(name))).await.unwrap();
        stop(&env.cluster_of(name).await).await;
        let ds = d.instance_dataset(name);
        d.zfs.destroy_recursive(&ds).await.unwrap();
        d.zfs.create(&ds, &props).await.unwrap();
        let marker = d.zfs.mountpoint(&ds).await.unwrap().join("precious");
        std::fs::write(&marker, "keep").unwrap();
        foreign.insert(name, (ds, marker));
    }

    // The supervisor reports both lost and starts nothing in them.
    let mut lost = d.check_health().await.unwrap().lost;
    lost.sort();
    assert_eq!(lost, ["a", "b"]);
    assert!(!foreign["a"].1.with_file_name("pgdata").exists() && !foreign["b"].1.with_file_name("pgdata").exists());

    // Destroying a ready row removes the row only.
    d.state.set_instance_status("a", InstanceStatus::Ready, None).unwrap();
    d.destroy("a").await.unwrap();
    assert!(d.state.instance("a").unwrap().is_none());
    assert!(foreign["a"].1.exists());

    // Reconciliation undoing a `provisioning` row removes the row only, and reports the
    // datasets: the untagged one as unmanaged, the one tagged with another id as an orphan.
    d.state.set_instance_status("b", InstanceStatus::Provisioning, None).unwrap();
    drop(d);
    env.restart().await;
    let report = env.d().recover().await.unwrap();
    assert_eq!(report.provisions_undone, ["b"]);
    assert!(env.d().state.instance("b").unwrap().is_none());
    assert!(foreign["a"].1.exists() && foreign["b"].1.exists());
    assert_eq!(report.unmanaged, std::slice::from_ref(&foreign["a"].0));
    assert_eq!(report.orphans, std::slice::from_ref(&foreign["b"].0));
    env.assert_no_servers();
}

/// A create killed while destroying a leftover at its name: reconciliation undoes the
/// `provisioning` row without touching the leftover (it is not tagged with the row's id) and
/// reports it as an orphan, and the next create of the name clears it and succeeds.
#[tokio::test(flavor = "multi_thread")]
async fn create_killed_while_clearing_a_leftover() {
    let mut env = Env::new(18300, "", "").await;
    env.make_dump("seven.dump", SHOP_V2).await;
    env.import("app", "seven.dump").await.unwrap();
    let d = Arc::clone(env.d());
    d.provision(&req(Some("a"))).await.unwrap();
    env.tamper("DELETE FROM instances WHERE name = 'a'");
    let ds = d.instance_dataset("a");

    Faults::set(&env.faults.pause_before_destroy, true);
    let task = tokio::spawn({
        let d = Arc::clone(&d);
        async move { d.provision(&req(Some("a"))).await }
    });
    env.faults.destroy_paused.notified().await;
    task.abort();
    let _ = task.await;
    Faults::set(&env.faults.pause_before_destroy, false);
    assert_eq!(status(&env, "a"), InstanceStatus::Provisioning);

    drop(d);
    env.restart().await;
    let d = env.d();
    let report = d.recover().await.unwrap();
    assert_eq!(report.provisions_undone, ["a"]);
    assert_eq!(report.orphans, std::slice::from_ref(&ds));
    assert!(report.failed.is_empty() && report.errors.is_empty(), "{report:?}");
    assert!(d.state.instance("a").unwrap().is_none());
    assert_eq!(env.datasets("instances").await, std::slice::from_ref(&ds));

    let p = d.provision(&req(Some("a"))).await.unwrap();
    assert!(p.created);
    assert_eq!(d.zfs.prop(&ds, props::ID).await, Some(p.instance.id.to_string()));
    assert_eq!(count_items(&connect(&p.database_url).await.unwrap()).await, 7);
    d.destroy("a").await.unwrap();
    env.assert_no_servers();
}

/// `zfs create` and `zfs clone` can succeed without mounting the new dataset (and exit 0).
/// Nothing is written into it unmounted: it gets one `zfs mount`, or the import or provision
/// fails and the dataset is destroyed.
#[tokio::test(flavor = "multi_thread")]
async fn new_datasets_are_mounted_before_use() {
    let env = Env::new(17400, "", "").await;
    let d = env.d();
    env.make_dump("seven.dump", SHOP_V2).await;
    Faults::set(&env.faults.unmount_new, true);

    Faults::set(&env.faults.fail_mount, true);
    let err = env.import("app", "seven.dump").await.unwrap_err().to_string();
    assert!(err.contains("not mounted"), "{err}");
    assert!(env.datasets("templates").await.is_empty());
    Faults::set(&env.faults.fail_mount, false);
    env.import("app", "seven.dump").await.unwrap();

    Faults::set(&env.faults.fail_mount, true);
    let err = d.provision(&req(Some("a"))).await.unwrap_err().to_string();
    assert!(err.contains("not mounted"), "{err}");
    assert!(env.datasets("instances").await.is_empty());
    assert!(d.state.instance("a").unwrap().is_none());
    Faults::set(&env.faults.fail_mount, false);
    let a = d.provision(&req(Some("a"))).await.unwrap();
    assert_eq!(count_items(&connect(&a.database_url).await.unwrap()).await, 7);

    // A health pass lists the datasets once, not once per instance.
    Faults::set(&env.faults.unmount_new, false);
    d.provision(&req(Some("b"))).await.unwrap();
    d.provision(&req(Some("c"))).await.unwrap();
    let before = env.faults.list_calls.load(std::sync::atomic::Ordering::SeqCst);
    let health = d.check_health().await.unwrap();
    assert!(health.restarted.is_empty() && health.lost.is_empty(), "{health:?}");
    assert_eq!(env.faults.list_calls.load(std::sync::atomic::Ordering::SeqCst) - before, 1);
    for name in ["a", "b", "c"] {
        d.destroy(name).await.unwrap();
    }
    env.assert_no_servers();
}

async fn work_mem(url: &str) -> String {
    connect(url).await.unwrap().query_one("SHOW work_mem", &[]).await.unwrap().get(0)
}

/// A daemon restart leaves servers on their old settings; `restart` applies the current ones
/// and keeps the data. An interrupted restart is finished by the supervisor; a failed one leaves
/// the instance `failed` until a restart that works.
#[tokio::test(flavor = "multi_thread")]
async fn restart_applies_settings_keeps_data_and_recovers() {
    let profile = |mem: &str| format!("[instance_profile]\nshared_buffers = \"16MB\"\nwork_mem = \"{mem}\"\n");
    let mut env = Env::new(17900, "", &profile("4MB")).await;
    env.make_dump("seven.dump", SHOP_V2).await;
    env.import("app", "seven.dump").await.unwrap();
    let d = Arc::clone(env.d());
    let a = d.provision(&req(Some("a"))).await.unwrap();
    let b = d.provision(&req(Some("b"))).await.unwrap();
    connect(&a.database_url).await.unwrap().execute("INSERT INTO items (name) VALUES ('kept')", &[]).await.unwrap();
    drop(d);

    // New settings, then a daemon restart: running servers are adopted as they are.
    env.edit_config(&profile("4MB"), &profile("8MB"));
    env.restart().await;
    let d = Arc::clone(env.d());
    assert_eq!(d.recover().await.unwrap().adopted, ["a", "b"]);
    assert_eq!(work_mem(&a.database_url).await, "4MB");

    // Restart: same URL, new settings, data kept, a different postmaster.
    let pid = env.cluster_of("a").await.running_pid().unwrap();
    let row = d.restart("a").await.unwrap();
    assert_eq!((row.status, row.restart_attempts, row.port), (InstanceStatus::Ready, 0, a.instance.port));
    assert_eq!(work_mem(&a.database_url).await, "8MB");
    assert_eq!(count_items(&connect(&a.database_url).await.unwrap()).await, 8);
    assert_ne!(env.cluster_of("a").await.running_pid().unwrap(), pid);
    assert!(matches!(d.restart("zz").await, Err(Error::InstanceNotFound(_))));

    // Killed after the server stopped, before it started again (start_instance's dataset
    // lookup is the second listing): the instance is still ready, and the supervisor starts it.
    env.faults.pause_list_call(2);
    let task = tokio::spawn({
        let d = Arc::clone(&d);
        async move { d.restart("b").await }
    });
    env.faults.list_paused.notified().await;
    task.abort();
    let _ = task.await;
    assert!(env.cluster_of("b").await.running_pid().unwrap().is_none());
    assert_eq!(status(&env, "b"), InstanceStatus::Ready);
    drop(d);
    env.restart().await;
    let d = Arc::clone(env.d());
    let report = d.recover().await.unwrap();
    assert_eq!((report.adopted, report.to_supervisor), (vec!["a".to_owned()], vec!["b".to_owned()]));
    assert_eq!(d.check_health().await.unwrap().restarted, ["b"]);
    assert_eq!(work_mem(&b.database_url).await, "8MB");
    assert_eq!(count_items(&connect(&b.database_url).await.unwrap()).await, 7);

    // A setting the server rejects: the restart fails and says why, and the instance is failed
    // (not retried by the supervisor), with its data still there.
    drop(d);
    env.edit_config(&profile("8MB"), &profile("bogus"));
    env.restart().await;
    let d = Arc::clone(env.d());
    d.recover().await.unwrap();
    let err = d.restart("a").await.unwrap_err().to_string();
    assert!(err.contains("work_mem"), "{err}");
    let row = d.state.instance("a").unwrap().unwrap();
    assert_eq!(row.status, InstanceStatus::Failed);
    assert!(row.error.as_deref().unwrap().starts_with("restart failed:"), "{row:?}");
    assert_eq!(d.check_health().await.unwrap(), HealthReport::default());

    // Fixed: a restart recovers the failed instance in place.
    drop(d);
    env.edit_config(&profile("bogus"), &profile("16MB"));
    env.restart().await;
    let d = Arc::clone(env.d());
    d.recover().await.unwrap();
    let row = d.restart("a").await.unwrap();
    assert_eq!((row.status, row.error), (InstanceStatus::Ready, None));
    assert_eq!(work_mem(&a.database_url).await, "16MB");
    assert_eq!(count_items(&connect(&a.database_url).await.unwrap()).await, 8);

    // Only instances with a server of their own: not a lost one, nor a failed one whose
    // dataset is gone.
    d.state.set_instance_status("b", InstanceStatus::Lost, None).unwrap();
    assert!(matches!(d.restart("b").await, Err(Error::InvalidState(_))));
    d.state.set_instance_status("b", InstanceStatus::Failed, None).unwrap();
    env.cluster_of("b").await.stop(pgzfsd::pg::cluster::StopMode::Fast, Duration::from_secs(30)).await.unwrap();
    d.zfs.destroy_recursive(&d.instance_dataset("b")).await.unwrap();
    let err = d.restart("b").await.unwrap_err().to_string();
    assert!(err.contains("refresh it instead"), "{err}");
    assert_eq!(status(&env, "b"), InstanceStatus::Failed);

    for name in ["a", "b"] {
        d.destroy(name).await.unwrap();
    }
    env.assert_no_servers();
}

/// A file of `pid`'s cgroup (cgroup v2), trimmed.
fn cgroup_file(pid: u32, file: &str) -> String {
    let cgroups = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap();
    let path = cgroups.lines().find_map(|l| l.strip_prefix("0::")).expect("a cgroup v2 line");
    std::fs::read_to_string(format!("/sys/fs/cgroup{path}/{file}")).unwrap().trim().to_owned()
}

fn oom_score_adj(pid: u32) -> String {
    std::fs::read_to_string(format!("/proc/{pid}/oom_score_adj")).unwrap().trim().to_owned()
}

/// With `[resources] enforcement = "systemd"` (needs systemd as PID 1 and cgroup v2, as on the
/// CI runners): servers start in their own scope with the configured limits; an OOM kill takes a
/// backend and the instance stays up; scopes survive a daemon restart; a server started before
/// enforcement is adopted as unconfined, and `restart` confines it.
#[tokio::test(flavor = "multi_thread")]
async fn instances_run_in_scopes_with_limits() {
    let profile = "[instance_profile]\nshared_buffers = \"16MB\"\nmax_connections = \"20\"\nfsync = \"off\"\n";
    let mut env = Env::new(18400, "restart_backoff_base_ms = 100", profile).await;
    env.make_dump("seven.dump", SHOP_V2).await;
    env.import("app", "seven.dump").await.unwrap();
    let legacy = env.d().provision(&req(Some("scopetest-legacy"))).await.unwrap();
    let legacy_pid = env.cluster_of("scopetest-legacy").await.running_pid().unwrap().unwrap();
    assert_ne!(pgzfsd::resources::unit_of(legacy_pid).as_deref(), Some("pgzfsd-instance-scopetest-legacy.scope"));

    // Turn enforcement on. The server started without it is adopted, and reported unconfined.
    let resources = "[resources]\nenforcement = \"systemd\"\n\
                     [resources.instance]\nmemory_max = \"192M\"\ncpu_quota = \"150%\"\ntasks_max = 200\n\
                     [resources.all_instances]\ntasks_max = 1000000\n";
    env.edit_config(profile, &format!("{profile}{resources}"));
    env.restart().await;
    let d = Arc::clone(env.d());
    assert!(d.systemd.is_some());
    let report = d.recover().await.unwrap();
    assert_eq!(
        (report.adopted, report.unconfined),
        (vec![legacy.instance.name.clone()], vec![legacy.instance.name.clone()])
    );
    // Outside a scope there is nothing to read usage from.
    assert_eq!(d.instance_usage(&legacy.instance), None);

    // A new instance runs in its scope, in the instances slice, with its limits.
    let a = d.provision(&req(Some("scopetest-a"))).await.unwrap();
    let pid = env.cluster_of("scopetest-a").await.running_pid().unwrap().unwrap();
    assert_eq!(pgzfsd::resources::unit_of(pid).as_deref(), Some("pgzfsd-instance-scopetest-a.scope"));
    let cgroup = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap();
    assert!(cgroup.contains("/pgzfsd.slice/pgzfsd-instances.slice/pgzfsd-instance-scopetest-a.scope"), "{cgroup}");
    assert_eq!(cgroup_file(pid, "memory.max"), (192u64 << 20).to_string());
    assert_eq!(cgroup_file(pid, "memory.swap.max"), "0");
    assert_eq!(cgroup_file(pid, "pids.max"), "200");
    assert_eq!(cgroup_file(pid, "cpu.max"), "150000 100000");
    assert_eq!(
        std::fs::read_to_string("/sys/fs/cgroup/pgzfsd.slice/pgzfsd-instances.slice/pids.max").unwrap().trim(),
        "1000000"
    );
    // The server runs as postgres, with no supplementary groups.
    assert_eq!(pgzfsd::procfs::process_uid(pid), Some(pg_user().uid));
    let proc_status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    assert!(proc_status.lines().any(|l| l.trim_end() == "Groups:"), "{proc_status}");
    // The postmaster is exempt from the OOM killer; its backends are not.
    assert_eq!(oom_score_adj(pid), "-1000");
    let client = connect(&a.database_url).await.unwrap();
    let backend: i32 = client.query_one("SELECT pg_backend_pid()", &[]).await.unwrap().get(0);
    assert_eq!(oom_score_adj(backend as u32), "0");
    // Its usage is read from the scope.
    let usage = d.instance_usage(&a.instance).expect("usage of an instance in its scope");
    assert!(usage.memory_current > 0 && usage.tasks_current > 1, "{usage:?}");
    assert_eq!((usage.oom_kills, usage.memory_max_events), (0, 0));

    // A backend that allocates past memory_max is OOM-killed. Postgres restarts its backends in
    // place: same postmaster, data intact, nothing for the supervisor to do.
    let oom = client.query_one("SELECT length(repeat('x', 400 * 1024 * 1024))", &[]).await;
    assert!(oom.is_err(), "allocating 400 MB under a 192 MB limit succeeded");
    let deadline = Instant::now() + Duration::from_secs(60);
    let client = loop {
        match connect(&a.database_url).await {
            Ok(c) if c.simple_query("SELECT 1").await.is_ok() => break c,
            _ => assert!(Instant::now() < deadline, "the instance did not come back after the OOM kill"),
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    assert_eq!(count_items(&client).await, 7);
    assert_eq!(env.cluster_of("scopetest-a").await.running_pid().unwrap(), Some(pid));
    let events = cgroup_file(pid, "memory.events");
    assert!(events.lines().any(|l| l.starts_with("oom_kill ") && l != "oom_kill 0"), "{events}");
    let usage = d.instance_usage(&a.instance).unwrap();
    assert!(usage.oom_kills >= 1 && usage.memory_max_events >= 1, "{usage:?}");
    // The supervisor reports the OOM kill once, and has nothing else to do.
    let oom_killed = HealthReport { oom_killed: vec!["scopetest-a".into()], ..HealthReport::default() };
    assert_eq!(d.check_health().await.unwrap(), oom_killed);
    assert_eq!(d.check_health().await.unwrap(), HealthReport::default());
    assert_eq!(status(&env, "scopetest-a"), InstanceStatus::Ready);
    drop(client);

    // A daemon restart leaves the scope alone, and the server is adopted inside it.
    drop(d);
    env.restart().await;
    let d = Arc::clone(env.d());
    let report = d.recover().await.unwrap();
    assert_eq!(report.adopted, ["scopetest-a", "scopetest-legacy"]);
    assert_eq!(report.unconfined, ["scopetest-legacy"]);
    assert_eq!(pgzfsd::resources::unit_of(pid).as_deref(), Some("pgzfsd-instance-scopetest-a.scope"));

    // Restarts reuse the scope's name: the old scope empties as the old server stops.
    for name in ["scopetest-a", "scopetest-legacy", "scopetest-a"] {
        d.restart(name).await.unwrap();
        let new_pid = env.cluster_of(name).await.running_pid().unwrap().unwrap();
        assert_eq!(pgzfsd::resources::unit_of(new_pid), Some(format!("pgzfsd-instance-{name}.scope")));
        assert_eq!(cgroup_file(new_pid, "memory.max"), (192u64 << 20).to_string());
    }
    drop(d);
    env.restart().await;
    let report = env.d().recover().await.unwrap();
    assert!(report.unconfined.is_empty(), "{report:?}");

    // A supervisor restart after a crash starts the server in its scope too.
    kill_postmaster(&env, "scopetest-a").await;
    let deadline = Instant::now() + Duration::from_secs(60);
    while env.d().check_health().await.unwrap().restarted.is_empty() {
        assert!(Instant::now() < deadline, "the supervisor never restarted the instance");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let pid = env.cluster_of("scopetest-a").await.running_pid().unwrap().unwrap();
    assert_eq!(pgzfsd::resources::unit_of(pid).as_deref(), Some("pgzfsd-instance-scopetest-a.scope"));
}

/// Per-template defaults and per-instance limits (needs systemd, like the test above): set at
/// create within the ceilings, changed live without a restart, kept on the row through
/// supervisor restarts and refreshes, while config changes reach a server at its next start.
#[tokio::test(flavor = "multi_thread")]
async fn limits_per_template_and_instance_change_live() {
    let profile = "[instance_profile]\nshared_buffers = \"16MB\"\nmax_connections = \"20\"\nfsync = \"off\"\n";
    let resources = |quota: &str| {
        format!(
            "[resources]\nenforcement = \"systemd\"\n\
             [resources.instance]\nmemory_max = \"192M\"\ntasks_max = 200\n\
             [resources.templates.app]\ncpu_quota = \"{quota}\"\n\
             [resources.instance_max]\nmemory_max = \"1G\"\ntasks_max = 400\n"
        )
    };
    let mut env = Env::new(18500, "restart_backoff_base_ms = 100", &format!("{profile}{}", resources("150%"))).await;
    env.make_dump("seven.dump", SHOP_V2).await;
    env.import("app", "seven.dump").await.unwrap();
    let d = Arc::clone(env.d());
    let name = "limtest-a";
    let own = |toml_text: &str| -> pgzfs_types::ResourceLimits { toml::from_str(toml_text).unwrap() };
    // Above a ceiling: refused, and nothing is created.
    let req = |r: pgzfs_types::ResourceLimits| CreateInstanceRequest {
        name: Some(name.into()),
        resources: r,
        ..Default::default()
    };
    let err = d.provision(&req(own("memory_max = \"2G\""))).await.unwrap_err();
    assert!(matches!(&err, Error::InvalidResources(m) if m.contains("ceiling of 1G")), "{err}");
    assert!(d.state.instance(name).unwrap().is_none());

    // Created with its own limits, over the template's and the instance defaults.
    let a = d.provision(&req(own("memory_max = \"256M\"\ncpu_weight = 50"))).await.unwrap();
    assert_eq!(a.instance.resources, own("memory_max = \"256M\"\ncpu_weight = 50"));
    assert_eq!(
        d.effective_resources(&a.instance),
        own("memory_max = \"256M\"\ncpu_weight = 50\ncpu_quota = \"150%\"\ntasks_max = 200")
    );
    let first = env.cluster_of(name).await.running_pid().unwrap().unwrap();
    assert_eq!(cgroup_file(first, "memory.max"), (256u64 << 20).to_string());
    assert_eq!(cgroup_file(first, "cpu.max"), "150000 100000");
    assert_eq!(cgroup_file(first, "cpu.weight"), "50");
    assert_eq!(cgroup_file(first, "pids.max"), "200");

    // Changed live: same server, new limits; dropped ones fall back to the defaults.
    let row = d.set_resources(name, &own("memory_max = \"320M\"\ntasks_max = 300"), false).await.unwrap();
    assert_eq!(row.resources, own("memory_max = \"320M\"\ntasks_max = 300"));
    assert_eq!(env.cluster_of(name).await.running_pid().unwrap(), Some(first));
    assert_eq!(cgroup_file(first, "memory.max"), (320u64 << 20).to_string());
    assert_eq!(cgroup_file(first, "pids.max"), "300");
    assert_eq!(cgroup_file(first, "cpu.weight"), "100");
    assert_eq!(cgroup_file(first, "cpu.max"), "150000 100000");
    d.set_resources(name, &Default::default(), false).await.unwrap();
    assert_eq!(cgroup_file(first, "memory.max"), (192u64 << 20).to_string());
    assert_eq!(cgroup_file(first, "pids.max"), "200");
    for (bad, why) in [("tasks_max = 401", "ceiling"), ("tasks_max = 20", "too low")] {
        let err = d.set_resources(name, &own(bad), false).await.unwrap_err();
        assert!(matches!(&err, Error::InvalidResources(m) if m.contains(why)), "{bad}: {err}");
    }
    assert!(matches!(d.set_resources("zz", &Default::default(), false).await, Err(Error::InstanceNotFound(_))));
    assert_eq!(cgroup_file(first, "memory.max"), (192u64 << 20).to_string(), "a refused change changes nothing");

    // Kept on the row: a supervisor restart and a refresh start the server with them.
    d.set_resources(name, &own("memory_max = \"288M\""), false).await.unwrap();
    kill_postmaster(&env, name).await;
    let deadline = Instant::now() + Duration::from_secs(60);
    while d.check_health().await.unwrap().restarted.is_empty() {
        assert!(Instant::now() < deadline, "the supervisor never restarted the instance");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let second = env.cluster_of(name).await.running_pid().unwrap().unwrap();
    assert_eq!(cgroup_file(second, "memory.max"), (288u64 << 20).to_string());
    d.refresh(name, RefreshMode::Origin).await.unwrap();
    let third = env.cluster_of(name).await.running_pid().unwrap().unwrap();
    assert_eq!(cgroup_file(third, "memory.max"), (288u64 << 20).to_string());

    // A changed template default reaches the server at its next start, not at a daemon restart.
    drop(d);
    env.edit_config(&resources("150%"), &resources("120%"));
    env.restart().await;
    let d = Arc::clone(env.d());
    d.recover().await.unwrap();
    assert_eq!(cgroup_file(third, "cpu.max"), "150000 100000");
    d.restart(name).await.unwrap();
    let fourth = env.cluster_of(name).await.running_pid().unwrap().unwrap();
    assert_eq!(cgroup_file(fourth, "cpu.max"), "120000 100000");
    assert_eq!(cgroup_file(fourth, "memory.max"), (288u64 << 20).to_string());
    d.destroy(name).await.unwrap();
}
