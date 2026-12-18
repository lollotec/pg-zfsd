//! End-to-end tests of the HTTP API, the `pgzfs` CLI and the `pgzfsd` binary (DESIGN.md §6),
//! with real PostgreSQL, on FakeZfs or (with PGZFSD_TEST_ZFS_PARENT) real ZFS. Run as root: `cargo test -p pgzfsd --features e2e`.
#![cfg(feature = "e2e")]

mod common;

use std::net::SocketAddr;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use clap::Parser as _;
use common::env::*;
use common::*;
use pgzfs::{Client, Endpoint};
use pgzfs_types::{ImportJobSummary, Instance, InstanceStatus, Template};
use pgzfsd::api;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio_util::sync::CancellationToken;

const TOKEN: &str = "test-token-123";

/// The API served for an [`Env`]'s daemon on a socket in its root, plus TCP on two free ports.
struct Served {
    socket: PathBuf,
    tcp: Vec<SocketAddr>,
    stop: CancellationToken,
    server: tokio::task::JoinHandle<pgzfsd::Result<()>>,
}

async fn serve(env: &Env) -> Served {
    let socket = env.root.path().join("api.sock");
    let unix = api::bind_unix(&socket, Some("postgres")).unwrap();
    let mut tcp = Vec::new();
    for _ in 0..2 {
        tcp.push(tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap());
    }
    let tcp_addr = tcp.iter().map(|l| l.local_addr().unwrap()).collect();
    let listeners = api::Listeners { unix, unix_path: socket.clone(), tcp };
    let stop = CancellationToken::new();
    let server = tokio::spawn(api::serve(Arc::clone(env.d()), listeners, stop.clone()));
    Served { socket, tcp: tcp_addr, stop, server }
}

/// Run the real `pgzfs` command line in-process against `socket`.
async fn cli(socket: &Path, args: &[&str]) -> anyhow::Result<String> {
    let mut argv = vec!["pgzfs", "--socket", socket.to_str().unwrap()];
    argv.extend_from_slice(args);
    let parsed = pgzfs::cli::Cli::try_parse_from(argv)?;
    let mut out = Vec::new();
    pgzfs::cli::run(parsed, &mut out).await?;
    Ok(String::from_utf8(out)?)
}

async fn cli_err(socket: &Path, args: &[&str]) -> String {
    format!("{:#}", cli(socket, args).await.expect_err("command should fail"))
}

/// One raw HTTP/1.1 exchange on the socket (the connection is closed after it).
async fn raw(socket: &Path, request: &str) -> String {
    let mut s = tokio::net::UnixStream::connect(socket).await.unwrap();
    s.write_all(request.as_bytes()).await.unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).await.unwrap();
    out
}

