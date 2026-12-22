//! Public contract of the owner-only atomic writers every private Locus file
//! goes through: replace-not-write-through, owner-only mode, no leftovers.

use locus_core::fs_atomic::{
    open_read_nofollow, temp_nonce, write_private, write_private_new, write_private_unsynced,
    write_replacing,
};
use std::fs;

fn names(dir: &std::path::Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

#[test]
fn write_private_replaces_content_and_leaves_no_temp_files() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("state.json");
    write_private(&target, b"one").unwrap();
    write_private(&target, b"two-longer").unwrap();
    write_private_unsynced(&target, b"3").unwrap();
    assert_eq!(fs::read(&target).unwrap(), b"3");
    assert_eq!(names(dir.path()), ["state.json"]);
}

#[cfg(unix)]
#[test]
fn private_files_are_owner_only_even_over_a_world_readable_original() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("s");
    fs::write(&target, b"old").unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
    write_private(&target, b"new").unwrap();
    assert_eq!(
        fs::metadata(&target).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let fresh = dir.path().join("fresh");
    write_private_new(&fresh, b"x").unwrap();
    assert_eq!(
        fs::metadata(&fresh).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[cfg(unix)]
#[test]
fn a_symlink_at_the_target_is_replaced_never_written_through() {
    let dir = tempfile::tempdir().unwrap();
    let victim = dir.path().join("victim");
    fs::write(&victim, b"precious").unwrap();
    let target = dir.path().join("link");
    std::os::unix::fs::symlink(&victim, &target).unwrap();
    write_private(&target, b"payload").unwrap();
    assert_eq!(fs::read(&victim).unwrap(), b"precious");
    assert_eq!(fs::read(&target).unwrap(), b"payload");
    assert!(!fs::symlink_metadata(&target)
        .unwrap()
        .file_type()
        .is_symlink());
}

#[cfg(unix)]
#[test]
fn write_private_new_refuses_anything_already_there_including_symlinks() {
    let dir = tempfile::tempdir().unwrap();
    let existing = dir.path().join("e");
    fs::write(&existing, b"keep").unwrap();
    let err = write_private_new(&existing, b"x").unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
    assert_eq!(fs::read(&existing).unwrap(), b"keep");

    let link = dir.path().join("l");
    std::os::unix::fs::symlink(dir.path().join("nowhere"), &link).unwrap();
    assert!(write_private_new(&link, b"x").is_err());
    assert!(!dir.path().join("nowhere").exists());
}

#[cfg(unix)]
#[test]
fn write_replacing_applies_the_requested_mode_or_the_default() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("cfg");
    write_replacing(&target, b"a", None, 0o640).unwrap();
    assert_eq!(
        fs::metadata(&target).unwrap().permissions().mode() & 0o777,
        0o640
    );
    let keep = fs::Permissions::from_mode(0o644);
    write_replacing(&target, b"b", Some(&keep), 0o600).unwrap();
    assert_eq!(
        fs::metadata(&target).unwrap().permissions().mode() & 0o777,
        0o644
    );
    assert_eq!(fs::read(&target).unwrap(), b"b");
}

#[test]
fn a_failed_write_leaves_the_original_and_no_temp_behind() {
    let dir = tempfile::tempdir().unwrap();
    // A directory at the target makes the final rename fail.
    let target = dir.path().join("occupied");
    fs::create_dir(&target).unwrap();
    fs::write(target.join("child"), b"c").unwrap();
    assert!(write_private(&target, b"x").is_err());
    assert_eq!(names(dir.path()), ["occupied"]);
    // No file name at all is an input error, not a panic.
    assert!(write_private(std::path::Path::new("/"), b"x").is_err());
}

#[cfg(unix)]
#[test]
fn open_read_nofollow_reads_files_and_refuses_a_final_symlink() {
    use std::io::Read;
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real");
    fs::write(&real, b"hello").unwrap();
    let mut s = String::new();
    open_read_nofollow(&real)
        .unwrap()
        .read_to_string(&mut s)
        .unwrap();
    assert_eq!(s, "hello");
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    assert!(open_read_nofollow(&link).is_err());
}

#[test]
fn temp_nonces_are_unique_hex() {
    let a = temp_nonce();
    assert_eq!(a.len(), 16);
    assert!(a.bytes().all(|b| b.is_ascii_hexdigit()));
    assert_ne!(a, temp_nonce());
}
