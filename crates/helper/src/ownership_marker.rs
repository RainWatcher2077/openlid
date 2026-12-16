//! Modified in the RainWatcher2077 fork. The local daemon claims its own
//! marker in a root-controlled directory before changing power settings.

use anyhow::Result;
#[cfg(test)]
use std::path::Path;
use std::path::PathBuf;

#[cfg(feature = "local-daemon")]
const MARKER_PATH: &str = "/Library/PrivilegedHelperTools/io.github.rainwatcher2077.openlid.active";
#[cfg(not(feature = "local-daemon"))]
const MARKER_PATH: &str = "/Library/Application Support/openlid/sleep-prevention.enabled";

pub struct OwnershipMarker {
    path: PathBuf,
}

impl OwnershipMarker {
    pub fn new() -> Self {
        Self {
            path: PathBuf::from(MARKER_PATH),
        }
    }

    #[cfg(test)]
    pub fn at(p: &Path) -> Self {
        Self {
            path: p.to_path_buf(),
        }
    }

    #[cfg(feature = "local-daemon")]
    pub fn owned(&self) -> Result<bool> {
        use std::os::unix::fs::MetadataExt;
        let parent = self.path.parent().expect("absolute marker path");
        let dir = std::fs::symlink_metadata(parent)?;
        // SAFETY: geteuid only queries the current process. In production
        // the launchd guard requires this value to be root.
        let uid = unsafe { libc::geteuid() };
        anyhow::ensure!(
            dir.is_dir() && dir.uid() == uid && dir.mode() & 0o022 == 0,
            "untrusted marker directory"
        );
        match std::fs::symlink_metadata(&self.path) {
            Ok(file) => {
                anyhow::ensure!(
                    file.is_file()
                        && file.uid() == uid
                        && file.nlink() == 1
                        && file.mode() & 0o022 == 0,
                    "invalid ownership marker"
                );
                Ok(true)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    #[cfg(any(test, not(feature = "local-daemon")))]
    pub fn exists(&self) -> bool {
        self.path.exists()
    }

    #[cfg(feature = "local-daemon")]
    pub fn write(&self) -> Result<()> {
        use std::os::unix::fs::OpenOptionsExt;
        anyhow::ensure!(!self.owned()?, "already claimed");
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(libc::O_NOFOLLOW)
            .mode(0o600)
            .open(&self.path)?
            .sync_all()?;
        Ok(())
    }

    #[cfg(not(feature = "local-daemon"))]
    pub fn write(&self) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&self.path, b"")?;
        Ok(())
    }

    pub fn remove(&self) -> Result<()> {
        match std::fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn write_then_exists_then_remove() {
        let dir = tempdir().unwrap();
        let p = dir.path().join("marker.flag");
        let m = OwnershipMarker::at(&p);

        assert!(!m.exists());
        m.write().unwrap();
        assert!(m.exists());
        m.remove().unwrap();
        assert!(!m.exists());
    }

    #[test]
    #[cfg(feature = "local-daemon")]
    fn local_marker_rejects_symlinks_and_uses_a_distinct_path() {
        let dir = tempdir().unwrap();
        let m = OwnershipMarker::at(&dir.path().join("active"));
        let target = dir.path().join("unrelated");
        std::fs::write(&target, "keep").unwrap();
        std::os::unix::fs::symlink(&target, &m.path).unwrap();
        assert!(m.owned().is_err());
        assert!(m.write().is_err());
        assert_eq!(std::fs::read_to_string(target).unwrap(), "keep");
        assert_eq!(
            OwnershipMarker::new().path,
            PathBuf::from(
                "/Library/PrivilegedHelperTools/io.github.rainwatcher2077.openlid.active"
            )
        );
    }

    #[test]
    fn remove_nonexistent_is_ok() {
        let dir = tempdir().unwrap();
        let p = dir.path().join("never-existed");
        OwnershipMarker::at(&p).remove().unwrap();
    }

    #[test]
    #[cfg(not(feature = "local-daemon"))]
    fn write_creates_parent_directory() {
        let dir = tempdir().unwrap();
        let p = dir.path().join("nested").join("path").join("marker.flag");
        OwnershipMarker::at(&p).write().unwrap();
        assert!(p.exists());
    }

    #[test]
    #[cfg(not(feature = "local-daemon"))]
    fn new_uses_production_marker_path() {
        // Pins the contract for the production constructor: the marker
        // lives under /Library/Application Support, not in the user's
        // home dir. Crash-recovery on next helper launch checks this
        // exact path; moving it (even to a sibling location) would
        // break recovery because the helper's first action is
        // `self.marker.exists()`.
        let m = OwnershipMarker::new();
        assert!(m.path.starts_with("/Library/Application Support"));
        assert!(m.path.ends_with("sleep-prevention.enabled"));
    }

    #[test]
    fn remove_returns_err_for_non_not_found_io_failure() {
        // remove() treats "file already gone" as success (the desired
        // post-condition) but must bubble up any OTHER IO error.
        // Targeting a directory triggers a non-NotFound error (the
        // exact ErrorKind varies by platform), exercising the third
        // match arm. Regressing this to swallow all errors would let
        // crash-recovery falsely believe the marker was cleared while
        // a partial-permissions failure left a stale marker on disk.
        let dir = tempdir().unwrap();
        let m = OwnershipMarker::at(dir.path());
        let _ = m.remove().expect_err("expected non-NotFound IO error");
    }
}
