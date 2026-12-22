//! The one owner-only atomic file replace used across Locus state.
//!
//! Every writer of a private Locus file (sessions, the authority endpoint,
//! pin history, HTTP session records, community metadata) goes through
//! [`write_private`] so the safety properties live in one place:
//!
//! - the temp is a fresh `O_EXCL` + `O_NOFOLLOW` file, created `0600`, so a
//!   symlink planted at the temp name is never followed and the bytes are
//!   never readable by others, not even between open and a later chmod;
//! - the temp sits next to the target, so the rename stays on one filesystem
//!   and is atomic; rename replaces a symlink planted at the target instead
//!   of writing through it;
//! - the file is fsynced before the rename (except [`write_private_unsynced`],
//!   for advisory logs), and the temp is removed on any failure.
//!
//! Non-private files that keep the user's umask (workspace `.locus.toml`,
//! README) use [`crate::stage_file_replace`] instead.

use std::fs;
use std::io::{self, Write};
use std::path::Path;

/// Open `path` read-only without following a final symlink (`O_NOFOLLOW` on
/// Unix, where ELOOP surfaces as an error; `FILE_FLAG_OPEN_REPARSE_POINT` on
/// Windows). Callers still `fstat` the handle when
/// they need to know it is a regular file.
pub fn open_read_nofollow(path: &Path) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000);
    }
    options.open(path)
}

/// A fresh 8-byte random hex nonce for sibling temp-file names.
pub fn temp_nonce() -> String {
    crate::seal::random_hex(8)
}

/// Atomically replace `target` with `bytes` through an owner-only temp file in
/// the same directory. The directory entry is not fsynced; callers that need
/// the rename itself durable follow with [`sync_dir`].
pub fn write_private(target: &Path, bytes: &[u8]) -> io::Result<()> {
    write_replacing(target, bytes, None, 0o600)
}

/// [`write_private`] for files that must keep an existing mode (a committed
/// `.locus.toml`, a user's client config). The temp is created `O_EXCL` +
/// `O_NOFOLLOW` with `permissions` masked to `0o777` (or `default_mode` when
/// there is no prior file), then `fchmod`ed on the same fd to `permissions`
/// so bits removed by the umask are restored without chmod-ing through a path.
/// Non-Unix targets ignore both modes.
pub fn write_replacing(
    target: &Path,
    bytes: &[u8],
    permissions: Option<&fs::Permissions>,
    default_mode: u32,
) -> io::Result<()> {
    write_replacing_inner(target, bytes, permissions, default_mode, true)
}

/// [`write_private`] without the pre-rename fsync, for advisory logs whose
/// loss on a crash is harmless (pin history). Every other property holds: the
/// temp is `O_EXCL` + `O_NOFOLLOW` + `0600` and the rename is atomic, so a
/// reader sees the old file or the new one, never a partial write. On macOS
/// `sync_all` is a full-disk flush costing about 4 ms, so state that is not
/// load-bearing for authority must not pay it on every pin or switch.
pub fn write_private_unsynced(target: &Path, bytes: &[u8]) -> io::Result<()> {
    write_replacing_inner(target, bytes, None, 0o600, false)
}

