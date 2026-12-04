//! End-to-end tests of `pg::cluster` against real PostgreSQL. Run as root:
//! `cargo test -p pgzfsd --features e2e`.
#![cfg(feature = "e2e")]

mod common;

use std::time::Duration;

use common::*;
use pgzfsd::pg::cluster::StopMode;
use pgzfsd::pg::runas;

/// The privilege path everything else depends on: tools run as `postgres` with no root groups,
/// and the root daemon reaches the superuser over the private socket via the ident map.
#[tokio::test]
async fn privilege_path() {
    require_root();
    let user = pg_user();

    let mut cmd = user.command("id", std::path::Path::new("/"));
    cmd.args(["-u"]);
    let uid = runas::run(cmd, "id -u", TIMEOUT).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&uid.stdout).trim(), user.uid.to_string());
    let mut cmd = user.command("id", std::path::Path::new("/"));
    cmd.args(["-G"]);
    let groups = runas::run(cmd, "id -G", TIMEOUT).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&groups.stdout).trim(), user.gid.to_string(), "supplementary groups leaked");

    bins().verify(&user).await.unwrap();

    let root = temp_root();
    let c = cluster(root.path());
    prepare(&c);
    c.initdb(&initdb_opts()).await.unwrap();
    let _guard = StopOnDrop(c.clone());
    c.start(&socket_only(&c, 5432), TIMEOUT).await.unwrap();
    let pid = c.running_pid().unwrap().expect("postmaster running");

    let client = c.connect(5432, "postgres").await.unwrap();
    let row = client.query_one("SELECT current_user::text, inet_server_port()", &[]).await.unwrap();
    assert_eq!(row.get::<_, String>(0), "postgres");
    // Socket-only: no TCP port.
    assert_eq!(row.get::<_, Option<i32>>(1), None);
    drop(client);

    // Starting twice is refused.
    assert!(c.start(&socket_only(&c, 5432), TIMEOUT).await.is_err());

    stop(&c).await;
    assert!(!pgzfsd::procfs::process_alive(pid), "postmaster still alive after stop");
    assert!(c.server_processes().is_empty());
    // Stopping a stopped cluster is a no-op.
    c.stop(StopMode::Fast, TIMEOUT).await.unwrap();
}

/// Start failures surface the server log.
#[tokio::test]
async fn start_failure_reports_log() {
    require_root();
    let root = temp_root();
    let c = cluster(root.path());
    prepare(&c);
    c.initdb(&initdb_opts()).await.unwrap();
    let _guard = StopOnDrop(c.clone());
    let mut s = socket_only(&c, 5432);
    s.insert("shared_buffers".into(), "not-a-size".into());
    let err = c.start(&s, Duration::from_secs(20)).await.unwrap_err().to_string();
    assert!(err.contains("shared_buffers"), "{err}");
    assert_eq!(c.running_pid().unwrap(), None);
    assert!(c.server_processes().is_empty());
}

