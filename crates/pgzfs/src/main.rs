//! `pgzfs`: command-line client for pg-zfsd (DESIGN.md §6). Milestone M4 adds the HTTP-over-Unix-
//! socket transport; the command surface is defined here.

use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};
use pgzfs_types::RefreshMode;

#[derive(Debug, Parser)]
#[command(version, about = "Client for the pg-zfsd daemon")]
struct Cli {
    /// Daemon API socket.
    #[arg(long, global = true, env = "PGZFSD_SOCKET", default_value = "/run/pgzfsd/api.sock")]
    socket: PathBuf,
    /// Print raw JSON responses.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Import a pg_dump file (on the daemon host, under import_dir) as the new latest template.
    Import {
        template: String,
        path: String,
        /// Wait for the import job to finish.
        #[arg(long)]
        wait: bool,
    },
    /// List templates.
    Templates { name: Option<String> },
    /// Provision an instance from the latest template.
    Create {
        #[arg(long)]
        template: Option<String>,
        #[arg(long)]
        name: Option<String>,
        /// e.g. 30m, 4h, 2d; 0 for no expiry.
        #[arg(long)]
        ttl: Option<String>,
        /// Print only the DATABASE_URL, for `export DATABASE_URL=$(pgzfs create --print-url)`.
        #[arg(long)]
        print_url: bool,
    },
    /// List instances, or show one.
    Ls { name: Option<String> },
    /// Re-clone an instance, keeping its name, port and credentials.
    Refresh {
        name: String,
        #[arg(long, value_enum, default_value_t = Mode::Latest)]
        mode: Mode,
    },
    /// Push an instance's expiry later.
    Extend { name: String, ttl: String },
    /// Destroy an instance.
    Rm { name: String },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Mode {
    Latest,
    Origin,
}

impl From<Mode> for RefreshMode {
    fn from(m: Mode) -> Self {
        match m {
            Mode::Latest => RefreshMode::Latest,
            Mode::Origin => RefreshMode::Origin,
        }
    }
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    anyhow::bail!(
        "pgzfs client transport is not implemented yet (milestone M4); parsed: {:?}",
        cli.command
    )
}
