use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use clap::Parser;
use tokio_util::sync::CancellationToken;

use pgzfsd::config::{Config, ZfsBackend};
use pgzfsd::daemon::{Daemon, StateDirLock};
use pgzfsd::resources::{Enforcement, SystemdHost};
use pgzfsd::zfs::{cli::CliZfs, fake::FakeZfs, AnyZfs};
use pgzfsd::{api, systemd};

/// Provisions isolated PostgreSQL instances from ZFS clones of imported template databases.
#[derive(Debug, Parser)]
#[command(version)]
struct Args {
    #[arg(long, default_value = "/etc/pgzfsd/config.toml")]
    config: PathBuf,
    /// Validate the configuration and exit.
    #[arg(long)]
    check_config: bool,
    /// Print the SHA-256 digest of a bearer token read from stdin (for auth.token_sha256) and
    /// exit.
    #[arg(long, conflicts_with = "check_config")]
    hash_token: bool,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    let args = Args::parse();
    if args.hash_token {
        let mut token = String::new();
        std::io::stdin().read_line(&mut token)?;
        println!("{}", api::token_digest_hex(token.trim_end_matches(['\n', '\r'])));
        return Ok(());
    }
    let cfg = Config::load(&args.config).with_context(|| format!("loading {}", args.config.display()))?;
    tracing::info!(pool_root = %cfg.pool_root, pg_major = cfg.pg_major, "configuration loaded");
    if args.check_config {
        if cfg.resources.enforcement == Enforcement::Systemd {
            let host = SystemdHost::detect().await?;
            tracing::info!(systemd = host.version, "instance scopes can be created here");
        }
        return Ok(());
    }

    // First the lock: a second daemon must not touch the ZFS backend (or anything else) either.
    let lock = StateDirLock::acquire(&cfg)?;
    let zfs = match &cfg.zfs {
        ZfsBackend::Cli {} => AnyZfs::Cli(CliZfs::default()),
        ZfsBackend::Fake { root } => {
            tracing::warn!(root = %root.display(), "using the FAKE ZFS backend: directories, no copy-on-write; for development and tests only");
            AnyZfs::Fake(FakeZfs::open(root)?)
        }
    };
    let daemon = Arc::new(Daemon::open_locked(lock, cfg.clone(), zfs).await.context("starting the daemon")?);
    daemon.recover().await.context("startup reconciliation")?;
    // Bind before starting the background loops: a bind failure then exits without the
    // supervisor having restarted anything.
    let listeners = api::bind(&cfg).await.context("binding the API listeners")?;
    let background = daemon.spawn_background();

    let shutdown = CancellationToken::new();
    tokio::spawn(stop_on_signal(shutdown.clone()));
    systemd::notify("READY=1");
    tracing::info!("ready");
    let served = api::serve(Arc::clone(&daemon), listeners, shutdown).await;
    background.shutdown().await;
    // Postgres servers keep running (the unit uses KillMode=process) and are adopted at the
    // next start; imports cut off here are marked failed then.
    tracing::info!("stopped");
    Ok(served?)
}

async fn stop_on_signal(shutdown: CancellationToken) {
    use tokio::signal::unix::{signal, SignalKind};
    let (Ok(mut term), Ok(mut int)) = (signal(SignalKind::terminate()), signal(SignalKind::interrupt())) else {
        tracing::error!("cannot install signal handlers");
        return;
    };
    tokio::select! {
        _ = term.recv() => tracing::info!("SIGTERM: shutting down"),
        _ = int.recv() => tracing::info!("SIGINT: shutting down"),
    }
    systemd::notify("STOPPING=1");
    shutdown.cancel();
}
