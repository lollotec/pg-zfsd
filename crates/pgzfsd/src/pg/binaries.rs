//! Locating Postgres binaries and checking the major version (DESIGN.md "Defaults").

use std::path::{Path, PathBuf};

use crate::{Error, Result};

#[derive(Debug, Clone)]
pub struct PgBinaries {
    pub bin_dir: PathBuf,
    pub major: u32,
}

impl PgBinaries {
    pub fn tool(&self, name: &str) -> PathBuf {
        self.bin_dir.join(name)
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

pub fn read_pg_version(pgdata: &Path) -> Result<u32> {
    let text = std::fs::read_to_string(pgdata.join("PG_VERSION"))?;
    text.trim()
        .parse()
        .map_err(|_| Error::Postgres(format!("unparseable PG_VERSION: {text:?}")))
}
