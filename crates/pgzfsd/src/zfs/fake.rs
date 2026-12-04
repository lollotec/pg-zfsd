//! Directory-backed ZFS emulation for tests and development on hosts without ZFS.
//!
//! Layout under `root`:
//! - `meta.json`: datasets (with locally set properties and clone origin) and snapshots.
//! - `data/<dataset>`: one flat directory per dataset (`/` encoded as `%`), which is also its
//!   mountpoint. Flat storage means a parent's snapshot never contains its children's data,
//!   as with real ZFS.
//! - `snaps/<dataset>@<snap>`: a full copy of the dataset taken at snapshot time.
//! - `tmp/`: staging for copies, so a crash never leaves a half-copied dataset in place.
//!
//! Semantics the daemon relies on are reproduced: creating needs an existing parent (a pool, the
//! first path component, always exists); clones get only the properties passed to them, not
//! their origin's; `destroy -r` removes descendants and their snapshots but fails while a
//! snapshot has clones outside the tree, or while any process has its cwd inside one of the
//! datasets (ZFS's "dataset is busy"); destroying a missing dataset is a no-op.
//!
//! Every change writes data before metadata when creating, and metadata before data when
//! destroying, both via rename. On open, directories the metadata doesn't know are deleted, so a
//! crash leaves a state real ZFS could also be in.

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use super::{DatasetInfo, Zfs};
use crate::{Error, Result};

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct Meta {
    datasets: BTreeMap<String, DatasetMeta>,
    snapshots: BTreeSet<String>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct DatasetMeta {
    props: BTreeMap<String, String>,
    origin: Option<String>,
}

#[derive(Debug, Clone)]
pub struct FakeZfs {
    root: PathBuf,
    meta: Arc<Mutex<Meta>>,
}

impl FakeZfs {
    /// Open (or initialise) a fake pool rooted at `root`, discarding leftovers of interrupted
    /// operations.
    ///
    /// Refuses a non-empty `root` without `meta.json`: opening deletes directories the metadata
    /// doesn't know, which must never happen to a real directory named by mistake.
    pub fn open(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        if let Ok(mut entries) = std::fs::read_dir(&root) {
            if entries.next().is_some() && !root.join("meta.json").exists() {
                return Err(Error::Zfs(format!(
                    "refusing to use {} as a fake pool: it is not empty and has no meta.json",
                    root.display()
                )));
            }
        }
        for dir in ["", "data", "snaps"] {
            let path = root.join(dir);
            std::fs::create_dir_all(&path)?;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
        }
        let tmp = root.join("tmp");
        if tmp.exists() {
            std::fs::remove_dir_all(&tmp)?;
        }
        std::fs::create_dir(&tmp)?;

        let meta: Meta = match std::fs::read(root.join("meta.json")) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| Error::Zfs(format!("corrupt fake zfs metadata: {e}")))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Meta::default(),
            Err(e) => return Err(e.into()),
        };

        let known_data: BTreeSet<String> = meta.datasets.keys().map(|d| encode(d)).collect();
        let known_snaps: BTreeSet<String> = meta.snapshots.iter().map(|s| encode(s)).collect();
        for (dir, known) in [("data", &known_data), ("snaps", &known_snaps)] {
            for entry in std::fs::read_dir(root.join(dir))? {
                let entry = entry?;
                if !known.contains(&*entry.file_name().to_string_lossy()) {
                    tracing::warn!(path = %entry.path().display(), "fake zfs: removing unknown directory");
                    std::fs::remove_dir_all(entry.path())?;
                }
            }
        }

        Ok(Self { root, meta: Arc::new(Mutex::new(meta)) })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// A locally set property (test helper; real ZFS would also report inherited values).
    pub async fn prop(&self, dataset: &str, key: &str) -> Option<String> {
        self.meta.lock().await.datasets.get(dataset)?.props.get(key).cloned()
    }

    /// The `origin` property: the snapshot a clone was created from.
    pub async fn origin(&self, dataset: &str) -> Option<String> {
        self.meta.lock().await.datasets.get(dataset)?.origin.clone()
    }

    fn data_dir(&self, dataset: &str) -> PathBuf {
        self.root.join("data").join(encode(dataset))
    }

    fn snap_dir(&self, snapshot: &str) -> PathBuf {
        self.root.join("snaps").join(encode(snapshot))
    }

    fn persist(&self, meta: &Meta) -> Result<()> {
        let tmp = self.root.join("meta.json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(meta).expect("meta serializes"))?;
        std::fs::rename(&tmp, self.root.join("meta.json"))?;
        Ok(())
    }

    /// `cp -a` into a fresh staging path, then rename into place.
    async fn copy_tree(&self, from: &Path, to: &Path) -> Result<()> {
        let staging = self.root.join("tmp").join(uuid::Uuid::new_v4().to_string());
        let out = tokio::process::Command::new("cp")
            .arg("-a")
            .arg("--reflink=auto")
            .arg(from)
            .arg(&staging)
            .output()
            .await?;
        if !out.status.success() {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(Error::Zfs(format!(
                "copying {} failed: {}",
                from.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        std::fs::rename(&staging, to)?;
        Ok(())
    }
}

fn encode(name: &str) -> String {
    name.replace('/', "%")
}

fn validate_dataset(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.split('/').all(|c| {
            !c.is_empty() && c.chars().all(|ch| ch.is_ascii_alphanumeric() || "_-.:".contains(ch))
        });
    if ok {
        Ok(())
    } else {
        Err(Error::Zfs(format!("invalid dataset name {name:?}")))
    }
}

fn split_snapshot(snapshot: &str) -> Result<(&str, &str)> {
    match snapshot.split_once('@') {
        Some((ds, snap)) if !snap.is_empty() && !snap.contains(['@', '/']) => {
            validate_dataset(ds)?;
            Ok((ds, snap))
        }
        _ => Err(Error::Zfs(format!("invalid snapshot name {snapshot:?}"))),
    }
}

fn check_new_dataset(meta: &Meta, dataset: &str) -> Result<()> {
    validate_dataset(dataset)?;
    if meta.datasets.contains_key(dataset) {
        return Err(Error::Zfs(format!("cannot create '{dataset}': dataset already exists")));
    }
    if let Some((parent, _)) = dataset.rsplit_once('/') {
        // A bare pool name always exists.
        if parent.contains('/') && !meta.datasets.contains_key(parent) {
            return Err(Error::Zfs(format!("cannot create '{dataset}': parent does not exist")));
        }
    } else {
        return Err(Error::Zfs(format!("cannot create '{dataset}': that is a pool, not a dataset")));
    }
    Ok(())
}

fn not_found(dataset: &str) -> Error {
    Error::DatasetNotFound(dataset.to_owned())
}

fn in_tree(name: &str, root: &str) -> bool {
    name == root || name.strip_prefix(root).is_some_and(|rest| rest.starts_with('/'))
}

impl Zfs for FakeZfs {
    async fn create(&self, dataset: &str, props: &BTreeMap<String, String>) -> Result<()> {
        let mut meta = self.meta.lock().await;
        check_new_dataset(&meta, dataset)?;
        let dir = self.data_dir(dataset);
        let staging = self.root.join("tmp").join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&staging)?;
        std::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o755))?;
        std::fs::rename(&staging, &dir)?;
        meta.datasets.insert(dataset.to_owned(), DatasetMeta { props: props.clone(), origin: None });
        self.persist(&meta)
    }

    async fn snapshot(&self, snapshot: &str) -> Result<()> {
        let mut meta = self.meta.lock().await;
        let (dataset, _) = split_snapshot(snapshot)?;
        if !meta.datasets.contains_key(dataset) {
            return Err(not_found(dataset));
        }
        if meta.snapshots.contains(snapshot) {
            return Err(Error::Zfs(format!("cannot create snapshot '{snapshot}': dataset already exists")));
        }
        self.copy_tree(&self.data_dir(dataset), &self.snap_dir(snapshot)).await?;
        meta.snapshots.insert(snapshot.to_owned());
        self.persist(&meta)
    }

    async fn clone_snapshot(&self, snapshot: &str, target: &str, props: &BTreeMap<String, String>) -> Result<()> {
        let mut meta = self.meta.lock().await;
        split_snapshot(snapshot)?;
        if !meta.snapshots.contains(snapshot) {
            return Err(not_found(snapshot));
        }
        check_new_dataset(&meta, target)?;
        self.copy_tree(&self.snap_dir(snapshot), &self.data_dir(target)).await?;
        meta.datasets.insert(
            target.to_owned(),
            DatasetMeta { props: props.clone(), origin: Some(snapshot.to_owned()) },
        );
        self.persist(&meta)
    }

    async fn destroy_recursive(&self, dataset: &str) -> Result<()> {
        let mut meta = self.meta.lock().await;
        if !meta.datasets.contains_key(dataset) {
            return Ok(());
        }
        let datasets: Vec<String> =
            meta.datasets.keys().filter(|d| in_tree(d, dataset)).cloned().collect();
        let snapshots: Vec<String> = meta
            .snapshots
            .iter()
            .filter(|s| s.split_once('@').is_some_and(|(d, _)| in_tree(d, dataset)))
            .cloned()
            .collect();
        for snap in &snapshots {
            let outside: Vec<&String> = meta
                .datasets
                .iter()
                .filter(|(d, m)| m.origin.as_ref() == Some(snap) && !in_tree(d, dataset))
                .map(|(d, _)| d)
                .collect();
            if !outside.is_empty() {
                return Err(Error::Zfs(format!(
                    "cannot destroy '{dataset}': snapshot {snap} has dependent clones: {outside:?}"
                )));
            }
        }

        for d in &datasets {
            let busy = crate::procfs::processes_with_cwd_in(&self.data_dir(d));
            if !busy.is_empty() {
                let pids: Vec<u32> = busy.iter().map(|p| p.pid).collect();
                return Err(Error::Zfs(format!("cannot destroy '{d}': dataset is busy (pids {pids:?})")));
            }
        }

        for d in &datasets {
            meta.datasets.remove(d);
        }
        for s in &snapshots {
            meta.snapshots.remove(s);
        }
        self.persist(&meta)?;
        for path in datasets.iter().map(|d| self.data_dir(d)).chain(snapshots.iter().map(|s| self.snap_dir(s))) {
            match std::fs::remove_dir_all(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
        }
        Ok(())
    }

    async fn set(&self, dataset: &str, prop: &str, value: &str) -> Result<()> {
        let mut meta = self.meta.lock().await;
        let ds = meta.datasets.get_mut(dataset).ok_or_else(|| not_found(dataset))?;
        ds.props.insert(prop.to_owned(), value.to_owned());
        self.persist(&meta)
    }

    async fn mount(&self, dataset: &str) -> Result<()> {
        let meta = self.meta.lock().await;
        meta.datasets.contains_key(dataset).then_some(()).ok_or_else(|| not_found(dataset))
    }

    async fn list(&self, root: &str) -> Result<Vec<DatasetInfo>> {
        let meta = self.meta.lock().await;
        if !meta.datasets.contains_key(root) {
            return Err(not_found(root));
        }
        Ok(meta
            .datasets
            .iter()
            .filter(|(d, _)| in_tree(d, root))
            .map(|(name, m)| DatasetInfo {
                name: name.clone(),
                mounted: true,
                mountpoint: Some(self.data_dir(name)),
                user_props: m
                    .props
                    .iter()
                    .filter(|(k, _)| k.starts_with("pgzfsd:"))
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect(),
            })
            .collect())
    }

    async fn clones_of(&self, snapshot: &str) -> Result<Vec<String>> {
        let meta = self.meta.lock().await;
        if !meta.snapshots.contains(snapshot) {
            return Err(not_found(snapshot));
        }
        Ok(meta
            .datasets
            .iter()
            .filter(|(_, m)| m.origin.as_deref() == Some(snapshot))
            .map(|(d, _)| d.clone())
            .collect())
    }

    async fn mountpoint(&self, dataset: &str) -> Result<PathBuf> {
        let meta = self.meta.lock().await;
        meta.datasets.contains_key(dataset).then(|| self.data_dir(dataset)).ok_or_else(|| not_found(dataset))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::zfs::props;

    fn p(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    async fn pool() -> (tempfile::TempDir, FakeZfs) {
        let dir = tempfile::tempdir().unwrap();
        let zfs = FakeZfs::open(dir.path().join("pool")).unwrap();
        for ds in ["tank/pgzfsd", "tank/pgzfsd/templates", "tank/pgzfsd/instances"] {
            zfs.create(ds, &BTreeMap::new()).await.unwrap();
        }
        (dir, zfs)
    }

    #[tokio::test]
    async fn create_requires_parent_and_uniqueness() {
        let (_d, zfs) = pool().await;
        assert!(zfs.create("tank/nope/child", &BTreeMap::new()).await.is_err());
        assert!(zfs.create("tank/pgzfsd", &BTreeMap::new()).await.is_err());
        assert!(zfs.create("tank", &BTreeMap::new()).await.is_err());
        assert!(zfs.create("tank/bad name", &BTreeMap::new()).await.is_err());
    }

    #[tokio::test]
    async fn snapshot_clone_isolation_and_props() {
        let (_d, zfs) = pool().await;
        let t = "tank/pgzfsd/templates/t1";
        zfs.create(t, &p(&[(props::KIND, "template"), ("readonly", "off")])).await.unwrap();
        let mp = zfs.mountpoint(t).await.unwrap();
        std::fs::write(mp.join("f"), "v1").unwrap();
        zfs.set(t, "readonly", "on").await.unwrap();
        zfs.snapshot(&format!("{t}@ready")).await.unwrap();
        assert!(zfs.snapshot(&format!("{t}@ready")).await.is_err());

        // Later writes to the origin don't affect the snapshot.
        std::fs::write(mp.join("f"), "v2").unwrap();

        let i = "tank/pgzfsd/instances/a";
        zfs.clone_snapshot(&format!("{t}@ready"), i, &p(&[(props::KIND, "instance")])).await.unwrap();
        let imp = zfs.mountpoint(i).await.unwrap();
        assert_eq!(std::fs::read_to_string(imp.join("f")).unwrap(), "v1");
        std::fs::write(imp.join("f"), "changed").unwrap();
        assert_eq!(std::fs::read_to_string(mp.join("f")).unwrap(), "v2");

        // Clones get only the properties passed to them.
        assert_eq!(zfs.prop(i, "readonly").await, None);
        assert_eq!(zfs.prop(i, props::KIND).await.as_deref(), Some("instance"));
        assert_eq!(zfs.origin(i).await.as_deref(), Some("tank/pgzfsd/templates/t1@ready"));
        assert_eq!(zfs.clones_of(&format!("{t}@ready")).await.unwrap(), vec![i.to_owned()]);
    }

    #[tokio::test]
    async fn destroy_semantics() {
        let (_d, zfs) = pool().await;
        let t = "tank/pgzfsd/templates/t1";
        let snap = format!("{t}@ready");
        zfs.create(t, &BTreeMap::new()).await.unwrap();
        zfs.snapshot(&snap).await.unwrap();
        zfs.clone_snapshot(&snap, "tank/pgzfsd/instances/a", &BTreeMap::new()).await.unwrap();

        // Dependent clone outside the tree blocks the destroy, and nothing is removed.
        let err = zfs.destroy_recursive(t).await.unwrap_err().to_string();
        assert!(err.contains("dependent clones"), "{err}");
        assert!(zfs.mountpoint(t).await.is_ok());

        zfs.destroy_recursive("tank/pgzfsd/instances/a").await.unwrap();
        zfs.destroy_recursive(t).await.unwrap();
        assert!(zfs.mountpoint(t).await.is_err());
        assert!(zfs.clones_of(&snap).await.is_err());
        // Missing datasets are a no-op.
        zfs.destroy_recursive(t).await.unwrap();

        // -r takes descendants (and clones inside the tree) with it.
        zfs.destroy_recursive("tank/pgzfsd").await.unwrap();
        let entries = std::fs::read_dir(zfs.root().join("data")).unwrap().count();
        assert_eq!(entries, 0);
    }

    #[tokio::test]
    async fn destroy_refuses_busy_dataset() {
        let (_d, zfs) = pool().await;
        let ds = "tank/pgzfsd/instances/a";
        zfs.create(ds, &BTreeMap::new()).await.unwrap();
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .current_dir(zfs.mountpoint(ds).await.unwrap())
            .spawn()
            .unwrap();
        let err = zfs.destroy_recursive("tank/pgzfsd/instances").await.unwrap_err().to_string();
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(err.contains("dataset is busy"), "{err}");
        assert!(zfs.mountpoint(ds).await.is_ok(), "nothing destroyed");
        zfs.destroy_recursive(ds).await.unwrap();
    }

    #[tokio::test]
    async fn list_filters_tree_and_user_props() {
        let (_d, zfs) = pool().await;
        zfs.create("tank/pgzfsd/instances/a", &p(&[(props::ID, "x"), ("refquota", "1G")])).await.unwrap();
        zfs.create("tank/other", &BTreeMap::new()).await.unwrap();
        let ds = zfs.list("tank/pgzfsd/instances").await.unwrap();
        let names: Vec<_> = ds.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["tank/pgzfsd/instances", "tank/pgzfsd/instances/a"]);
        assert_eq!(ds[1].user_props, p(&[(props::ID, "x")]));
        assert!(zfs.list("tank/missing").await.is_err());
    }

    #[test]
    fn refuses_a_foreign_directory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("precious"), "keep").unwrap();
        let err = FakeZfs::open(dir.path()).unwrap_err().to_string();
        assert!(err.contains("refusing"), "{err}");
        assert!(dir.path().join("precious").exists());
        // Empty or missing roots are fine.
        FakeZfs::open(dir.path().join("new")).unwrap();
    }

    #[tokio::test]
    async fn reopen_persists_and_discards_unknown() {
        let (_d, zfs) = pool().await;
        let t = "tank/pgzfsd/templates/t1";
        zfs.create(t, &p(&[(props::KIND, "template")])).await.unwrap();
        zfs.snapshot(&format!("{t}@ready")).await.unwrap();
        let root = zfs.root().to_owned();
        // Leftovers of an interrupted copy and of a dataset whose metadata was never written.
        std::fs::create_dir_all(root.join("tmp/partial")).unwrap();
        std::fs::create_dir_all(root.join("data/tank%pgzfsd%instances%ghost")).unwrap();
        drop(zfs);

        let zfs = FakeZfs::open(&root).unwrap();
        assert_eq!(zfs.prop(t, props::KIND).await.as_deref(), Some("template"));
        assert_eq!(zfs.clones_of(&format!("{t}@ready")).await.unwrap(), Vec::<String>::new());
        assert!(!root.join("data/tank%pgzfsd%instances%ghost").exists());
        assert_eq!(std::fs::read_dir(root.join("tmp")).unwrap().count(), 0);
    }
}
