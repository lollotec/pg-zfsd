//! `zfs` command-line backend. Argument construction, output parsing and error classification
//! are pure functions, unit-tested against output and messages taken from OpenZFS
//! (`cmd/zfs/zfs_main.c`, `lib/libzfs/libzfs_util.c`).
//!
//! Points the daemon relies on:
//! - Every command runs with `LC_ALL=C` (the messages classified below are the C locale's), no
//!   stdin, and a timeout; a command still running when its future is dropped is killed.
//! - `zfs create` / `zfs clone` report mount failures inconsistently across versions (current
//!   OpenZFS exits 0, older versions exit 1 with "filesystem successfully created, but not
//!   mounted"). Both count as created here; callers check `mounted` before using a dataset.
//! - [`Zfs::list`] reports only *locally set* `pgzfsd:*` properties. User properties are
//!   inherited, so a dataset someone created under one of ours would otherwise carry our tags.
//! - `destroy -r`, never `-R`: a template with clones outside its tree must fail to destroy, not
//!   take the clones with it. "Busy" (a process still releasing the mount) is retried briefly.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use super::{props, DatasetInfo, Zfs};
use crate::{Error, Result};

#[derive(Debug, Clone)]
pub struct CliZfs {
    pub zfs_bin: PathBuf,
    /// Per command. Generous: destroying a large dataset can take a while.
    pub timeout: Duration,
    /// Extra attempts for a `destroy` that fails with "busy", `busy_delay` apart (growing).
    pub busy_retries: u32,
    pub busy_delay: Duration,
}

impl Default for CliZfs {
    fn default() -> Self {
        Self {
            zfs_bin: "zfs".into(),
            timeout: Duration::from_secs(600),
            busy_retries: 5,
            busy_delay: Duration::from_millis(500),
        }
    }
}

/// Properties requested by [`list_args`], besides the dataset name.
pub const LIST_PROPS: [&str; 5] = ["mounted", "mountpoint", props::KIND, props::ID, props::TEMPLATE];

/// One `zfs get` for every filesystem at or below `root`: `name property value source` rows.
pub fn list_args(root: &str) -> Vec<String> {
    strings(&[
        "get",
        "-H",
        "-p",
        "-r",
        "-t",
        "filesystem",
        "-o",
        "name,property,value,source",
        &LIST_PROPS.join(","),
        root,
    ])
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

fn get_value_args(prop: &str, target: &str) -> Vec<String> {
    strings(&["get", "-H", "-p", "-o", "value", prop, target])
}

fn strings(args: &[&str]) -> Vec<String> {
    args.iter().map(|s| s.to_string()).collect()
}

/// Parse [`list_args`] output. Datasets keep `zfs`'s order (parents before children); a
/// `pgzfsd:*` property is kept only if its source is `local`.
pub fn parse_list(output: &str) -> Result<Vec<DatasetInfo>> {
    let mut out: Vec<DatasetInfo> = Vec::new();
    for line in output.lines().filter(|l| !l.is_empty()) {
        let bad = || Error::Zfs(format!("unexpected zfs get line: {line:?}"));
        // The value is the only field that could contain a tab: split from both ends.
        let mut head = line.splitn(3, '\t');
        let (Some(name), Some(prop), Some(rest)) = (head.next(), head.next(), head.next()) else {
            return Err(bad());
        };
        let (value, source) = rest.rsplit_once('\t').ok_or_else(bad)?;
        if out.last().is_none_or(|d| d.name != name) {
            out.push(DatasetInfo {
                name: name.to_owned(),
                mounted: false,
                mountpoint: None,
                user_props: BTreeMap::new(),
            });
        }
        let ds = out.last_mut().expect("just pushed");
        match prop {
            "mounted" => ds.mounted = value == "yes",
            "mountpoint" => ds.mountpoint = parse_mountpoint(value),
            p if p.starts_with("pgzfsd:") => {
                if source == "local" {
                    ds.user_props.insert(p.to_owned(), value.to_owned());
                }
            }
            _ => return Err(bad()),
        }
    }
    Ok(out)
}

fn parse_mountpoint(value: &str) -> Option<PathBuf> {
    match value {
        "-" | "none" | "legacy" | "" => None,
        p => Some(PathBuf::from(p)),
    }
}

/// The `clones` property: comma-separated, empty (or `-`) when there are none.
pub fn parse_clones(value: &str) -> Vec<String> {
    match value.trim() {
        "" | "-" => Vec::new(),
        v => v.split(',').map(str::to_owned).collect(),
    }
}

/// How a failed `zfs` command failed, from its stderr (C locale).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// "cannot open 'x': dataset does not exist", with the name from the message if present.
    NotFound(Option<String>),
    /// "dataset is busy", "pool or dataset is busy", or a failed unmount.
    Busy,
    /// "filesystem already mounted" (from an explicit `zfs mount`).
    AlreadyMounted,
    /// "filesystem successfully created, but not mounted" (and "... not shared", "... may only
    /// be mounted by root"): older versions exit 1 here.
    CreatedButNotMounted,
    Other,
}

