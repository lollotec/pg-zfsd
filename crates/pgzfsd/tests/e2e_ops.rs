//! End-to-end tests of import, provision and destroy (DESIGN.md §4) with real
//! PostgreSQL, on FakeZfs or (with PGZFSD_TEST_ZFS_PARENT) real ZFS. Run as root: `cargo test -p pgzfsd --features e2e`.
#![cfg(feature = "e2e")]

mod common;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use common::env::*;
use common::*;
use pgzfs_types::{CreateInstanceRequest, InstanceStatus, JobStatus, TemplateStatus};
use pgzfsd::zfs::{props, Zfs};
use pgzfsd::Error;
use uuid::Uuid;

#[tokio::test(flavor = "multi_thread")]
async fn import_provision_destroy_lifecycle() {
    let env = Env::new(16100, r#"template_extensions = ["pgcrypto"]"#, "").await;
    let d = env.d();
    env.make_dump("v1.dump", SHOP_V1).await;
    env.make_dump("v2.dump", SHOP_V2).await;

    // Import v1.
    let started = d.start_import("app", Path::new("v1.dump")).unwrap();
    started.handle.await.unwrap().unwrap();
    let v1 = started.template_id;
    let t = d.state.head("app").unwrap().unwrap();
    assert_eq!((t.id, t.status), (v1, TemplateStatus::Ready));
    let job = d.state.import_job(started.job_id).unwrap().unwrap();
    assert_eq!(job.status, JobStatus::Succeeded);
    let job_log = std::fs::read_to_string(&job.log_path).unwrap();
    assert!(
        job_log.contains("template published") && job_log.contains("creating extensions {\"pgcrypto\"}"),
        "{job_log}"
    );
    assert_eq!(d.zfs.prop(&t.dataset, "readonly").await.as_deref(), Some("on"));
    let template_mp = d.zfs.mountpoint(&t.dataset).await.unwrap();
    assert!(!template_mp.join("log/postgres.log").exists(), "import server log left in the template");
    assert!(!template_mp.join("log/restore.list").exists());

    // Provision from the default template.
    let a = d.provision(&req(None)).await.unwrap();
    assert_eq!((a.instance.status, a.instance.template_id), (InstanceStatus::Ready, v1));
    assert!(a.instance.name.starts_with("app-"));
    assert_eq!(a.instance.port, env.port_start);
    assert_eq!(a.database_url, format!("postgres://app:{}@127.0.0.1:{}/app", a.instance.password, a.instance.port));
    let ca = connect(&a.database_url).await.unwrap();
    let row = ca.query_one("SELECT current_user::text, length(digest('x', 'sha256'))", &[]).await.unwrap();
    assert_eq!((row.get::<_, String>(0), row.get::<_, i32>(1)), ("app".into(), 32));
    assert_eq!(count_items(&ca).await, 5);
    // The template was frozen before its snapshot: every heap page is all-frozen, and no table is
    // owed an insert-driven autovacuum, so a fresh clone doesn't rewrite the template's pages.
    let unfrozen: Vec<String> = ca
        .query(
            "SELECT format('%s: relpages %s relallfrozen %s n_ins_since_vacuum %s last_vacuum %s', \
                    c.relname, c.relpages, c.relallfrozen, s.n_ins_since_vacuum, s.last_vacuum) \
             FROM pg_class c JOIN pg_stat_user_tables s ON s.relid = c.oid \
             WHERE c.relallfrozen < c.relpages OR s.n_ins_since_vacuum > 0 OR s.last_vacuum IS NULL",
            &[],
        )
        .await
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect();
    assert!(unfrozen.is_empty(), "tables in the template not frozen by import: {unfrozen:?}");
    ca.execute("INSERT INTO items (name) VALUES ('only in a')", &[]).await.unwrap();

    // The password was stored as a SCRAM verifier, and only the right one works.
    let a_cluster = d.cluster_at(&d.zfs.mountpoint(&d.instance_dataset(&a.instance.name)).await.unwrap());
    let su = a_cluster.connect(a.instance.port, "postgres").await.unwrap();
    let stored: String =
        su.query_one("SELECT rolpassword FROM pg_authid WHERE rolname = 'app'", &[]).await.unwrap().get(0);
    assert!(stored.starts_with("SCRAM-SHA-256$"), "{stored}");
    let wrong = a.database_url.replace(&a.instance.password, "wrong");
    assert!(connect(&wrong).await.is_err());

    // A named instance with a TTL, isolated from the first.
    let b = d.provision(&CreateInstanceRequest { ttl_secs: Some(3600), ..req(Some("b")) }).await.unwrap();
    assert_eq!(b.instance.expires_at, Some(b.instance.created_at + 3600));
    assert_eq!(count_items(&connect(&b.database_url).await.unwrap()).await, 5);
    assert!(b.created);
    // Creating it again returns the same instance, untouched: same port, password and expiry,
    // whatever the request's other fields say.
    let retry = CreateInstanceRequest { ttl_secs: Some(60), template: Some("nope".into()), ..req(Some("b")) };
    let again = d.provision(&retry).await.unwrap();
    assert!(!again.created);
    assert_eq!(again.database_url, b.database_url);
    assert_eq!(
        (again.instance.port, again.instance.expires_at, again.instance.created_at),
        (b.instance.port, b.instance.expires_at, b.instance.created_at)
    );
    assert_eq!(d.state.instances().unwrap().len(), 2);
    // Two concurrent creates of one name: one provisions, the other waits for it and gets it.
    let e = req(Some("e"));
    let (x, y) = tokio::join!(d.provision(&e), d.provision(&e));
    let (x, y) = (x.unwrap(), y.unwrap());
    assert!(x.created != y.created, "exactly one created it");
    assert_eq!((x.database_url, x.instance.status), (y.database_url, InstanceStatus::Ready));
    d.destroy("e").await.unwrap();

    // v2 becomes the head; new instances get it, existing ones keep v1.
    let v2 = env.import("app", "v2.dump").await.unwrap();
    assert_eq!(d.state.head("app").unwrap().unwrap().id, v2);
    let c = d.provision(&req(Some("c"))).await.unwrap();
    assert_eq!(c.instance.template_id, v2);
    assert_eq!(count_items(&connect(&c.database_url).await.unwrap()).await, 7);
    assert_eq!(count_items(&ca).await, 6);

    // Destroy frees the dataset, row and port.
    drop(ca);
    drop(su);
    d.destroy(&a.instance.name).await.unwrap();
    assert!(d.state.instance(&a.instance.name).unwrap().is_none());
    assert!(!env.datasets("instances").await.contains(&d.instance_dataset(&a.instance.name)));
    assert!(connect(&a.database_url).await.is_err());
    assert!(matches!(d.destroy(&a.instance.name).await, Err(Error::InstanceNotFound(_))));
    let e = d.provision(&req(Some("e"))).await.unwrap();
    assert_eq!(e.instance.port, a.instance.port);

    for name in ["b", "c", "e"] {
        d.destroy(name).await.unwrap();
    }
    assert!(env.datasets("instances").await.is_empty());
    env.assert_no_servers();
}

#[tokio::test(flavor = "multi_thread")]
async fn import_failures_leave_nothing_behind() {
    let hook = std::env::temp_dir().join(format!("pgzfsd-hook-{}.sql", std::process::id()));
    std::fs::write(&hook, "SELECT 1/0").unwrap();
    let env = Env::new(16200, &format!(r#"post_restore_sql = ["{}"]"#, hook.display()), "").await;
    let d = env.d();
    env.make_dump("ok.dump", SHOP_V2).await;
    env.make_dump("ext.dump", "CREATE EXTENSION pgcrypto; CREATE TABLE t (h bytea DEFAULT digest('x','sha256'));")
        .await;
    std::fs::write(env.imports().join("garbage.dump"), b"PGDMP not really a dump").unwrap();
    std::fs::write(env.root.path().join("outside.dump"), b"").unwrap();

    // Rejected before anything is recorded.
    assert!(matches!(d.start_import("app", Path::new("../outside.dump")), Err(Error::ImportPathOutsideRoot(_))));
    assert!(matches!(d.start_import("App", Path::new("ok.dump")), Err(Error::InvalidName(_))));
    assert!(d.state.templates(None).unwrap().is_empty());

    // Unreadable dump, extension not allowed, failing hook: each fails and cleans up.
    let garbage = env.import("app", "garbage.dump").await.unwrap_err();
    assert!(garbage.to_string().contains("pg_restore --list"), "{garbage}");
    let ext = env.import("app", "ext.dump").await.unwrap_err();
    assert!(matches!(&ext, Error::DumpRejected(m) if m.contains("pgcrypto")), "{ext}");
    let hook_err = env.import("app", "ok.dump").await.unwrap_err();
    assert!(hook_err.to_string().contains("division by zero"), "{hook_err}");

    let templates = d.state.templates(Some("app")).unwrap();
    assert_eq!(templates.len(), 3);
    assert!(templates.iter().all(|t| t.status == TemplateStatus::Failed && t.error.is_some()));
    assert!(d.state.head("app").unwrap().is_none());
    assert!(env.datasets("templates").await.is_empty());
    env.assert_no_servers();
    // The job log keeps the server log of the failed attempt.
    let job_logs: Vec<String> = std::fs::read_dir(env.root.path().join("state/logs"))
        .unwrap()
        .map(|e| std::fs::read_to_string(e.unwrap().path()).unwrap())
        .collect();
    assert!(job_logs.iter().any(|l| l.contains("division by zero") && l.contains("---- server log ----")));

    // With a working hook the same dump imports, and the hook's changes are in the template.
    std::fs::write(&hook, "UPDATE items SET name = 'anonymised'").unwrap();
    env.import("app", "ok.dump").await.unwrap();
    let inst = d.provision(&req(Some("x"))).await.unwrap();
    let client = connect(&inst.database_url).await.unwrap();
    let names: i64 = client.query_one("SELECT count(DISTINCT name) FROM items", &[]).await.unwrap().get(0);
    assert_eq!(names, 1);
    drop(client);
    d.destroy("x").await.unwrap();
    std::fs::remove_file(&hook).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn provision_failures_ports_and_concurrency() {
    let env = Env::new(16300, "", "").await;
    let d = env.d();
    assert!(matches!(d.provision(&req(None)).await, Err(Error::NoTemplate(_))));
    env.make_dump("v2.dump", SHOP_V2).await;
    env.import("app", "v2.dump").await.unwrap();
    assert!(matches!(
        d.provision(&CreateInstanceRequest { template: Some("nope".into()), ..req(None) }).await,
        Err(Error::NoTemplate(_))
    ));
    assert!(matches!(d.provision(&req(Some("Bad_Name"))).await, Err(Error::InvalidName(_))));

    // A port taken by another program is skipped.
    let squatter = std::net::TcpListener::bind(("0.0.0.0", env.port_start)).unwrap();
    let a = d.provision(&req(Some("a"))).await.unwrap();
    assert_eq!(a.instance.port, env.port_start + 1);
    drop(squatter);

    // A dataset of that name already exists (with no row): the clone fails, and the
    // foreign dataset is left alone.
    let foreign = d.instance_dataset("taken");
    d.zfs.create(&foreign, &Default::default()).await.unwrap();
    std::fs::write(d.zfs.mountpoint(&foreign).await.unwrap().join("precious"), "keep").unwrap();
    assert!(d.provision(&req(Some("taken"))).await.is_err());
    assert!(d.state.instance("taken").unwrap().is_none());
    assert!(d.zfs.mountpoint(&foreign).await.unwrap().join("precious").exists());
    d.zfs.destroy_recursive(&foreign).await.unwrap();

    // Concurrent provisions get distinct names and ports, and all work.
    let mut set = tokio::task::JoinSet::new();
    for _ in 0..4 {
        let d = Arc::clone(env.d());
        set.spawn(async move { d.provision(&req(None)).await });
    }
    let mut ports = std::collections::BTreeSet::new();
    while let Some(res) = set.join_next().await {
        let p = res.unwrap().unwrap();
        assert_eq!(count_items(&connect(&p.database_url).await.unwrap()).await, 7);
        ports.insert(p.instance.port);
    }
    assert_eq!(ports.len(), 4);
    assert!(!ports.contains(&a.instance.port));
    // max_instances = 5.
    assert!(matches!(d.provision(&req(None)).await, Err(Error::InstanceLimit(5))));

    for inst in d.state.instances().unwrap() {
        d.destroy(&inst.name).await.unwrap();
    }
    env.assert_no_servers();
}

/// Concurrent creates of one name all wait for the one that provisions it and get its instance,
/// even when they queue behind other provisions for a slot, ask for a template that doesn't exist,
/// or the first one's instance takes the last of `max_instances`.
#[tokio::test(flavor = "multi_thread")]
async fn concurrent_creates_of_one_name_provision_it_once() {
    let env = Env::new(18100, "max_concurrent_provisions = 1", "").await;
    let d = env.d();
    env.make_dump("v2.dump", SHOP_V2).await;
    env.import("app", "v2.dump").await.unwrap();
    for name in ["a", "b", "c"] {
        d.provision(&req(Some(name))).await.unwrap();
    }
    // An unrelated provision holds the only slot (its row is the 4th of max_instances = 5).
    Faults::set(&env.faults.pause_after_clone, true);
    let blocker = tokio::spawn({
        let d = Arc::clone(d);
        async move { d.provision(&req(Some("blocker"))).await }
    });
    env.faults.clone_paused.notified().await;
    Faults::set(&env.faults.pause_after_clone, false);

    let create = |r: CreateInstanceRequest| {
        let d = Arc::clone(d);
        tokio::spawn(async move { d.provision(&r).await })
    };
    let first = create(req(Some("z")));
    tokio::time::sleep(std::time::Duration::from_millis(200)).await; // `first` is waiting for the slot
    let others = [
        create(req(Some("z"))),
        create(CreateInstanceRequest { template: Some("nope".into()), ttl_secs: Some(60), ..req(Some("z")) }),
        create(req(Some("z"))),
    ];
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(others.iter().all(|t| !t.is_finished()), "all wait for the first create");
    blocker.abort();
    let _ = blocker.await;

    let first = first.await.unwrap().unwrap();
    assert!(first.created);
    assert_eq!(first.instance.status, InstanceStatus::Ready);
    for other in others {
        let other = other.await.unwrap().unwrap();
        assert!(!other.created);
        assert_eq!((other.database_url, other.instance.status), (first.database_url.clone(), InstanceStatus::Ready));
    }
    assert_eq!(count_items(&connect(&first.database_url).await.unwrap()).await, 7);

    for inst in d.state.instances().unwrap() {
        d.destroy(&inst.name).await.unwrap();
    }
    assert!(env.datasets("instances").await.is_empty());
    env.assert_no_servers();
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_start_leaves_nothing_behind() {
    // An instance setting Postgres rejects: import works (it has its own settings), provision
    // fails at start.
    let env = Env::new(16400, "", "[instance_profile]\nshared_buffers = \"bogus\"\n").await;
    let d = env.d();
    env.make_dump("v2.dump", SHOP_V2).await;
    env.import("app", "v2.dump").await.unwrap();
    let err = d.provision(&req(Some("a"))).await.unwrap_err();
    assert!(err.to_string().contains("shared_buffers"), "{err}");
    assert!(d.state.instances().unwrap().is_empty());
    assert!(env.datasets("instances").await.is_empty());
    env.assert_no_servers();
    // The template is still intact for the next attempt.
    assert!(d.zfs.clones_of(&d.state.head("app").unwrap().unwrap().snapshot).await.unwrap().is_empty());
}

/// A dataset already at a new instance's name: a leftover tagged as an instance (here one with
/// its server still running) is destroyed and the create goes on; anything else is never
/// touched, and the create fails with `dataset_exists`.
#[tokio::test(flavor = "multi_thread")]
async fn create_clears_leftover_datasets() {
    let env = Env::new(18200, "", "").await;
    let d = env.d();
    env.make_dump("v2.dump", SHOP_V2).await;
    env.import("app", "v2.dump").await.unwrap();

    // A running instance whose row is gone.
    let old = d.provision(&req(Some("a"))).await.unwrap();
    let old_cluster = env.cluster_of("a").await;
    let old_pid = old_cluster.running_pid().unwrap().expect("server running");
    env.tamper("DELETE FROM instances WHERE name = 'a'");
    let new = d.provision(&req(Some("a"))).await.unwrap();
    assert!(new.created);
    assert_ne!(new.instance.id, old.instance.id);
    let ds = d.instance_dataset("a");
    assert_eq!(d.zfs.prop(&ds, props::ID).await, Some(new.instance.id.to_string()));
    let pid = env.cluster_of("a").await.running_pid().unwrap().expect("server running");
    assert_ne!(pid, old_pid);
    assert_eq!(count_items(&connect(&new.database_url).await.unwrap()).await, 7);

    // A tagged but stopped leftover with no server in it.
    let ghost = d.instance_dataset("ghost");
    let tags = BTreeMap::from([
        (props::KIND.to_owned(), "instance".to_owned()),
        (props::ID.to_owned(), Uuid::new_v4().to_string()),
    ]);
    d.zfs.create(&ghost, &tags).await.unwrap();
    let ghost_inst = d.provision(&req(Some("ghost"))).await.unwrap();
    assert_eq!(ghost_inst.instance.status, InstanceStatus::Ready);

    // Untagged, or tagged as something else: kept, and the create fails without leaving a row.
    let template_tags = BTreeMap::from([
        (props::KIND.to_owned(), "template".to_owned()),
        (props::ID.to_owned(), Uuid::new_v4().to_string()),
    ]);
    for (name, tags) in [("manual", BTreeMap::new()), ("odd", template_tags)] {
        let ds = d.instance_dataset(name);
        d.zfs.create(&ds, &tags).await.unwrap();
        let marker = d.zfs.mountpoint(&ds).await.unwrap().join("precious");
        std::fs::write(&marker, "keep").unwrap();
        let err = d.provision(&req(Some(name))).await.unwrap_err();
        assert!(matches!(&err, Error::DatasetExists(got) if *got == ds), "{err}");
        assert_eq!(pgzfsd::api::status_of(&err), (axum::http::StatusCode::CONFLICT, "dataset_exists"));
        assert!(d.state.instance(name).unwrap().is_none());
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "keep");
        d.zfs.destroy_recursive(&ds).await.unwrap();
    }

    d.destroy("a").await.unwrap();
    d.destroy("ghost").await.unwrap();
    assert!(env.datasets("instances").await.is_empty());
    env.assert_no_servers();
}

/// A directory-format dump (the format parallel pg_dump writes) whose extension lives in its own
/// schema: the schema is restored first, owned by the app role, and the extension lands in it.
#[tokio::test(flavor = "multi_thread")]
async fn directory_dump_with_extension_in_its_own_schema() {
    let env = Env::new(
        16500,
        r#"template_extensions = ["pgcrypto"]
import_jobs = 3"#,
        "",
    )
    .await;
    let d = env.d();
    env.make_dump_as(
        "shopdir",
        "CREATE SCHEMA ext;
         CREATE EXTENSION pgcrypto SCHEMA ext;
         CREATE SCHEMA shop;
         COMMENT ON SCHEMA shop IS 'the shop';
         CREATE TABLE shop.items (id int PRIMARY KEY, h bytea DEFAULT ext.digest('x', 'sha256'));
         INSERT INTO shop.items (id) SELECT g FROM generate_series(1, 100) g;
         CREATE TABLE shop.orders (id int PRIMARY KEY, item int REFERENCES shop.items);
         INSERT INTO shop.orders SELECT g, g FROM generate_series(1, 50) g;",
        "d",
    )
    .await;
    assert!(env.imports().join("shopdir").is_dir());
    env.import("app", "shopdir").await.unwrap();

    let inst = d.provision(&req(Some("x"))).await.unwrap();
    let c = connect(&inst.database_url).await.unwrap();
    let row = c
        .query_one(
            "SELECT (SELECT count(*) FROM shop.orders),
                    (SELECT nspowner::regrole::text FROM pg_namespace WHERE nspname = 'shop'),
                    (SELECT extnamespace::regnamespace::text FROM pg_extension WHERE extname = 'pgcrypto'),
                    obj_description('shop'::regnamespace)",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(row.get::<_, i64>(0), 50);
    assert_eq!(row.get::<_, String>(1), "app");
    assert_eq!(row.get::<_, String>(2), "ext");
    assert_eq!(row.get::<_, String>(3), "the shop");
    let len: i32 =
        c.query_one("INSERT INTO shop.items (id) VALUES (101) RETURNING length(h)", &[]).await.unwrap().get(0);
    assert_eq!(len, 32);
    drop(c);
    d.destroy("x").await.unwrap();
}

/// If undoing a failed provision fails too, the row stays (as `failed`) so destroy can finish
/// the job; deleting it would strand a dataset no command could reach.
#[tokio::test(flavor = "multi_thread")]
async fn failed_cleanup_keeps_the_row_for_destroy() {
    let env = Env::new(16600, "", "[instance_profile]\nshared_buffers = \"bogus\"\n").await;
    let d = env.d();
    env.make_dump("v2.dump", SHOP_V2).await;
    env.import("app", "v2.dump").await.unwrap();

    d.zfs.set_fail_destroy(true);
    assert!(d.provision(&req(Some("a"))).await.is_err());
    let row = d.state.instance("a").unwrap().expect("row kept");
    assert_eq!(row.status, InstanceStatus::Failed);
    assert!(row.error.as_deref().unwrap().contains("cleanup failed"), "{:?}", row.error);
    assert!(env.datasets("instances").await.contains(&d.instance_dataset("a")));
    // The name stays taken until the leftovers are gone: creating it returns the failed row.
    let again = d.provision(&req(Some("a"))).await.unwrap();
    assert_eq!((again.created, again.instance.status), (false, InstanceStatus::Failed));

    // Destroy fails while the fault lasts, keeping the row; then succeeds.
    assert!(d.destroy("a").await.is_err());
    assert_eq!(d.state.instance("a").unwrap().unwrap().status, InstanceStatus::Destroying);
    d.zfs.set_fail_destroy(false);
    d.destroy("a").await.unwrap();
    assert!(d.state.instance("a").unwrap().is_none());
    assert!(env.datasets("instances").await.is_empty());
    env.assert_no_servers();
}

/// Destroy finishes the job whatever state a crash left: a dataset already gone, or a row
/// still marked `provisioning`.
#[tokio::test(flavor = "multi_thread")]
async fn destroy_is_idempotent_over_leftovers() {
    let env = Env::new(16700, "", "").await;
    let d = env.d();
    env.make_dump("v2.dump", SHOP_V2).await;
    env.import("app", "v2.dump").await.unwrap();

    // Dataset destroyed behind the daemon's back.
    let a = d.provision(&req(Some("a"))).await.unwrap();
    let ds = d.instance_dataset("a");
    let cluster = d.cluster_at(&d.zfs.mountpoint(&ds).await.unwrap());
    cluster.stop(pgzfsd::pg::cluster::StopMode::Fast, TIMEOUT).await.unwrap();
    d.zfs.destroy_recursive(&ds).await.unwrap();
    d.destroy("a").await.unwrap();
    assert!(d.state.instance("a").unwrap().is_none());

    // A row left in `provisioning`, with its server still running.
    let b = d.provision(&req(Some("b"))).await.unwrap();
    d.state.set_instance_status("b", InstanceStatus::Provisioning, None).unwrap();
    d.destroy("b").await.unwrap();
    assert!(d.state.instance("b").unwrap().is_none());
    assert!(connect(&b.database_url).await.is_err());
    assert!(env.datasets("instances").await.is_empty());
    env.assert_no_servers();
    let _ = a;
}

/// PostgreSQL 18's `pg_dump --statistics` adds STATISTICS DATA entries; they are restored as the
/// app role (which owns the tables) in the main pass.
#[tokio::test(flavor = "multi_thread")]
async fn dump_with_statistics() {
    let env = Env::new(18000, "", "").await;
    let d = env.d();
    env.make_dump_with("stats.dump", SHOP_V2, &["--format=c", "--statistics"]).await;
    let toc = d.cluster_at(env.root.path()).read_toc(&env.imports().join("stats.dump")).await.unwrap();
    assert!(toc.contains("STATISTICS DATA public items"), "{toc}");
    env.import("app", "stats.dump").await.unwrap();
    let a = d.provision(&req(Some("a"))).await.unwrap();
    let client = connect(&a.database_url).await.unwrap();
    assert_eq!(count_items(&client).await, 7);
    let tuples: f32 =
        client.query_one("SELECT reltuples FROM pg_class WHERE relname = 'items'", &[]).await.unwrap().get(0);
    assert_eq!(tuples, 7.0);
    d.destroy("a").await.unwrap();
    env.assert_no_servers();
}
