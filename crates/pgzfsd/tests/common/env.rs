//! A daemon over [`FlakyZfs`] in a fresh temp root, for the ops end-to-end tests.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use pgzfs_types::CreateInstanceRequest;
use pgzfsd::config::Config;
use pgzfsd::daemon::Daemon;
use pgzfsd::zfs::Zfs;

use super::pool::TestPool;

use super::*;

pub type D = Daemon<FlakyZfs>;

/// The daemon listens on 127.0.0.1 with ports `port_start..port_start+9`. `extra` holds extra
/// top-level config keys; `tables` replaces the default `[instance_profile]`.
pub struct Env {
    /// Declared first so it is dropped first: on real ZFS its dataset goes before the temp dir.
    pub pool: TestPool,
    pub root: tempfile::TempDir,
    daemon: Option<Arc<D>>,
    pub port_start: u16,
    config: String,
    pub faults: Arc<Faults>,
}

impl Drop for Env {
    fn drop(&mut self) {
        stop_all_under(self.root.path());
        stop_all_under(&self.pool.data_root);
    }
}

impl Env {
    pub async fn new(port_start: u16, extra: &str, tables: &str) -> Env {
        require_root();
        let root = temp_root();
        let pool = TestPool::new(&root.path().join("z"), "tank/p").await;
        let imports = root.path().join("imports");
        std::fs::create_dir(&imports).unwrap();
        pg_user().chown(&imports).unwrap();
        let text = format!(
            r#"{extra}
pool_root = "{pool_root}"
state_dir = "{state}"
pg_bin_dir = "{bin}"
pg_major = {pg_major}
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
            pool_root = pool.pool_root,
            pg_major = pg_major(),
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
        let mut env = Env { pool, root, daemon: None, port_start, config: text + tables, faults: Default::default() };
        env.daemon = Some(Arc::new(env.open().await));
        env
    }

    async fn open(&self) -> D {
        let cfg = Config::parse(&self.config).unwrap();
        let zfs = FlakyZfs::with_faults(self.pool.zfs(), Arc::clone(&self.faults));
        Daemon::open(cfg, zfs).await.unwrap()
    }

    pub fn d(&self) -> &Arc<D> {
        self.daemon.as_ref().expect("daemon is open")
    }

    /// Simulate a daemon restart: drop the daemon (it must not be shared any more: an aborted
    /// task's clone, say, must be gone) and its backend, then open both again from disk. Servers
    /// keep running, as with `KillMode=process`. Faults carry over.
    pub async fn restart(&mut self) {
        let d = self.daemon.take().expect("daemon is open");
        let Ok(d) = Arc::try_unwrap(d) else { panic!("daemon still shared at restart") };
        drop(d);
        // Other tests in this binary fork children (run-as-`postgres` commands) concurrently. A
        // child forked just before the drop holds a copy of the lock file's descriptor until it
        // execs (close-on-exec), so the lock can outlive the daemon briefly. A real restart is a
        // new process and has no such window.
        let cfg = || Config::parse(&self.config).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let d = loop {
            let zfs = FlakyZfs::with_faults(self.pool.zfs(), Arc::clone(&self.faults));
            match Daemon::open(cfg(), zfs).await {
                Err(pgzfsd::Error::AlreadyRunning(_)) if std::time::Instant::now() < deadline => {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await
                }
                r => break r.unwrap(),
            }
        };
        self.daemon = Some(Arc::new(d));
    }

    /// Change the config used from the next [`Env::restart`] on: replace `from` (which must be
    /// in it) with `to`.
    pub fn edit_config(&mut self, from: &str, to: &str) {
        assert!(self.config.contains(from), "{from:?} not in the config");
        self.config = self.config.replace(from, to);
    }

    /// Run SQL directly against the state database, behind the daemon's back.
    pub fn tamper(&self, sql: &str) {
        let conn = rusqlite::Connection::open(self.root.path().join("state/state.db")).unwrap();
        conn.execute_batch(sql).unwrap();
    }

    pub fn imports(&self) -> PathBuf {
        self.root.path().join("imports")
    }

    /// Build a custom-format dump `file` in the import dir from `sql` run in a scratch cluster.
    pub async fn make_dump(&self, file: &str, sql: &str) {
        self.make_dump_as(file, sql, "c").await
    }

    /// Like [`Env::make_dump`] with a `pg_dump --format` (`c` custom, `d` directory).
    pub async fn make_dump_as(&self, file: &str, sql: &str, format: &str) {
        self.make_dump_with(file, sql, &[&format!("--format={format}")]).await
    }

    /// Like [`Env::make_dump`] with these `pg_dump` arguments (a format included).
    pub async fn make_dump_with(&self, file: &str, sql: &str, pg_dump_args: &[&str]) {
        let src = cluster(&self.root.path().join(format!("src-{file}")));
        prepare(&src);
        src.initdb(&initdb_opts()).await.unwrap();
        let _guard = StopOnDrop(src.clone());
        src.start(&socket_only(&src, 5432), TIMEOUT).await.unwrap();
        src.connect(5432, "postgres").await.unwrap().batch_execute("CREATE DATABASE shop").await.unwrap();
        src.connect(5432, "shop").await.unwrap().batch_execute(sql).await.unwrap();
        let mut cmd = src.user.command(src.bins.tool("pg_dump"), &src.layout.root);
        cmd.arg("--host")
            .arg(src.layout.run_dir())
            .args(["--port=5432", "--username=postgres"])
            .args(pg_dump_args)
            .arg("-f")
            .arg(self.imports().join(file))
            .arg("shop");
        pgzfsd::pg::runas::run(cmd, "pg_dump", TIMEOUT).await.unwrap();
        stop(&src).await;
        std::fs::remove_dir_all(&src.layout.root).unwrap();
    }

    pub async fn import(&self, name: &str, file: &str) -> pgzfsd::Result<uuid::Uuid> {
        let started = self.d().start_import(name, Path::new(file))?;
        started.handle.await.unwrap()?;
        Ok(started.template_id)
    }

    pub fn pool_root(&self) -> &str {
        &self.pool.pool_root
    }

    /// Datasets below `<pool_root>/<parent>`.
    pub async fn datasets(&self, parent: &str) -> Vec<String> {
        let parent = format!("{}/{parent}", self.pool_root());
        self.d().zfs.list(&parent).await.unwrap().into_iter().map(|d| d.name).filter(|n| *n != parent).collect()
    }

    /// The instance's cluster (its dataset must exist).
    pub async fn cluster_of(&self, name: &str) -> pgzfsd::pg::cluster::Cluster {
        let d = self.d();
        d.cluster_at(&d.zfs.mountpoint(&d.instance_dataset(name)).await.unwrap())
    }

    /// No server process runs anywhere under the root or the datasets' mountpoints.
    pub fn assert_no_servers(&self) {
        let mut procs = pgzfsd::procfs::processes_with_cwd_in(self.root.path());
        if self.pool.is_real() {
            procs.extend(pgzfsd::procfs::processes_with_cwd_in(&self.pool.data_root));
        }
        let procs: Vec<_> =
            procs.into_iter().filter(|p| p.exe.as_ref().is_some_and(|e| e.ends_with("postgres"))).collect();
        assert!(procs.is_empty(), "servers left running: {procs:?}");
    }
}

pub async fn connect(url: &str) -> Result<tokio_postgres::Client, tokio_postgres::Error> {
    let (client, conn) = tokio_postgres::connect(url, tokio_postgres::NoTls).await?;
    tokio::spawn(conn);
    Ok(client)
}

pub fn req(name: Option<&str>) -> CreateInstanceRequest {
    CreateInstanceRequest { name: name.map(str::to_owned), ..Default::default() }
}

pub const SHOP_V1: &str = "
    CREATE EXTENSION pgcrypto;
    CREATE SEQUENCE item_no;
    CREATE TABLE items (id int PRIMARY KEY DEFAULT nextval('item_no'), name text, h bytea DEFAULT digest('x', 'sha256'));
    INSERT INTO items (name) SELECT 'item ' || g FROM generate_series(1, 5) g;
    CREATE VIEW item_names AS SELECT name FROM items;
    COMMENT ON TABLE items IS 'catalogue';";

pub const SHOP_V2: &str = "
    CREATE TABLE items (id serial PRIMARY KEY, name text);
    INSERT INTO items (name) SELECT 'v2 item ' || g FROM generate_series(1, 7) g;";

pub async fn count_items(client: &tokio_postgres::Client) -> i64 {
    client.query_one("SELECT count(*) FROM items", &[]).await.unwrap().get(0)
}
