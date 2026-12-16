//! The one atomic-replace primitive for small private state files (sessions,
//! authority endpoint, pin history, community metadata, HTTP sessions).
//!
//! Callers pick the temp name (a sibling of the target, so `rename` stays on
//! one filesystem) and any pre/post checks; the write discipline lives here.

use std::fs;
use std::io::{self, Write};
use std::path::Path;

/// Replace `path` with `bytes` through the fresh sibling temp file `tmp`.
///
/// `tmp` is opened `create_new` (`O_CREAT|O_EXCL`: an existing entry there —
/// a planted symlink included — is refused, never followed or truncated) with
/// mode 0600 on Unix from creation, so the contents are never readable by
/// others, not even briefly. It is written, fsynced and renamed onto `path`;
/// `rename` replaces a symlink planted at `path` rather than writing through
/// it. If anything after creation fails, the temp is removed and `path` keeps
/// its previous contents. A temp this call did not create is never removed.
///
/// The parent directory is not fsynced; callers that need the rename itself
/// durable follow up with [`sync_dir`].
pub fn write_private_atomic(tmp: &Path, path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(tmp)?;
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    // Close before rename/remove: Windows refuses both on an open handle.
    drop(file);
    let result = written.and_then(|()| fs::rename(tmp, path));
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

/// Make a rename inside `dir` durable (fsync the directory). No-op off Unix,
/// where a directory cannot be opened for syncing.
pub fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    fs::File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_target_and_leaves_no_temp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let tmp = dir.path().join(".state.json.tmp");
        fs::write(&path, b"old").unwrap();
        write_private_atomic(&tmp, &path, b"new").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert!(!tmp.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        sync_dir(dir.path()).unwrap();
    }

    #[test]
    fn existing_temp_is_refused_and_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let tmp = dir.path().join(".state.json.tmp");
        fs::write(&tmp, b"someone else's").unwrap();
        let err = write_private_atomic(&tmp, &path, b"new").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&tmp).unwrap(), b"someone else's");
        assert!(!path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn symlink_at_target_is_replaced_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        fs::write(&outside, b"keep").unwrap();
        let path = dir.path().join("state.json");
        std::os::unix::fs::symlink(&outside, &path).unwrap();
        write_private_atomic(&dir.path().join(".t.tmp"), &path, b"new").unwrap();
        assert_eq!(fs::read(&outside).unwrap(), b"keep");
        assert!(!fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read(&path).unwrap(), b"new");
    }

    #[test]
    fn failed_rename_removes_temp() {
        let dir = tempfile::tempdir().unwrap();
        // Renaming a file onto a non-empty directory fails on every platform.
        let path = dir.path().join("occupied");
        fs::create_dir(&path).unwrap();
        fs::write(path.join("child"), b"x").unwrap();
        let tmp = dir.path().join(".t.tmp");
        assert!(write_private_atomic(&tmp, &path, b"new").is_err());
        assert!(!tmp.exists());
    }
}