pub fn classify(stderr: &str) -> Failure {
    if stderr.contains("successfully created") {
        Failure::CreatedButNotMounted
    } else if stderr.contains("dataset does not exist") {
        Failure::NotFound(quoted_after(stderr, "cannot open '"))
    } else if stderr.contains("already mounted") {
        Failure::AlreadyMounted
    } else if stderr.contains("is busy") || stderr.contains("cannot unmount") {
        Failure::Busy
    } else {
        Failure::Other
    }
}

fn quoted_after(s: &str, prefix: &str) -> Option<String> {
    let rest = &s[s.find(prefix)? + prefix.len()..];
    Some(rest[..rest.find('\'')?].to_owned())
}

/// A failed command, for mapping by each operation.
#[derive(Debug)]
struct Failed {
    failure: Failure,
    error: Error,
}

impl Failed {
    fn not_found_or(self, name: &str) -> Error {
        match self.failure {
            Failure::NotFound(n) => Error::DatasetNotFound(n.unwrap_or_else(|| name.to_owned())),
            _ => self.error,
        }
    }
}

impl CliZfs {
    /// Run `zfs args…`; stdout on success.
    async fn run(&self, args: &[String]) -> std::result::Result<String, Failed> {
        let command = format!("zfs {}", args.join(" "));
        let fail = |failure, msg: String| Failed { failure, error: Error::Zfs(msg) };
        let child = tokio::process::Command::new(&self.zfs_bin)
            .args(args)
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| fail(Failure::Other, format!("cannot run {}: {e}", self.zfs_bin.display())))?;
        let out = match tokio::time::timeout(self.timeout, child.wait_with_output()).await {
            Ok(out) => out.map_err(|e| fail(Failure::Other, format!("{command}: {e}")))?,
            Err(_) => return Err(fail(Failure::Other, format!("{command}: timed out after {:?}", self.timeout))),
        };
        if out.status.success() {
            return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
        }
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        tracing::debug!(%command, %stderr, "zfs command failed");
        Err(fail(classify(&stderr), format!("{command}: {stderr} ({})", out.status)))
    }

    /// A property's value (`zfs get -H -p -o value`), inherited or not.
    pub async fn get(&self, target: &str, prop: &str) -> Result<String> {
        let out = self.run(&get_value_args(prop, target)).await.map_err(|f| f.not_found_or(target))?;
        Ok(out.trim_end_matches('\n').to_owned())
    }

    async fn create_or_clone(&self, args: Vec<String>, missing: &str) -> Result<()> {
        match self.run(&args).await {
            Ok(_) => Ok(()),
            Err(f) if f.failure == Failure::CreatedButNotMounted => {
                tracing::warn!(error = %f.error, "dataset created but not mounted");
                Ok(())
            }
            Err(f) => Err(f.not_found_or(missing)),
        }
    }
}

impl Zfs for CliZfs {
    async fn create(&self, dataset: &str, props: &BTreeMap<String, String>) -> Result<()> {
        self.create_or_clone(create_args(dataset, props, None), dataset).await
    }

    async fn snapshot(&self, snapshot: &str) -> Result<()> {
        let dataset = snapshot.split_once('@').map_or(snapshot, |(d, _)| d);
        self.run(&strings(&["snapshot", snapshot])).await.map(drop).map_err(|f| f.not_found_or(dataset))
    }

