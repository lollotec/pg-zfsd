//! Locating Postgres binaries and checking the major version (DESIGN.md "Defaults").

use std::path::{Path, PathBuf};
use std::time::Duration;

use super::runas::{self, OsUser};
use crate::{Error, Result};

#[derive(Debug, Clone)]
pub struct PgBinaries {
    pub bin_dir: PathBuf,
    pub major: u32,
}

impl PgBinaries {
    pub fn new(bin_dir: impl Into<PathBuf>, major: u32) -> Self {
        Self { bin_dir: bin_dir.into(), major }
    }

    pub fn tool(&self, name: &str) -> PathBuf {
        self.bin_dir.join(name)
    }

    /// Run `postgres --version` as `user` and check it reports the configured major version.
    pub async fn verify(&self, user: &OsUser) -> Result<()> {
        let mut cmd = user.command(self.tool("postgres"), Path::new("/"));
        cmd.arg("--version");
        let out = runas::run(cmd, "postgres --version", Duration::from_secs(10)).await?;
        let text = String::from_utf8_lossy(&out.stdout);
        let found = parse_version_major(&text)
            .ok_or_else(|| Error::Postgres(format!("unrecognised `postgres --version` output: {text:?}")))?;
        if found != self.major {
            return Err(Error::Config(format!(
                "pg_bin_dir {} contains PostgreSQL {found}, but pg_major is {}",
                self.bin_dir.display(),
                self.major
            )));
        }
        Ok(())
    }

    /// Refuse to run a data directory whose `PG_VERSION` differs from these binaries.
    pub fn check_data_dir(&self, pgdata: &Path) -> Result<()> {
        let template = read_pg_version(pgdata)?;
        if template != self.major {
            return Err(Error::PgMajorMismatch { template, binaries: self.major });
        }
        Ok(())
    }
}

/// `postgres (PostgreSQL) 18.7 (Ubuntu 18.7-1.pgdg24.04+5)` → 18.
fn parse_version_major(text: &str) -> Option<u32> {
    let rest = text.split("(PostgreSQL)").nth(1)?.trim_start();
    rest.split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()
}

pub fn read_pg_version(pgdata: &Path) -> Result<u32> {
    let text = std::fs::read_to_string(pgdata.join("PG_VERSION"))?;
    text.trim()
        .parse()
        .map_err(|_| Error::Postgres(format!("unparseable PG_VERSION: {text:?}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_versions() {
        assert_eq!(parse_version_major("postgres (PostgreSQL) 18.7 (Ubuntu 18.7-1.pgdg24.04+5)\n"), Some(18));
        assert_eq!(parse_version_major("postgres (PostgreSQL) 19.0 (Ubuntu 19.0-2.pgdg24.04+1)\n"), Some(19));
        assert_eq!(parse_version_major("postgres (PostgreSQL) 20beta1\n"), Some(20));
        assert_eq!(parse_version_major("something else"), None);
    }

    #[test]
    fn data_dir_version_check() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("PG_VERSION"), "18\n").unwrap();
        let bins = PgBinaries::new("/nonexistent", 19);
        assert!(matches!(
            bins.check_data_dir(dir.path()),
            Err(Error::PgMajorMismatch { template: 18, binaries: 19 })
        ));
        assert!(PgBinaries::new("/nonexistent", 18).check_data_dir(dir.path()).is_ok());
    }
}
