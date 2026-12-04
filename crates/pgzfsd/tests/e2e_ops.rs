//! End-to-end tests of import, provision and destroy (DESIGN.md §4) with FakeZfs and real
//! PostgreSQL. Run as root: `cargo test -p pgzfsd --features e2e`.
#![cfg(feature = "e2e")]

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use common::*;
use pgzfs_types::{CreateInstanceRequest, InstanceStatus, JobStatus, TemplateStatus};
use pgzfsd::config::Config;
use pgzfsd::daemon::Daemon;
use pgzfsd::zfs::fake::FakeZfs;
use pgzfsd::zfs::Zfs;
use pgzfsd::Error;

type D = Daemon<FlakyZfs>;

/// A daemon over FakeZfs in a fresh temp root, listening on 127.0.0.1 with ports
/// `port_start..port_start+9`. `extra` holds extra top-level keys; `tables` replaces the
/// default `[instance_profile]`.
struct Env {
    root: tempfile::TempDir,
    daemon: Arc<D>,
    port_start: u16,
}

impl Drop for Env {
    fn drop(&mut self) {
        stop_all_under(self.root.path());
    }
}

impl Env {
    async fn new(port_start: u16, extra: &str, tables: &str) -> Env {
        require_root();
        let root = temp_root();
        let imports = root.path().join("imports");
        std::fs::create_dir(&imports).unwrap();
        pg_user().chown(&imports).unwrap();
        let text = format!(
            r#"{extra}
pool_root = "tank/p"
state_dir = "{state}"
pg_bin_dir = "{bin}"
pg_major = {PG_MAJOR}
advertise_host = "127.0.0.1"
import_dir = "{imports}"
default_template = "app"
instance_listen_addresses = "127.0.0.1"
hba_allowed_cidrs = ["127.0.0.1/32"]
max_instances = 5
[port_range]
start = {port_start}
end = {port_end}
"#,
            state = root.path().join("state").display(),
            bin = pg_bin_dir().display(),
            imports = imports.display(),
            port_end = port_start + 9,
        );
        let tables = if tables.is_empty() {
            "[instance_profile]\nshared_buffers = \"16MB\"\nmax_connections = \"20\"\nfsync = \"off\"\n"
        } else {
            tables
        };
        let text = text + tables;
        let cfg = Config::parse(&text).unwrap();
        let zfs = FlakyZfs::new(FakeZfs::open(root.path().join("z")).unwrap());
        let daemon = Arc::new(Daemon::open(cfg, zfs).await.unwrap());
        Env { root, daemon, port_start }
    }

    fn imports(&self) -> PathBuf {
        self.root.path().join("imports")
    }

    /// Build a custom-format dump `file` in the import dir from `sql` run in a scratch cluster.
    async fn make_dump(&self, file: &str, sql: &str) {
        self.make_dump_as(file, sql, "c").await
    }

    /// Like [`Env::make_dump`] with a `pg_dump --format` (`c` custom, `d` directory).
    async fn make_dump_as(&self, file: &str, sql: &str, format: &str) {
        let src = cluster(&self.root.path().join(format!("src-{file}")));
        prepare(&src);
        src.initdb(&initdb_opts()).await.unwrap();
        let _guard = StopOnDrop(src.clone());
        src.start(&socket_only(&src, 5432), TIMEOUT).await.unwrap();
        src.connect(5432, "postgres").await.unwrap().batch_execute("CREATE DATABASE shop").await.unwrap();
        src.connect(5432, "shop").await.unwrap().batch_execute(sql).await.unwrap();
        let mut cmd = src.user.command(src.bins.tool("pg_dump"), &src.layout.root);
        cmd.arg("--host").arg(src.layout.run_dir()).args(["--port=5432", "--username=postgres"])
            .arg(format!("--format={format}")).arg("-f").arg(self.imports().join(file)).arg("shop");
        pgzfsd::pg::runas::run(cmd, "pg_dump", TIMEOUT).await.unwrap();
        stop(&src).await;
        std::fs::remove_dir_all(&src.layout.root).unwrap();
    }

    async fn import(&self, name: &str, file: &str) -> pgzfsd::Result<uuid::Uuid> {
        let started = self.daemon.start_import(name, Path::new(file))?;
        started.handle.await.unwrap()?;
        Ok(started.template_id)
    }

    async fn datasets(&self, parent: &str) -> Vec<String> {
        let parent = format!("tank/p/{parent}");
        self.daemon.zfs.list(&parent).await.unwrap().into_iter().map(|d| d.name).filter(|n| *n != parent).collect()
    }

    /// No server process runs anywhere under the root.
    fn assert_no_servers(&self) {
        let procs: Vec<_> = pgzfsd::procfs::processes_with_cwd_in(self.root.path())
            .into_iter()
            .filter(|p| p.exe.as_ref().is_some_and(|e| e.ends_with("postgres")))
            .collect();
        assert!(procs.is_empty(), "servers left running: {procs:?}");
    }
}

async fn connect(url: &str) -> Result<tokio_postgres::Client, tokio_postgres::Error> {
    let (client, conn) = tokio_postgres::connect(url, tokio_postgres::NoTls).await?;
    tokio::spawn(conn);
    Ok(client)
}

fn req(name: Option<&str>) -> CreateInstanceRequest {
    CreateInstanceRequest { name: name.map(str::to_owned), ..Default::default() }
}

