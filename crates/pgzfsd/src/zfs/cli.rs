//! `zfs` command-line backend (milestone M5). Argument construction and output parsing are
//! pure functions so they can be unit-tested against recorded `zfs -H -p` output.

use std::collections::BTreeMap;
use std::path::PathBuf;

use super::{props, DatasetInfo, Zfs};
use crate::{Error, Result};

#[derive(Debug, Clone)]
pub struct CliZfs {
    pub zfs_bin: PathBuf,
}

impl Default for CliZfs {
    fn default() -> Self {
        Self { zfs_bin: "zfs".into() }
    }
}

/// Columns requested by [`list_args`], in order.
pub const LIST_COLUMNS: [&str; 6] = ["name", "mounted", "mountpoint", props::KIND, props::ID, props::TEMPLATE];

pub fn list_args(root: &str) -> Vec<String> {
    [
        "list", "-H", "-p", "-r", "-t", "filesystem", "-o", &LIST_COLUMNS.join(","), root,
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

pub fn create_args(dataset: &str, props: &BTreeMap<String, String>, clone_of: Option<&str>) -> Vec<String> {
    let mut args = vec![if clone_of.is_some() { "clone" } else { "create" }.to_owned()];
    for (k, v) in props {
        args.push("-o".into());
        args.push(format!("{k}={v}"));
    }
    if let Some(snap) = clone_of {
        args.push(snap.to_owned());
    }
    args.push(dataset.to_owned());
    args
}

/// Parse `zfs list -H -p -o <LIST_COLUMNS>` output (tab-separated, `-` for unset).
pub fn parse_list(output: &str) -> Result<Vec<DatasetInfo>> {
    output
        .lines()
        .filter(|l| !l.is_empty())
        .map(|line| {
            let cols: Vec<&str> = line.split('\t').collect();
            if cols.len() != LIST_COLUMNS.len() {
                return Err(Error::Zfs(format!("unexpected zfs list line: {line:?}")));
            }
            let user_props = LIST_COLUMNS[3..]
                .iter()
                .zip(&cols[3..])
                .filter(|(_, v)| **v != "-")
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            Ok(DatasetInfo {
                name: cols[0].to_owned(),
                mounted: cols[1] == "yes",
                mountpoint: match cols[2] {
                    "-" | "none" | "legacy" => None,
                    p => Some(PathBuf::from(p)),
                },
                user_props,
            })
        })
        .collect()
}

impl Zfs for CliZfs {
    async fn create(&self, _dataset: &str, _props: &BTreeMap<String, String>) -> Result<()> {
        Err(Error::Unimplemented("CliZfs::create"))
    }
    async fn snapshot(&self, _snapshot: &str) -> Result<()> {
        Err(Error::Unimplemented("CliZfs::snapshot"))
    }
    async fn clone_snapshot(&self, _s: &str, _t: &str, _p: &BTreeMap<String, String>) -> Result<()> {
        Err(Error::Unimplemented("CliZfs::clone_snapshot"))
    }
    async fn destroy_recursive(&self, _dataset: &str) -> Result<()> {
        Err(Error::Unimplemented("CliZfs::destroy_recursive"))
    }
    async fn set(&self, _dataset: &str, _prop: &str, _value: &str) -> Result<()> {
        Err(Error::Unimplemented("CliZfs::set"))
    }
    async fn mount(&self, _dataset: &str) -> Result<()> {
        Err(Error::Unimplemented("CliZfs::mount"))
    }
    async fn list(&self, _root: &str) -> Result<Vec<DatasetInfo>> {
        Err(Error::Unimplemented("CliZfs::list"))
    }
    async fn clones_of(&self, _snapshot: &str) -> Result<Vec<String>> {
        Err(Error::Unimplemented("CliZfs::clones_of"))
    }
    async fn mountpoint(&self, _dataset: &str) -> Result<PathBuf> {
        Err(Error::Unimplemented("CliZfs::mountpoint"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_list_output() {
        let out = "tank/pgzfsd\tyes\t/tank/pgzfsd\t-\t-\t-\n\
                   tank/pgzfsd/instances/ci-1\tyes\t/tank/pgzfsd/instances/ci-1\tinstance\t7f1c\tmyapp\n\
                   tank/pgzfsd/templates/ab12\tno\t/tank/pgzfsd/templates/ab12\ttemplate\tab12\tmyapp\n";
        let ds = parse_list(out).unwrap();
        assert_eq!(ds.len(), 3);
        assert!(ds[0].user_props.is_empty());
        assert_eq!(ds[1].user_props[props::KIND], "instance");
        assert_eq!(ds[1].mountpoint.as_deref(), Some(std::path::Path::new("/tank/pgzfsd/instances/ci-1")));
        assert!(!ds[2].mounted);
    }

    #[test]
    fn rejects_malformed_lines() {
        assert!(parse_list("tank/pgzfsd\tyes\n").is_err());
    }

    #[test]
    fn builds_clone_args() {
        let props = BTreeMap::from([("refquota".to_owned(), "20G".to_owned())]);
        assert_eq!(
            create_args("tank/pgzfsd/instances/a", &props, Some("tank/pgzfsd/templates/t@ready")),
            ["clone", "-o", "refquota=20G", "tank/pgzfsd/templates/t@ready", "tank/pgzfsd/instances/a"]
        );
    }
}
