//! The contract every [`Zfs`] backend keeps: what the daemon relies on, asserted once and run
//! against FakeZfs (always) and against CliZfs on a real pool (with `PGZFSD_TEST_ZFS_PARENT`
//! set, as root: see `scripts/zfs-integration.sh`). Keeping both on one suite is what makes the
//! fake-backed end-to-end tests evidence about real ZFS.

mod common;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use common::pool::TestPool;
use pgzfsd::zfs::{props, Zfs};
use pgzfsd::Error;

fn tags(kind: &str, id: &str) -> BTreeMap<String, String> {
    BTreeMap::from([
        (props::KIND.to_owned(), kind.to_owned()),
        (props::ID.to_owned(), id.to_owned()),
        (props::TEMPLATE.to_owned(), "app".to_owned()),
    ])
}

fn not_found<T: std::fmt::Debug>(r: pgzfsd::Result<T>) -> bool {
    matches!(r, Err(Error::DatasetNotFound(_)))
}

fn other_error<T: std::fmt::Debug>(r: pgzfsd::Result<T>) -> bool {
    matches!(r, Err(Error::Zfs(_)))
}

#[tokio::test(flavor = "multi_thread")]
async fn zfs_backend_contract() {
    let tmp = tempfile::Builder::new().prefix("pgzc").tempdir_in("/tmp").unwrap();
    let pool = TestPool::new(&tmp.path().join("z"), "tank/c").await;
    let zfs = pool.zfs();
    let root = pool.pool_root.as_str();
    if !pool.is_real() {
        zfs.create(root, &BTreeMap::new()).await.unwrap();
    }
    let ds = |s: &str| format!("{root}/{s}");
    let none = BTreeMap::new();

    // Missing datasets and snapshots are a typed error, so callers can tell "gone" from
    // "failed" without parsing messages; destroying one is a no-op.
    let missing = ds("nope");
    assert!(not_found(zfs.list(&missing).await));
    assert!(not_found(zfs.mountpoint(&missing).await));
    assert!(not_found(zfs.snapshot(&format!("{missing}@s")).await));
    assert!(not_found(zfs.set(&missing, "readonly", "on").await));
    assert!(not_found(zfs.mount(&missing).await));
    assert!(not_found(zfs.clones_of(&format!("{root}@nope")).await));
    zfs.destroy_recursive(&missing).await.unwrap();

    // Creating needs the parent; an existing name is an error, but not "not found".
    assert!(other_error(zfs.create(&ds("x/y"), &none).await));
    let t = ds("t");
    zfs.create(&t, &tags("template", "t1")).await.unwrap();
    assert!(other_error(zfs.create(&t, &none).await));
    // A child created without tags carries none: on real ZFS it inherits the parent's user
    // properties, which must not make it look like one of ours.
    let child = ds("t/child");
    zfs.create(&child, &none).await.unwrap();

    let list = zfs.list(root).await.unwrap();
    assert_eq!(list.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(), [root, &t, &child]);
    for d in &list {
        assert!(d.mounted, "{d:?}");
        assert!(d.mountpoint.as_ref().is_some_and(|m| m.is_dir()), "{d:?}");
    }
    assert!(list[0].user_props.is_empty());
    assert_eq!(list[1].user_props, tags("template", "t1"));
    assert!(list[2].user_props.is_empty(), "inherited tags reported: {:?}", list[2]);
    let t_mp: PathBuf = zfs.mountpoint(&t).await.unwrap();
    assert_eq!(Some(&t_mp), list[1].mountpoint.as_ref());
    // Listing a dataset gives it alone (plus descendants).
    assert_eq!(zfs.list(&child).await.unwrap().len(), 1);
    zfs.mount(&t).await.unwrap(); // already mounted: fine

    // A snapshot is the data as it was; a clone of it is writable, separate, and carries only
    // the properties given to it.
    std::fs::write(t_mp.join("f"), "v1").unwrap();
    let snap = format!("{t}@ready");
    zfs.snapshot(&snap).await.unwrap();
    assert!(other_error(zfs.snapshot(&snap).await));
    std::fs::write(t_mp.join("f"), "v2").unwrap();
    zfs.set(&t, "readonly", "on").await.unwrap();
    assert!(zfs.clones_of(&snap).await.unwrap().is_empty());

    let i = ds("i");
    let mut i_props = tags("instance", "i1");
    i_props.insert("refquota".into(), "1G".into());
    zfs.clone_snapshot(&snap, &i, &i_props).await.unwrap();
    assert!(other_error(zfs.clone_snapshot(&snap, &i, &none).await));
    assert!(not_found(zfs.clone_snapshot(&format!("{t}@nope"), &ds("j"), &none).await));
    assert_eq!(zfs.clones_of(&snap).await.unwrap(), std::slice::from_ref(&i));
    let i_info = zfs.list(&i).await.unwrap().remove(0);
    assert_eq!(i_info.user_props, tags("instance", "i1"));
    assert!(i_info.mounted);
    let i_mp = zfs.mountpoint(&i).await.unwrap();
    assert_eq!(std::fs::read_to_string(i_mp.join("f")).unwrap(), "v1");
    std::fs::write(i_mp.join("g"), "mine").unwrap();
    assert!(!t_mp.join("g").exists());
    assert_eq!(std::fs::read_to_string(t_mp.join("f")).unwrap(), "v2");

    if pool.is_real() {
        // An unmounted dataset is listed as such, and `mount` mounts it.
        let out = std::process::Command::new("zfs").args(["unmount", &i]).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert!(!zfs.list(&i).await.unwrap()[0].mounted);
        zfs.mount(&i).await.unwrap();
        assert!(zfs.list(&i).await.unwrap()[0].mounted);
        assert_eq!(std::fs::read_to_string(i_mp.join("g")).unwrap(), "mine");
    }

    // `destroy -r` refuses while a snapshot has clones outside the tree (never takes them along).
    assert!(other_error(zfs.destroy_recursive(&t).await));
    assert_eq!(zfs.list(root).await.unwrap().len(), 4);

    // A process with its cwd inside makes the dataset busy: an error, not a forced unmount.
    let mut sleeper = std::process::Command::new("sleep").arg("60").current_dir(&i_mp).spawn().unwrap();
    std::thread::sleep(Duration::from_millis(100));
    let busy = zfs.destroy_recursive(&i).await;
    sleeper.kill().unwrap();
    sleeper.wait().unwrap();
    assert!(other_error(busy));
    assert!(zfs.list(&i).await.is_ok());

    zfs.destroy_recursive(&i).await.unwrap();
    assert!(not_found(zfs.list(&i).await));
    assert!(zfs.clones_of(&snap).await.unwrap().is_empty());
    // Children and snapshots go with -r.
    zfs.destroy_recursive(&t).await.unwrap();
    assert!(not_found(zfs.clones_of(&snap).await));
    assert_eq!(zfs.list(root).await.unwrap().len(), 1);
}