fn write_replacing_inner(
    target: &Path,
    bytes: &[u8],
    permissions: Option<&fs::Permissions>,
    default_mode: u32,
    sync: bool,
) -> io::Result<()> {
    let dir = match target.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => Path::new("."),
    };
    let name = target.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "atomic write target has no file name",
        )
    })?;
    let tmp = dir.join(format!(".{}.{}.tmp", name.to_string_lossy(), temp_nonce()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mode = permissions.map_or(default_mode, |p| p.mode() & 0o777);
        options.mode(mode).custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(not(unix))]
    let _ = default_mode;
    let mut file = options.open(&tmp)?;
    let result = (|| {
        file.write_all(bytes)?;
        if let Some(permissions) = permissions {
            file.set_permissions(permissions.clone())?;
        }
        if sync {
            file.sync_all()?;
        }
        drop(file);
        fs::rename(&tmp, target)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Create a brand-new owner-only file at `target` with `O_EXCL` + `O_NOFOLLOW`
/// semantics: fails with [`io::ErrorKind::AlreadyExists`] if anything already
/// occupies `target` (including a symlink), writes `bytes`, and fsyncs the file.
/// Removes `target` if writing or syncing fails after creation.
pub fn write_private_new(target: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = options.open(target)?;
    let result = (|| {
        file.write_all(bytes)?;
        file.sync_all()
    })();
    if result.is_err() {
        drop(file);
        let _ = fs::remove_file(target);
    }
    result
}

/// Fsync a directory so a rename or create inside it is durable. A no-op off
/// Unix, where directories cannot be opened for sync.
pub fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    fs::File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// Atomic rename that fails instead of replacing an existing `target`
/// (`RENAME_EXCL` / `RENAME_NOREPLACE`), for journal installs that must never
/// clobber a concurrent write. Unsupported platforms return
/// [`io::ErrorKind::Unsupported`].
#[cfg(any(target_os = "macos", target_os = "ios"))]
pub(crate) fn rename_noreplace(source: &Path, target: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let source = CString::new(source.as_os_str().as_bytes())?;
    let target = CString::new(target.as_os_str().as_bytes())?;
    // SAFETY: both C strings are owned for the duration of the syscall.
    let result = unsafe { libc::renamex_np(source.as_ptr(), target.as_ptr(), libc::RENAME_EXCL) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// [`rename_noreplace`] via the `renameat2` syscall (`RENAME_NOREPLACE`).
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) fn rename_noreplace(source: &Path, target: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let source = CString::new(source.as_os_str().as_bytes())?;
    let target = CString::new(target.as_os_str().as_bytes())?;
    // SAFETY: both C strings are owned for the duration of the syscall.
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            source.as_ptr(),
            libc::AT_FDCWD,
            target.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// [`rename_noreplace`] is unavailable off macOS/Linux.
#[cfg(not(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "android"
)))]
pub(crate) fn rename_noreplace(_source: &Path, _target: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "atomic no-replace rename is unavailable",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[cfg(unix)]
    #[test]
    fn write_private_unsynced_keeps_private_atomic_replace_semantics() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        fs::write(&outside, b"keep").unwrap();
        let target = dir.path().join("log");
        std::os::unix::fs::symlink(&outside, &target).unwrap();
        write_private_unsynced(&target, b"new").unwrap();
        // The symlink is replaced, not written through; no temp is left behind.
        assert_eq!(fs::read(&outside).unwrap(), b"keep");
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(entries(dir.path()), ["log", "outside"]);
    }

    #[cfg(unix)]
    #[test]
    fn open_read_nofollow_reads_files_and_refuses_symlinks() {
        use std::io::Read;
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        fs::write(&real, b"data").unwrap();
        let mut text = String::new();
        open_read_nofollow(&real)
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text, "data");
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(open_read_nofollow(&link).is_err());
        assert_eq!(
            open_read_nofollow(&dir.path().join("missing"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
    }

    #[test]
    fn replaces_target_and_leaves_no_temp() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("state.json");
        fs::write(&target, b"old").unwrap();
        write_private(&target, b"new").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert_eq!(entries(dir.path()), vec!["state.json".to_string()]);
        sync_dir(dir.path()).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn creates_owner_only_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("key");
        write_private(&target, b"x").unwrap();
        let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn write_replacing_restores_existing_mode_past_the_umask() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("cfg");
        fs::write(&target, b"a").unwrap();
        let perms = fs::Permissions::from_mode(0o664);
        write_replacing(&target, b"b", Some(&perms), 0o600).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"b");
        let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o664);
        assert_eq!(entries(dir.path()), vec!["cfg".to_string()]);
    }

    #[cfg(unix)]
    #[test]
    fn replaces_symlink_at_target_without_writing_through_it() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        fs::write(&outside, b"untouched").unwrap();
        let target = dir.path().join("session.json");
        std::os::unix::fs::symlink(&outside, &target).unwrap();
        write_private(&target, b"sealed").unwrap();
        assert_eq!(fs::read(&outside).unwrap(), b"untouched");
        assert!(!fs::symlink_metadata(&target)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read(&target).unwrap(), b"sealed");
    }

    #[test]
    fn failed_rename_removes_temp() {
        let dir = tempfile::tempdir().unwrap();
        // A non-empty directory at the target makes the rename fail after the
        // temp was written.
        let target = dir.path().join("occupied");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("child"), b"x").unwrap();
        assert!(write_private(&target, b"x").is_err());
        assert_eq!(entries(dir.path()), vec!["occupied".to_string()]);
    }

    /// The journal/backup installs in credential migration rely on this:
    /// an occupied target (file, dangling symlink or directory) is never
    /// replaced, and a refused rename leaves both paths exactly as they were.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn rename_noreplace_moves_into_free_paths_and_never_clobbers() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("staged");
        let target = dir.path().join("binding.toml");
        fs::write(&source, b"new").unwrap();
        rename_noreplace(&source, &target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert!(!source.exists());

        fs::write(&source, b"newer").unwrap();
        let err = rename_noreplace(&source, &target).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert_eq!(fs::read(&source).unwrap(), b"newer");

        // A dangling symlink still occupies the name: it is not followed or replaced.
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(dir.path().join("missing"), &link).unwrap();
        let err = rename_noreplace(&source, &link).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(!dir.path().join("missing").exists());

        let occupied = dir.path().join("dir");
        fs::create_dir(&occupied).unwrap();
        assert!(rename_noreplace(&source, &occupied).is_err());
        assert_eq!(fs::read(&source).unwrap(), b"newer");

        // A missing source is an error, not a silent success.
        let err = rename_noreplace(&dir.path().join("gone"), &dir.path().join("free")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert!(!dir.path().join("free").exists());
    }

    #[test]
    fn write_private_new_refuses_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("grant.json");
        write_private_new(&target, b"first").unwrap();
        let err = write_private_new(&target, b"second").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&target).unwrap(), b"first");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[cfg(unix)]
    #[test]
    fn write_private_new_refuses_symlink_at_target() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        fs::write(&outside, b"untouched").unwrap();
        let target = dir.path().join("cap");
        std::os::unix::fs::symlink(&outside, &target).unwrap();
        assert!(write_private_new(&target, b"new").is_err());
        assert_eq!(fs::read(&outside).unwrap(), b"untouched");
    }
}