const SHOP_V1: &str = "
    CREATE EXTENSION pgcrypto;
    CREATE SEQUENCE item_no;
    CREATE TABLE items (id int PRIMARY KEY DEFAULT nextval('item_no'), name text, h bytea DEFAULT digest('x', 'sha256'));
    INSERT INTO items (name) SELECT 'item ' || g FROM generate_series(1, 5) g;
    CREATE VIEW item_names AS SELECT name FROM items;
    COMMENT ON TABLE items IS 'catalogue';";

const SHOP_V2: &str = "
    CREATE TABLE items (id serial PRIMARY KEY, name text);
    INSERT INTO items (name) SELECT 'v2 item ' || g FROM generate_series(1, 7) g;";

async fn count_items(client: &tokio_postgres::Client) -> i64 {
    client.query_one("SELECT count(*) FROM items", &[]).await.unwrap().get(0)
}

#[tokio::test(flavor = "multi_thread")]
async fn import_provision_destroy_lifecycle() {
    let env = Env::new(16100, r#"template_extensions = ["pgcrypto"]"#, "").await;
    let d = &env.daemon;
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
    assert!(job_log.contains("template published") && job_log.contains("creating extensions {\"pgcrypto\"}"), "{job_log}");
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
    ca.execute("INSERT INTO items (name) VALUES ('only in a')", &[]).await.unwrap();

    // The password was stored as a SCRAM verifier, and only the right one works.
    let a_cluster = d.cluster_at(&d.zfs.mountpoint(&d.instance_dataset(&a.instance.name)).await.unwrap());
    let su = a_cluster.connect(a.instance.port, "postgres").await.unwrap();
    let stored: String = su.query_one("SELECT rolpassword FROM pg_authid WHERE rolname = 'app'", &[]).await.unwrap().get(0);
    assert!(stored.starts_with("SCRAM-SHA-256$"), "{stored}");
    let wrong = a.database_url.replace(&a.instance.password, "wrong");
    assert!(connect(&wrong).await.is_err());

    // A named instance with a TTL, isolated from the first.
    let b = d.provision(&CreateInstanceRequest { ttl_secs: Some(3600), ..req(Some("b")) }).await.unwrap();
    assert_eq!(b.instance.expires_at, Some(b.instance.created_at + 3600));
    assert_eq!(count_items(&connect(&b.database_url).await.unwrap()).await, 5);
    assert!(matches!(d.provision(&req(Some("b"))).await, Err(Error::InstanceExists(_))));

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
    let d = &env.daemon;
    env.make_dump("ok.dump", SHOP_V2).await;
    env.make_dump("ext.dump", "CREATE EXTENSION pgcrypto; CREATE TABLE t (h bytea DEFAULT digest('x','sha256'));").await;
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
    let d = &env.daemon;
    assert!(matches!(d.provision(&req(None)).await, Err(Error::NoTemplate(_))));
    env.make_dump("v2.dump", SHOP_V2).await;
    env.import("app", "v2.dump").await.unwrap();
    assert!(matches!(d.provision(&CreateInstanceRequest { template: Some("nope".into()), ..req(None) }).await, Err(Error::NoTemplate(_))));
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
        let d = Arc::clone(&env.daemon);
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

#[tokio::test(flavor = "multi_thread")]
async fn failed_start_leaves_nothing_behind() {
    // An instance setting Postgres rejects: import works (it has its own settings), provision
    // fails at start.
    let env = Env::new(16400, "", "[instance_profile]\nshared_buffers = \"bogus\"\n").await;
    let d = &env.daemon;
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

/// A directory-format dump (the format parallel pg_dump writes) whose extension lives in its own
/// schema: the schema is restored first, owned by the app role, and the extension lands in it.
#[tokio::test(flavor = "multi_thread")]
async fn directory_dump_with_extension_in_its_own_schema() {
    let env = Env::new(16500, r#"template_extensions = ["pgcrypto"]
import_jobs = 3"#, "").await;
    let d = &env.daemon;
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
    let len: i32 = c.query_one("INSERT INTO shop.items (id) VALUES (101) RETURNING length(h)", &[]).await.unwrap().get(0);
    assert_eq!(len, 32);
    drop(c);
    d.destroy("x").await.unwrap();
}

/// If undoing a failed provision fails too, the row stays (as `failed`) so destroy can finish
/// the job; deleting it would strand a dataset no command could reach.
#[tokio::test(flavor = "multi_thread")]
async fn failed_cleanup_keeps_the_row_for_destroy() {
    let env = Env::new(16600, "", "[instance_profile]\nshared_buffers = \"bogus\"\n").await;
    let d = &env.daemon;
    env.make_dump("v2.dump", SHOP_V2).await;
    env.import("app", "v2.dump").await.unwrap();

    d.zfs.set_fail_destroy(true);
    assert!(d.provision(&req(Some("a"))).await.is_err());
    let row = d.state.instance("a").unwrap().expect("row kept");
    assert_eq!(row.status, InstanceStatus::Failed);
    assert!(row.error.as_deref().unwrap().contains("cleanup failed"), "{:?}", row.error);
    assert!(env.datasets("instances").await.contains(&d.instance_dataset("a")));
    // The name stays taken until the leftovers are gone.
    assert!(matches!(d.provision(&req(Some("a"))).await, Err(Error::InstanceExists(_))));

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
    let d = &env.daemon;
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