    async fn clone_snapshot(&self, snapshot: &str, target: &str, props: &BTreeMap<String, String>) -> Result<()> {
        self.create_or_clone(create_args(target, props, Some(snapshot)), snapshot).await
    }

    async fn destroy_recursive(&self, dataset: &str) -> Result<()> {
        let args = strings(&["destroy", "-r", dataset]);
        let mut attempt = 0;
        loop {
            match self.run(&args).await {
                Ok(_) => return Ok(()),
                Err(Failed { failure: Failure::NotFound(_), .. }) => return Ok(()),
                Err(f) if f.failure == Failure::Busy && attempt < self.busy_retries => {
                    attempt += 1;
                    tracing::info!(%dataset, attempt, "dataset busy; retrying destroy");
                    tokio::time::sleep(self.busy_delay * attempt).await;
                }
                Err(f) => return Err(f.error),
            }
        }
    }

    async fn set(&self, dataset: &str, prop: &str, value: &str) -> Result<()> {
        let assignment = format!("{prop}={value}");
        self.run(&strings(&["set", &assignment, dataset])).await.map(drop).map_err(|f| f.not_found_or(dataset))
    }

    async fn mount(&self, dataset: &str) -> Result<()> {
        match self.run(&strings(&["mount", dataset])).await {
            Ok(_) => Ok(()),
            Err(f) if f.failure == Failure::AlreadyMounted => Ok(()),
            Err(f) => Err(f.not_found_or(dataset)),
        }
    }

    async fn list(&self, root: &str) -> Result<Vec<DatasetInfo>> {
        let out = self.run(&list_args(root)).await.map_err(|f| f.not_found_or(root))?;
        parse_list(&out)
    }

    async fn clones_of(&self, snapshot: &str) -> Result<Vec<String>> {
        Ok(parse_clones(&self.get(snapshot, "clones").await?))
    }

