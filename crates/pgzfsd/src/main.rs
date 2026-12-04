use std::path::PathBuf;

use anyhow::Context;
use clap::Parser;

use pgzfsd::config::Config;

/// Provisions isolated PostgreSQL instances from ZFS clones of imported template databases.
#[derive(Debug, Parser)]
#[command(version)]
struct Args {
    #[arg(long, default_value = "/etc/pgzfsd/config.toml")]
    config: PathBuf,
    /// Validate the configuration and exit.
    #[arg(long)]
    check_config: bool,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let args = Args::parse();
    let cfg = Config::load(&args.config)
        .with_context(|| format!("loading {}", args.config.display()))?;
    tracing::info!(pool_root = %cfg.pool_root, pg_major = cfg.pg_major, "configuration loaded");

    if args.check_config {
        return Ok(());
    }

    // M1–M4: open state, reconcile (DESIGN.md §5), start supervisor and reaper, serve the API.
    anyhow::bail!("the daemon is not implemented yet; see docs/DESIGN.md §9 for milestones")
}