fn post(path: &str, body: &str) -> String {
    format!(
        "POST {path} HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn tables_with_token() -> String {
    format!(
        "[instance_profile]\nshared_buffers = \"16MB\"\nmax_connections = \"20\"\nfsync = \"off\"\n[auth]\ntoken_sha256 = [\"{}\"]\n",
        api::token_digest_hex(TOKEN)
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn lifecycle_through_the_cli() {
    let env = Env::new(17700, "", &tables_with_token()).await;
    env.make_dump("seven.dump", SHOP_V2).await;
    env.make_dump("three.dump", "CREATE TABLE items (id int); INSERT INTO items SELECT generate_series(1, 3);").await;
    let api = serve(&env).await;
    let sock = api.socket.as_path();

    assert!(cli(sock, &["health"]).await.unwrap().starts_with("ok"));
    let out = cli(sock, &["import", "app", "seven.dump", "--wait"]).await.unwrap();
    assert!(out.contains("status    succeeded") && out.contains("template published"), "{out}");
    assert!(cli_err(sock, &["import", "app", "missing.dump"]).await.contains("dump_rejected"));
    assert!(cli_err(sock, &["import", "app", "../state"]).await.contains("import_path_outside_root"));

    // Provision; the URL works.
    let url = cli(sock, &["create", "--name", "a", "--ttl", "1h", "--print-url"]).await.unwrap();
    let url = url.trim();
    assert_eq!(count_items(&connect(url).await.unwrap()).await, 7);
    // Creating it again is idempotent: the same instance, same URL.
    assert_eq!(cli(sock, &["create", "--name", "a", "--print-url"]).await.unwrap().trim(), url);
    assert!(cli_err(sock, &["create", "--name", "Bad"]).await.contains("invalid_name"));
    assert!(cli_err(sock, &["create", "--name", "_a"]).await.contains("invalid_name"));
    // Underscores and dashes are allowed after the first character.
    let other = cli(sock, &["create", "--name", "a_b-c", "--print-url"]).await.unwrap();
    assert_eq!(count_items(&connect(other.trim()).await.unwrap()).await, 7);
    assert_eq!(cli(sock, &["rm", "a_b-c"]).await.unwrap(), "destroyed a_b-c\n");
    assert!(cli_err(sock, &["create", "--template", "nope"]).await.contains("no_template"));

    let ls = cli(sock, &["ls"]).await.unwrap();
    let in_an_hour = ls.contains("in 59m") || ls.contains("in 1h0m");
    assert!(ls.starts_with("NAME") && ls.contains("a ") && ls.contains("ready") && in_an_hour, "{ls}");
    let one = cli(sock, &["ls", "a"]).await.unwrap();
    assert!(one.contains(&format!("url       {url}")), "{one}");
    let listed: Vec<Instance> = serde_json::from_str(&cli(sock, &["--json", "ls"]).await.unwrap()).unwrap();
    assert_eq!((listed.len(), listed[0].status, listed[0].restart_attempts), (1, InstanceStatus::Ready, 0));

    // An import without --wait, followed with `job`.
    let out = cli(sock, &["import", "app", "three.dump"]).await.unwrap();
    let job_id = out.split_whitespace().nth(2).unwrap().to_owned();
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let job = cli(sock, &["job", &job_id]).await.unwrap();
        if job.contains("status    succeeded") {
            assert!(job.contains("source") && job.contains("three.dump"), "{job}");
            break;
        }
        assert!(!job.contains("status    failed") && Instant::now() < deadline, "{job}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(cli_err(sock, &["job", &uuid::Uuid::new_v4().to_string()]).await.contains("job_not_found"));
    // Both imports are listed, oldest first; the rejected ones never became jobs.
    let jobs = cli(sock, &["jobs"]).await.unwrap();
    let lines: Vec<&str> = jobs.lines().collect();
    assert!(lines.len() == 3 && lines[0].starts_with("JOB") && lines[2].starts_with(&job_id), "{jobs}");
    assert!(lines[1].contains("seven.dump") && lines[2].contains("three.dump") && lines[2].contains("succeeded"));
    assert_eq!(cli(sock, &["jobs", "app"]).await.unwrap(), jobs);
    let listed: Vec<ImportJobSummary> = serde_json::from_str(&cli(sock, &["--json", "jobs"]).await.unwrap()).unwrap();
    assert_eq!(listed.last().map(|j| j.job_id.to_string()), Some(job_id.clone()));
    assert!(listed.iter().all(|j| j.template_name == "app" && j.finished_at.is_some()));
    assert!(cli_err(sock, &["jobs", "nope"]).await.contains("no_template"));
    assert!(cli_err(sock, &["jobs", "Bad"]).await.contains("invalid_name"));
    let templates: Vec<Template> =
        serde_json::from_str(&cli(sock, &["--json", "templates", "app"]).await.unwrap()).unwrap();
    assert_eq!(templates.len(), 2);
    assert_eq!(templates.iter().filter(|t| t.is_head).count(), 1);
    assert_eq!(templates.iter().map(|t| t.instance_refs).sum::<u32>(), 1);
    assert!(cli_err(sock, &["templates", "nope"]).await.contains("no_template"));

    // Refresh keeps the URL; extend; destroy.
    let refreshed = cli(sock, &["refresh", "a", "--print-url"]).await.unwrap();
    assert_eq!(refreshed.trim(), url);
    assert_eq!(count_items(&connect(url).await.unwrap()).await, 3);
    let out = cli(sock, &["refresh", "a", "--mode", "origin"]).await.unwrap();
    assert!(out.contains("status    ready"), "{out}");
    let extended = cli(sock, &["extend", "a", "2h"]).await.unwrap();
    assert!(extended.contains("a expires in 1h59m") || extended.contains("a expires in 2h0m"), "{extended}");
    assert!(cli_err(sock, &["extend", "zz", "2h"]).await.contains("instance_not_found"));
    assert_eq!(cli(sock, &["extend", "a", "0"]).await.unwrap(), "a never expires\n");
    // Without enforcement, instances have no limits, and none can be set.
    assert_eq!(cli(sock, &["limits", "a"]).await.unwrap(), "own        none\neffective  none\n");
    let err = cli_err(sock, &["limits", "a", "--memory-max", "1G"]).await;
    assert!(err.contains("invalid_resources") && err.contains("enforcement is \"none\""), "{err}");
    assert!(cli_err(sock, &["create", "--name", "lim", "--tasks-max", "500"]).await.contains("invalid_resources"));
    assert!(cli_err(sock, &["ls", "lim"]).await.contains("instance_not_found"), "a rejected create made nothing");
    assert!(cli_err(sock, &["limits", "zz"]).await.contains("instance_not_found"));
    // Nor any usage to show: there is no scope to read it from.
    let shown: Instance = serde_json::from_str(&cli(sock, &["--json", "ls", "a"]).await.unwrap()).unwrap();
    assert_eq!(shown.usage, None);
    assert!(!cli(sock, &["ls", "a"]).await.unwrap().contains("oom kills"));
    // Restart in place, by name or all ready ones; a failure is reported after the rest.
    assert_eq!(cli(sock, &["restart", "a"]).await.unwrap(), "restarted a\n");
    assert_eq!(cli(sock, &["restart", "--all"]).await.unwrap(), "restarted a\n");
    let restarted: Vec<Instance> =
        serde_json::from_str(&cli(sock, &["--json", "restart", "a"]).await.unwrap()).unwrap();
    assert_eq!((restarted.len(), restarted[0].status), (1, InstanceStatus::Ready));
    let err = cli_err(sock, &["restart", "zz", "a"]).await;
    assert!(err.starts_with("could not restart zz: ") && err.contains("instance_not_found"), "{err}");
    assert_eq!(count_items(&connect(url).await.unwrap()).await, 3);
    assert_eq!(cli(sock, &["rm", "a"]).await.unwrap(), "destroyed a\n");
    assert!(cli_err(sock, &["ls", "a"]).await.contains("instance_not_found"));
    assert_eq!(cli(sock, &["restart", "--all"]).await.unwrap(), "no ready instances\n");
    assert_eq!(cli(sock, &["ls"]).await.unwrap(), "NAME  STATUS  TEMPLATE  PORT  EXPIRES\n");

    api.stop.cancel();
    api.server.await.unwrap().unwrap();
    assert!(!api.socket.exists(), "socket removed at shutdown");
    env.assert_no_servers();
}

#[tokio::test(flavor = "multi_thread")]
async fn http_errors_auth_and_socket_permissions() {
    let env = Env::new(17750, "", &tables_with_token()).await;
    let api = serve(&env).await;
    let sock = api.socket.as_path();

    // The socket is 0660 and owned by the configured group.
    let meta = std::fs::metadata(sock).unwrap();
    assert_eq!(meta.permissions().mode() & 0o777, 0o660);
    assert_eq!(meta.gid(), nix::unistd::Group::from_name("postgres").unwrap().unwrap().gid.as_raw());

    let bad_json = raw(sock, &post("/v1/instances", "{nope")).await;
    assert!(bad_json.starts_with("HTTP/1.1 400") && bad_json.contains("\"bad_request\""), "{bad_json}");
    let bad_mode = raw(sock, &post("/v1/instances/a/refresh", r#"{"mode":"sideways"}"#)).await;
    assert!(bad_mode.starts_with("HTTP/1.1 400"), "{bad_mode}");
    // A misspelt field is rejected, not ignored (which would provision with the default TTL).
    let misspelt = raw(sock, &post("/v1/instances", r#"{"name":"typo","ttl":3600}"#)).await;
    assert!(misspelt.starts_with("HTTP/1.1 400") && misspelt.contains("unknown field"), "{misspelt}");
    let missing = raw(sock, "GET /v2/nothing HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").await;
    assert!(missing.starts_with("HTTP/1.1 404") && missing.contains("\"not_found\""), "{missing}");
    let bad_name = raw(sock, "GET /v1/instances/Bad HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").await;
    assert!(bad_name.starts_with("HTTP/1.1 400") && bad_name.contains("invalid_name"), "{bad_name}");
    let bad_job = raw(sock, "GET /v1/imports/not-a-uuid HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").await;
    assert!(bad_job.starts_with("HTTP/1.1 400"), "{bad_job}");
    let too_big = raw(sock, &post("/v1/instances", &format!("{{\"name\":\"{}\"}}", "a".repeat(100_000)))).await;
    assert!(too_big.starts_with("HTTP/1.1 413") && too_big.contains("payload_too_large"), "{too_big}");

    // Every TCP listener needs a token for the API, not for /healthz.
    assert_eq!(api.tcp.len(), 2);
    for addr in &api.tcp {
        let tcp = |token: Option<&str>| {
            Client::new(Endpoint::from_url(&format!("http://{addr}"), token.map(str::to_owned)).unwrap())
        };
        tcp(None).health().await.unwrap();
        for token in [None, Some("wrong"), Some("")] {
            let err = tcp(token).instances().await.unwrap_err();
            assert_eq!(err.code(), Some("unauthorized"), "{addr} {token:?}: {err}");
        }
        assert!(tcp(Some(TOKEN)).instances().await.unwrap().is_empty());
    }
    // The Unix socket needs none.
    assert!(Client::new(Endpoint::Unix(api.socket.clone())).instances().await.unwrap().is_empty());

    api.stop.cancel();
    api.server.await.unwrap().unwrap();
}

/// A client that disconnects mid-request must not abort the operation (operations are not
/// cancel-safe): the provision completes regardless.
#[tokio::test(flavor = "multi_thread")]
async fn client_disconnect_does_not_cancel_the_operation() {
    let env = Env::new(17800, "", &tables_with_token()).await;
    env.make_dump("seven.dump", SHOP_V2).await;
    env.import("app", "seven.dump").await.unwrap();
    let api = serve(&env).await;
    let d = env.d();

    let mut stream = tokio::net::UnixStream::connect(&api.socket).await.unwrap();
    let req = post("/v1/instances", r#"{"name":"d"}"#).replace("Connection: close\r\n", "");
    stream.write_all(req.as_bytes()).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while d.state.instance("d").unwrap().is_none() {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(d.state.instance("d").unwrap().unwrap().status, InstanceStatus::Provisioning);
    drop(stream);

    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let row = d.state.instance("d").unwrap();
        match row.as_ref().map(|r| r.status) {
            Some(InstanceStatus::Ready) => break,
            Some(InstanceStatus::Provisioning) if Instant::now() < deadline => {}
            other => panic!("provision did not complete: {other:?}"),
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let inst = d.state.instance("d").unwrap().unwrap();
    assert_eq!(count_items(&connect(&d.database_url(&inst)).await.unwrap()).await, 7);
    // Retrying the create returns the instance the first request made: 200, not 201.
    let retry = raw(&api.socket, &post("/v1/instances", r#"{"name":"d"}"#)).await;
    assert!(retry.starts_with("HTTP/1.1 200") && retry.contains(&d.database_url(&inst)), "{retry}");
    d.destroy("d").await.unwrap();
    api.stop.cancel();
    api.server.await.unwrap().unwrap();
}

/// The real binaries' contract with systemd: READY=1 once serving, one daemon per state_dir,
/// SIGTERM stops the daemon but not the databases, and a restart adopts them.
#[tokio::test(flavor = "multi_thread")]
async fn daemon_binary_lifecycle() {
    let env = Env::new(17850, "", "").await;
    env.make_dump("seven.dump", SHOP_V2).await;
    let root = env.root.path();
    let socket = root.join("run/api.sock");
    let config = root.join("pgzfsd.toml");
    let pool = common::pool::TestPool::new(&root.join("bin-zfs"), "tank/bin").await;
    std::fs::write(
        &config,
        format!(
            r#"pool_root = "{pool_root}"
state_dir = "{state}"
pg_bin_dir = "{bin}"
pg_major = {pg_major}
advertise_host = "127.0.0.1"
import_dir = "{imports}"
default_template = "app"
instance_listen_addresses = "127.0.0.1"
hba_allowed_cidrs = ["127.0.0.1/32"]
[port_range]
start = 17890
end = 17899
[instance_profile]
shared_buffers = "16MB"
fsync = "off"
[listen]
unix = "{socket}"
unix_group = "postgres"
{zfs}"#,
            state = root.join("bin-state").display(),
            bin = pg_bin_dir().display(),
            imports = env.imports().display(),
            socket = socket.display(),
            pool_root = pool.pool_root,
            pg_major = pg_major(),
            zfs = pool.config_table(),
        ),
    )
    .unwrap();

    let notify_path = root.join("notify.sock");
    let notify = tokio::net::UnixDatagram::bind(&notify_path).unwrap();
    let start = || {
        tokio::process::Command::new(env!("CARGO_BIN_EXE_pgzfsd"))
            .arg("--config")
            .arg(&config)
            .env("NOTIFY_SOCKET", &notify_path)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    };
    // Skips other notifications (a stopping daemon's STOPPING=1).
    let ready = || async {
        let mut buf = [0u8; 64];
        loop {
            let n =
                tokio::time::timeout(Duration::from_secs(60), notify.recv(&mut buf)).await.expect("READY=1").unwrap();
            if &buf[..n] == b"READY=1" {
                return;
            }
        }
    };

    let mut daemon = start();
    ready().await;
    let meta = std::fs::metadata(&socket).unwrap();
    assert_eq!(meta.permissions().mode() & 0o777, 0o660);
    let out = cli(&socket, &["import", "app", "seven.dump", "--wait"]).await.unwrap();
    assert!(out.contains("succeeded"), "{out}");
    let url = cli(&socket, &["create", "--name", "b", "--print-url"]).await.unwrap().trim().to_owned();
    assert_eq!(count_items(&connect(&url).await.unwrap()).await, 7);

    // A second daemon on the same state_dir refuses to start, touching nothing.
    let second = start().wait_with_output().await.unwrap();
    assert!(!second.status.success());
    let stderr = String::from_utf8_lossy(&second.stderr);
    assert!(stderr.contains("another pgzfsd"), "{stderr}");
    assert!(cli(&socket, &["ls", "b"]).await.unwrap().contains("status    ready"));

    // SIGTERM: the daemon exits cleanly and removes its socket; the database keeps running.
    let terminate = |pid: u32| {
        nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), nix::sys::signal::Signal::SIGTERM).unwrap()
    };
    terminate(daemon.id().unwrap());
    let status = tokio::time::timeout(Duration::from_secs(60), daemon.wait()).await.unwrap().unwrap();
    assert!(status.success(), "{status}");
    assert!(!socket.exists());
    let survivor = connect(&url).await.unwrap();
    assert_eq!(count_items(&survivor).await, 7);

    // Restarted, it adopts the running instance: same server, same connection.
    let mut daemon = start();
    ready().await;
    assert!(cli(&socket, &["ls", "b"]).await.unwrap().contains("status    ready"));
    assert_eq!(count_items(&survivor).await, 7);
    drop(survivor);
    assert_eq!(cli(&socket, &["rm", "b"]).await.unwrap(), "destroyed b\n");
    terminate(daemon.id().unwrap());
    assert!(tokio::time::timeout(Duration::from_secs(60), daemon.wait()).await.unwrap().unwrap().success());
    assert!(connect(&url).await.is_err());
}
