//! Validation of instance and template names, and import paths (DESIGN.md §4 Import, §6).
//!
//! Names become ZFS dataset components and socket paths, so they are deliberately restrictive.

use std::path::{Path, PathBuf};

use crate::{Error, Result};

pub const MAX_NAME_LEN: usize = 40;

/// `^[a-z][a-z0-9-]{0,39}$`
pub fn validate_name(name: &str) -> Result<()> {
    let mut chars = name.chars();
    let ok = matches!(chars.next(), Some('a'..='z'))
        && name.len() <= MAX_NAME_LEN
        && chars.all(|c| matches!(c, 'a'..='z' | '0'..='9' | '-'));
    if ok {
        Ok(())
    } else {
        Err(Error::InvalidName(name.to_owned()))
    }
}

/// Linux `sun_path` is 108 bytes including the trailing NUL.
pub const MAX_SOCKET_PATH: usize = 107;

/// Path of the Unix socket Postgres creates in `socket_dir` for `port`.
pub fn socket_path(socket_dir: &Path, port: u16) -> PathBuf {
    socket_dir.join(format!(".s.PGSQL.{port}"))
}

/// Startup check: the longest possible instance socket path must fit in `sun_path`.
pub fn check_socket_path_fits(instances_mountpoint: &Path) -> Result<()> {
    let longest = instances_mountpoint
        .join("x".repeat(MAX_NAME_LEN))
        .join("run");
    let path = socket_path(&longest, u16::MAX);
    let len = path.as_os_str().len();
    if len > MAX_SOCKET_PATH {
        return Err(Error::Config(format!(
            "instance socket paths can reach {len} bytes (limit {MAX_SOCKET_PATH}); \
             use a shorter mountpoint for the instances dataset"
        )));
    }
    Ok(())
}

/// Canonicalize `requested` (resolving symlinks and `..`) and require it to sit under `import_dir`.
pub fn resolve_import_path(import_dir: &Path, requested: &Path) -> Result<PathBuf> {
    let root = import_dir.canonicalize()?;
    let path = root.join(requested).canonicalize()?;
    if path.starts_with(&root) {
        Ok(path)
    } else {
        Err(Error::ImportPathOutsideRoot(requested.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_valid_names() {
        for n in ["a", "myapp", "ci-1234", &format!("a{}", "b".repeat(39))] {
            assert!(validate_name(n).is_ok(), "{n}");
        }
    }

    #[test]
    fn rejects_invalid_names() {
        let too_long = "a".repeat(41);
        for n in ["", "1abc", "-a", "Abc", "a_b", "a.b", "a/b", "a b", &too_long] {
            assert!(validate_name(n).is_err(), "{n}");
        }
    }

    #[test]
    fn socket_path_check() {
        assert!(check_socket_path_fits(Path::new("/pgzfsd/instances")).is_ok());
        assert!(check_socket_path_fits(Path::new(&format!("/{}", "d".repeat(60)))).is_err());
    }

    #[test]
    fn import_path_must_stay_under_root() {
        let base = std::env::temp_dir().join(format!("pgzfsd-names-{}", std::process::id()));
        let root = base.join("imports");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("ok.dump"), b"").unwrap();
        std::fs::write(base.join("secret"), b"").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(base.join("secret"), root.join("link")).unwrap();

        assert!(resolve_import_path(&root, Path::new("ok.dump")).is_ok());
        assert!(matches!(
            resolve_import_path(&root, Path::new("../secret")),
            Err(Error::ImportPathOutsideRoot(_))
        ));
        #[cfg(unix)]
        assert!(matches!(
            resolve_import_path(&root, Path::new("link")),
            Err(Error::ImportPathOutsideRoot(_))
        ));
        assert!(matches!(
            resolve_import_path(&root, &base.join("secret")),
            Err(Error::ImportPathOutsideRoot(_))
        ));

        std::fs::remove_dir_all(&base).unwrap();
    }
}