/// `stop` escalates to SIGKILL when pg_ctl can't stop the postmaster (simulated with SIGSTOP),
/// and also kills children that outlive it: each child leads its own process group, and a
/// backend busy in a CPU-bound query doesn't notice postmaster death.
#[tokio::test(flavor = "multi_thread")]
async fn stop_escalates_to_kill() {
    require_root();
    let root = temp_root();
    let c = cluster(root.path());
    prepare(&c);
    c.initdb(&initdb_opts()).await.unwrap();
    let _guard = StopOnDrop(c.clone());
    c.start(&socket_only(&c, 5432), TIMEOUT).await.unwrap();
    let pid = c.running_pid().unwrap().unwrap();

    let busy = c.connect(5432, "postgres").await.unwrap();
    let query =
        tokio::spawn(async move { busy.query_one("SELECT count(*) FROM generate_series(1, 100000000000)", &[]).await });
    // Wait for the backend to be running the query.
    let watcher = c.connect(5432, "postgres").await.unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let n: i64 = watcher
            .query_one("SELECT count(*) FROM pg_stat_activity WHERE query LIKE 'SELECT count(*) FROM generate_series%' AND state = 'active'", &[])
            .await
            .unwrap()
            .get(0);
        if n == 1 {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "busy query never started");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    drop(watcher);
    let children_before: Vec<u32> = c.server_processes().into_iter().filter(|p| *p != pid).collect();
    assert!(children_before.len() >= 3, "{children_before:?}");

    nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), nix::sys::signal::Signal::SIGSTOP).unwrap();
    c.stop(StopMode::Fast, Duration::from_secs(2)).await.unwrap();

    assert_eq!(c.running_pid().unwrap(), None);
    assert!(!pgzfsd::procfs::process_alive(pid));
    // What makes a dataset busy is gone when stop returns...
    assert!(c.server_processes().is_empty(), "left: {:?}", c.server_processes());
    // ...and every child has exited or is finishing an exit that already closed its files.
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    for child in children_before {
        while pgzfsd::procfs::process_alive(child) {
            assert!(std::time::Instant::now() < deadline, "child {child} survived");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    assert!(!c.layout.pgdata().join("postmaster.pid").exists());
    assert!(query.await.unwrap().is_err());
}

/// `prepare` refuses to run under a live server (it would delete the socket).
#[tokio::test]
async fn prepare_refuses_running_cluster() {
    require_root();
    let root = temp_root();
    let c = cluster(root.path());
    prepare(&c);
    c.initdb(&initdb_opts()).await.unwrap();
    let _guard = StopOnDrop(c.clone());
    c.start(&socket_only(&c, 5432), TIMEOUT).await.unwrap();
    assert!(c.prepare("", "").is_err());
    assert!(c.layout.run_dir().join(".s.PGSQL.5432").exists());
    stop(&c).await;
}

/// Dump from one cluster, restore into another with the import policy: objects end up owned by
/// the app role, unreadable dumps fail fast, and restore errors fail unless allowed.
#[tokio::test]
async fn restore_round_trip() {
    use pgzfsd::pg::cluster::RestoreOptions;

    require_root();
    let root = temp_root();

    // Source cluster with some data.
    let src = cluster(&root.path().join("src"));
    prepare(&src);
    src.initdb(&initdb_opts()).await.unwrap();
    let _g1 = StopOnDrop(src.clone());
    src.start(&socket_only(&src, 5432), TIMEOUT).await.unwrap();
    let client = src.connect(5432, "postgres").await.unwrap();
    client.batch_execute("CREATE DATABASE shop").await.unwrap();
    let shop = src.connect(5432, "shop").await.unwrap();
    shop.batch_execute(
        "CREATE TABLE items (id int PRIMARY KEY, name text);
         INSERT INTO items SELECT g, 'item ' || g FROM generate_series(1, 500) g;
         CREATE INDEX items_name ON items (name);",
    )
    .await
    .unwrap();
    drop(shop);
    let dumps = root.path().join("dumps");
    std::fs::create_dir(&dumps).unwrap();
    src.user.chown(&dumps).unwrap();
    let dump = dumps.join("shop.dump");
    let mut cmd = src.user.command(src.bins.tool("pg_dump"), root.path());
    cmd.arg("--host")
        .arg(src.layout.run_dir())
        .args(["--port=5432", "--username=postgres", "-Fc", "-f"])
        .arg(&dump)
        .arg("shop");
    pgzfsd::pg::runas::run(cmd, "pg_dump", TIMEOUT).await.unwrap();
    stop(&src).await;

    // Target cluster.
    let dst = cluster(&root.path().join("dst"));
    prepare(&dst);
    dst.initdb(&initdb_opts()).await.unwrap();
    let _g2 = StopOnDrop(dst.clone());
    dst.start(&socket_only(&dst, 5432), TIMEOUT).await.unwrap();
    let client = dst.connect(5432, "postgres").await.unwrap();
    // Separate calls: a multi-statement batch is one implicit transaction, which CREATE DATABASE forbids.
    client.batch_execute("CREATE ROLE app LOGIN").await.unwrap();
    client.batch_execute("CREATE DATABASE app OWNER app").await.unwrap();

    // Garbage is rejected by the fail-fast check.
    let garbage = root.path().join("garbage.dump");
    std::fs::write(&garbage, b"PGDMP not really").unwrap();
    assert!(dst.read_toc(&garbage).await.is_err());
    assert!(dst.read_toc(&dump).await.unwrap().contains("TABLE public items"));

    let opts = RestoreOptions {
        port: 5432,
        database: "app".into(),
        role: "app".into(),
        jobs: 2,
        allow_errors: false,
        list: None,
        timeout: TIMEOUT,
    };
    assert_eq!(dst.restore(&dump, &opts).await.unwrap(), Vec::<String>::new());
    let app = dst.connect(5432, "app").await.unwrap();
    let row = app
        .query_one(
            "SELECT count(*), (SELECT tableowner::text FROM pg_tables WHERE tablename = 'items') FROM items",
            &[],
        )
        .await
        .unwrap();
    assert_eq!((row.get::<_, i64>(0), row.get::<_, String>(1)), (500, "app".to_owned()));

    // Restoring again collides with existing objects: an error by default...
    let err = dst.restore(&dump, &opts).await.unwrap_err().to_string();
    assert!(err.contains("already exists"), "{err}");
    // ...and warnings when allowed.
    let warnings = dst.restore(&dump, &RestoreOptions { allow_errors: true, ..opts }).await.unwrap();
    assert!(!warnings.is_empty() && warnings.iter().any(|w| w.contains("already exists")), "{warnings:?}");
    drop(app);
    drop(client);
    stop(&dst).await;
}

/// FakeZfs with real clusters: a cleanly stopped cluster, snapshotted and cloned twice, gives two
/// independent instances that start without crash recovery; the template can't be destroyed
/// while clones exist.
#[tokio::test]
async fn fake_zfs_clones_are_isolated_clusters() {
    use std::collections::BTreeMap;

    use pgzfsd::pg::cluster::ClusterLayout;
    use pgzfsd::zfs::fake::FakeZfs;
    use pgzfsd::zfs::Zfs;

    require_root();
    let root = temp_root();
    let zfs = FakeZfs::open(root.path().join("z")).unwrap();
    for ds in ["tank/p", "tank/p/t", "tank/p/i"] {
        zfs.create(ds, &BTreeMap::new()).await.unwrap();
    }

    // Template: initdb, add data, clean shutdown, snapshot.
    zfs.create("tank/p/t/v1", &BTreeMap::new()).await.unwrap();
    let t = cluster(&zfs.mountpoint("tank/p/t/v1").await.unwrap());
    prepare(&t);
    t.initdb(&initdb_opts()).await.unwrap();
    let _gt = StopOnDrop(t.clone());
    t.start(&socket_only(&t, 5432), TIMEOUT).await.unwrap();
    t.connect(5432, "postgres")
        .await
        .unwrap()
        .batch_execute("CREATE TABLE marker (v text); INSERT INTO marker VALUES ('template');")
        .await
        .unwrap();
    stop(&t).await;
    assert_eq!(t.control_state().await.unwrap(), "shut down");
    zfs.snapshot("tank/p/t/v1@ready").await.unwrap();

    // Two clones, each with its own fix-ups and port, running at once.
    let mut clones = Vec::new();
    for (name, port) in [("a", 6001u16), ("b", 6002u16)] {
        let ds = format!("tank/p/i/{name}");
        zfs.clone_snapshot("tank/p/t/v1@ready", &ds, &BTreeMap::new()).await.unwrap();
        let c = pgzfsd::pg::cluster::Cluster::new(
            bins(),
            pg_user(),
            ClusterLayout::new(zfs.mountpoint(&ds).await.unwrap()),
        );
        prepare(&c);
        c.start(&socket_only(&c, port), TIMEOUT).await.unwrap();
        clones.push((StopOnDrop(c.clone()), c, port, name));
    }
    for (_, c, port, name) in &clones {
        let client = c.connect(*port, "postgres").await.unwrap();
        client.execute("INSERT INTO marker VALUES ($1)", &[name]).await.unwrap();
    }
    for (_, c, port, name) in &clones {
        let client = c.connect(*port, "postgres").await.unwrap();
        let rows: Vec<String> =
            client.query("SELECT v FROM marker ORDER BY v", &[]).await.unwrap().iter().map(|r| r.get(0)).collect();
        let mut expected = vec!["template".to_owned(), name.to_string()];
        expected.sort();
        assert_eq!(rows, expected);
        // Clean template shutdown: the clone needed no crash recovery.
        let log = std::fs::read_to_string(c.layout.log_file()).unwrap();
        assert!(!log.contains("automatic recovery"), "{log}");
    }

    assert!(zfs.destroy_recursive("tank/p/t/v1").await.is_err());
    // A running instance makes its dataset busy.
    let err = zfs.destroy_recursive("tank/p/i/a").await.unwrap_err().to_string();
    assert!(err.contains("dataset is busy"), "{err}");
    for (_, c, _, name) in &clones {
        stop(c).await;
        zfs.destroy_recursive(&format!("tank/p/i/{name}")).await.unwrap();
    }
    zfs.destroy_recursive("tank/p/t/v1").await.unwrap();
}