    async fn mountpoint(&self, dataset: &str) -> Result<PathBuf> {
        let value = self.get(dataset, "mountpoint").await?;
        parse_mountpoint(&value).ok_or_else(|| Error::Zfs(format!("{dataset} has no mountpoint (mountpoint={value})")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn parses_list_output() {
        // `zfs get -H -p -r -t filesystem -o name,property,value,source mounted,mountpoint,...`
        let out = "tank/pgzfsd\tmounted\tyes\t-\n\
                   tank/pgzfsd\tmountpoint\t/tank/pgzfsd\tdefault\n\
                   tank/pgzfsd\tpgzfsd:kind\t-\t-\n\
                   tank/pgzfsd\tpgzfsd:id\t-\t-\n\
                   tank/pgzfsd\tpgzfsd:template\t-\t-\n\
                   tank/pgzfsd/instances/ci-1\tmounted\tyes\t-\n\
                   tank/pgzfsd/instances/ci-1\tmountpoint\t/tank/pgzfsd/instances/ci-1\tinherited from tank/pgzfsd\n\
                   tank/pgzfsd/instances/ci-1\tpgzfsd:kind\tinstance\tlocal\n\
                   tank/pgzfsd/instances/ci-1\tpgzfsd:id\t7f1c\tlocal\n\
                   tank/pgzfsd/instances/ci-1\tpgzfsd:template\tmyapp\tlocal\n\
                   tank/pgzfsd/instances/ci-1/x\tmounted\tno\t-\n\
                   tank/pgzfsd/instances/ci-1/x\tmountpoint\tlegacy\tlocal\n\
                   tank/pgzfsd/instances/ci-1/x\tpgzfsd:kind\tinstance\tinherited from tank/pgzfsd/instances/ci-1\n\
                   tank/pgzfsd/instances/ci-1/x\tpgzfsd:id\t7f1c\tinherited from tank/pgzfsd/instances/ci-1\n";
        let ds = parse_list(out).unwrap();
        assert_eq!(
            ds.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(),
            ["tank/pgzfsd", "tank/pgzfsd/instances/ci-1", "tank/pgzfsd/instances/ci-1/x"]
        );
        assert!(ds[0].user_props.is_empty() && ds[0].mounted);
        assert_eq!(ds[1].user_props[props::KIND], "instance");
        assert_eq!(ds[1].user_props[props::ID], "7f1c");
        assert_eq!(ds[1].mountpoint.as_deref(), Some(std::path::Path::new("/tank/pgzfsd/instances/ci-1")));
        // Inherited tags are not ours.
        assert!(ds[2].user_props.is_empty());
        assert!(!ds[2].mounted && ds[2].mountpoint.is_none());
    }

    #[test]
    fn rejects_malformed_lines() {
        assert!(parse_list("tank/pgzfsd\tmounted\n").is_err());
        assert!(parse_list("tank/pgzfsd\tcompression\tlz4\tlocal\n").is_err());
    }

    #[test]
    fn builds_args() {
        let props = BTreeMap::from([("refquota".to_owned(), "20G".to_owned())]);
        assert_eq!(
            create_args("tank/pgzfsd/instances/a", &props, Some("tank/pgzfsd/templates/t@ready")),
            ["clone", "-o", "refquota=20G", "tank/pgzfsd/templates/t@ready", "tank/pgzfsd/instances/a"]
        );
        assert_eq!(create_args("tank/a", &BTreeMap::new(), None), ["create", "tank/a"]);
        assert_eq!(list_args("tank/p").join(" "), "get -H -p -r -t filesystem -o name,property,value,source mounted,mountpoint,pgzfsd:kind,pgzfsd:id,pgzfsd:template tank/p");
    }

    #[test]
    fn parses_clones() {
        assert!(parse_clones("\n").is_empty());
        assert!(parse_clones("-\n").is_empty());
        assert_eq!(parse_clones("tank/i/a,tank/i/b\n"), ["tank/i/a", "tank/i/b"]);
    }

    /// Messages as OpenZFS prints them (libzfs `zfs_standard_error`, `zfs_main.c`).
    #[test]
    fn classifies_errors() {
        assert_eq!(
            classify("cannot open 'tank/p/instances/x': dataset does not exist"),
            Failure::NotFound(Some("tank/p/instances/x".into()))
        );
        assert_eq!(classify("cannot destroy 'tank/p/i/a': dataset is busy"), Failure::Busy);
        assert_eq!(classify("cannot unmount '/tank/p/i/a': pool or dataset is busy"), Failure::Busy);
        assert_eq!(classify("cannot unmount '/tank/p/i/a': unmount failed"), Failure::Busy);
        assert_eq!(classify("cannot mount 'tank/p/i/a': filesystem already mounted"), Failure::AlreadyMounted);
        assert_eq!(classify("filesystem successfully created, but not mounted"), Failure::CreatedButNotMounted);
        assert_eq!(classify("cannot create 'tank/p/i/a': dataset already exists"), Failure::Other);
        assert_eq!(classify("cannot create 'tank/x/a': parent does not exist"), Failure::Other);
        assert_eq!(
            classify("cannot destroy 'tank/p/t/x': filesystem has dependent clones\nuse '-R' to destroy the following datasets:"),
            Failure::Other
        );
    }

    /// A stand-in `zfs` executable: appends its arguments (and `LC_ALL`) to `calls`, then runs
    /// `body`.
    ///
    /// Each call writes a new file. Running a file just written can fail with ETXTBSY ("Text
    /// file busy") while a process forked meanwhile by another test thread still holds the write
    /// descriptor, so the stub is run once (a probe that logs nothing) until that clears.
    fn stub(dir: &std::path::Path, body: &str) -> CliZfs {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let path = dir.join(format!("zfs-{}", N.fetch_add(1, std::sync::atomic::Ordering::SeqCst)));
        let calls = dir.join("calls");
        let script = format!(
            "#!/bin/sh\n[ \"$1\" = __probe ] && exit 0\necho \"LC_ALL=$LC_ALL $*\" >> {}\n{body}\n",
            calls.display()
        );
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        for attempt in 0.. {
            match std::process::Command::new(&path).arg("__probe").status() {
                Ok(_) => break,
                Err(e) if e.raw_os_error() == Some(nix::libc::ETXTBSY) && attempt < 100 => {
                    std::thread::sleep(Duration::from_millis(10))
                }
                Err(e) => panic!("running stub {}: {e}", path.display()),
            }
        }
        CliZfs {
            zfs_bin: path,
            timeout: Duration::from_secs(5),
            busy_retries: 2,
            busy_delay: Duration::from_millis(10),
        }
    }

    fn calls(dir: &std::path::Path) -> Vec<String> {
        std::fs::read_to_string(dir.join("calls")).unwrap_or_default().lines().map(str::to_owned).collect()
    }

    #[tokio::test]
    async fn runs_zfs_and_maps_failures() {
        let dir = tempfile::tempdir().unwrap();
        let zfs = stub(
            dir.path(),
            "for a; do last=$a; done; echo \"cannot open '$last': dataset does not exist\" >&2; exit 1",
        );
        assert!(matches!(zfs.mountpoint("tank/nope").await, Err(Error::DatasetNotFound(d)) if d == "tank/nope"));
        assert!(matches!(zfs.list("tank/nope").await, Err(Error::DatasetNotFound(_))));
        // Destroying what does not exist is done.
        zfs.destroy_recursive("tank/nope").await.unwrap();
        assert_eq!(calls(dir.path()).last().unwrap(), "LC_ALL=C destroy -r tank/nope");

        let zfs = stub(dir.path(), "echo \"cannot mount '$2': filesystem already mounted\" >&2; exit 1");
        zfs.mount("tank/a").await.unwrap();
        let zfs = stub(dir.path(), "echo 'filesystem successfully created, but not mounted' >&2; exit 1");
        zfs.clone_snapshot("tank/t@ready", "tank/i/a", &BTreeMap::new()).await.unwrap();
        let zfs = stub(dir.path(), "echo \"cannot create '$2': dataset already exists\" >&2; exit 1");
        let err = zfs.create("tank/a", &BTreeMap::new()).await.unwrap_err();
        assert!(matches!(&err, Error::Zfs(m) if m.contains("dataset already exists")), "{err}");

        let zfs = stub(dir.path(), "printf '/tank/p\\n'");
        assert_eq!(zfs.mountpoint("tank/p").await.unwrap(), PathBuf::from("/tank/p"));
        assert_eq!(calls(dir.path()).last().unwrap(), "LC_ALL=C get -H -p -o value mountpoint tank/p");
        let zfs = stub(dir.path(), "printf 'legacy\\n'");
        assert!(matches!(zfs.mountpoint("tank/p").await, Err(Error::Zfs(_))));
    }

    #[tokio::test]
    async fn retries_busy_destroys() {
        let dir = tempfile::tempdir().unwrap();
        let count = dir.path().join("count");
        // Busy twice, then succeeds: within busy_retries = 2.
        let body = format!(
            "n=$(cat {c} 2>/dev/null || echo 0); echo $((n+1)) > {c}; \
             [ $n -ge 2 ] || {{ echo \"cannot unmount '/$3': pool or dataset is busy\" >&2; exit 1; }}",
            c = count.display()
        );
        stub(dir.path(), &body).destroy_recursive("tank/i/a").await.unwrap();
        assert_eq!(calls(dir.path()).len(), 3);
        // Busy for good: the error comes back after the retries.
        std::fs::remove_file(&count).unwrap();
        let zfs = CliZfs { busy_retries: 1, ..stub(dir.path(), &body) };
        let err = zfs.destroy_recursive("tank/i/a").await.unwrap_err();
        assert!(err.to_string().contains("busy"), "{err}");
    }

    #[tokio::test]
    async fn times_out_and_reports_a_missing_binary() {
        let dir = tempfile::tempdir().unwrap();
        let zfs = CliZfs { timeout: Duration::from_millis(200), ..stub(dir.path(), "sleep 10") };
        let started = std::time::Instant::now();
        let err = zfs.mount("tank/a").await.unwrap_err();
        assert!(err.to_string().contains("timed out"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(5));

        let zfs = CliZfs { zfs_bin: dir.path().join("missing"), ..CliZfs::default() };
        let err = zfs.list("tank").await.unwrap_err();
        assert!(err.to_string().contains("cannot run"), "{err}");
    }
}
