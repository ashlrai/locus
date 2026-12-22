//! Deterministic `dir/*.<ext>` scans shared by every `$LOCUS_HOME` inventory.
//!
//! Bindings (`*.toml`), sessions (`*.json`), approvals (`*.json`), archives
//! (`*.jsonl`) and HTTP session records all scan the same way: an absent
//! directory scans as empty, unreadable entries are skipped, and files come
//! out sorted by file name so results never depend on filesystem order.
//! Each file's read result travels with its path so the caller picks
//! skip-corrupt or fail-closed per entry.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Every `dir/*.<ext>` path, sorted by file name. `ext` is the bare
/// extension (`"json"`, `"toml"`). `Ok(vec![])` when `dir` is absent.
pub fn list_files(dir: &Path, ext: &str) -> io::Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        // Name the directory (the OS error alone says only "Permission
        // denied"); the kind is kept so callers still match on it.
        Err(e) => {
            return Err(io::Error::new(
                e.kind(),
                format!(
                    "cannot list {}: {}",
                    dir.display(),
                    crate::error::io_reason(&e)
                ),
            ));
        }
    };
    let mut paths: Vec<_> = entries
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|e| e.to_str()) == Some(ext))
        .collect();
    paths.sort();
    Ok(paths)
}

/// [`list_files`] plus `read_to_string` per path: each file's read result
/// travels with its path so the caller chooses between skipping a corrupt
/// file and failing closed on it.
pub fn list_files_text(dir: &Path, ext: &str) -> io::Result<Vec<(PathBuf, io::Result<String>)>> {
    Ok(list_files(dir, ext)?
        .into_iter()
        .map(|path| (path.clone(), fs::read_to_string(&path)))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_dir_scans_empty() {
        let dir = tempfile::tempdir().unwrap();
        let gone = dir.path().join("gone");
        assert!(list_files(&gone, "json").unwrap().is_empty());
        assert!(list_files_text(&gone, "json").unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_dir_error_names_the_directory_and_keeps_its_kind() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let locked = dir.path().join("bindings");
        fs::create_dir(&locked).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let result = list_files(&locked, "toml");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
        // Root reads anything; the assertion only applies when access fails.
        if let Err(e) = result {
            assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
            let text = e.to_string();
            assert!(text.contains(&locked.display().to_string()), "{text}");
            assert!(!text.contains("os error"), "{text}");
        }
    }

    #[test]
    fn filters_by_extension_and_sorts_by_file_name() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["b.json", "a.json", "c.toml", ".hidden.json"] {
            fs::write(dir.path().join(name), name).unwrap();
        }
        fs::create_dir(dir.path().join("d.json")).unwrap();
        let paths = list_files(dir.path(), "json").unwrap();
        let names: Vec<_> = paths
            .iter()
            .map(|p| p.file_name().unwrap().to_str().unwrap().to_string())
            .collect();
        assert_eq!(names, [".hidden.json", "a.json", "b.json", "d.json"]);
        let text = list_files_text(dir.path(), "json").unwrap();
        // The directory entry `d.json` reports its read error per entry.
        let dir_entry = text
            .iter()
            .find(|(p, _)| p.file_name().unwrap() == "d.json")
            .unwrap();
        assert!(dir_entry.1.is_err());
        for (path, raw) in &text {
            if let Ok(raw) = raw {
                let name = path.file_name().unwrap().to_str().unwrap();
                assert_eq!(raw, name);
            }
        }
    }

    /// Only an absent directory scans as empty. Anything else in its place
    /// is an error, so a caller never mistakes a broken home for "no records".
    #[test]
    fn a_file_where_the_directory_should_be_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sessions");
        fs::write(&file, "not a directory").unwrap();
        assert!(list_files(&file, "json").is_err());
        assert!(list_files_text(&file, "json").is_err());
    }

    #[test]
    fn only_the_exact_final_extension_matches() {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "keep.json",
            "two.part.json",
            "upper.JSON",
            "backup.json.bak",
            "archive.jsonl",
            "json",
            "noext",
        ] {
            fs::write(dir.path().join(name), "").unwrap();
        }
        let names: Vec<_> = list_files(dir.path(), "json")
            .unwrap()
            .iter()
            .map(|p| p.file_name().unwrap().to_str().unwrap().to_string())
            .collect();
        assert_eq!(names, ["keep.json", "two.part.json"]);
    }

    /// One unreadable record must not hide its neighbours: its error travels
    /// with its own path and every other file still comes back, in order.
    #[test]
    fn an_unreadable_file_reports_its_own_error_and_keeps_its_neighbours() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.toml"), "first").unwrap();
        fs::write(dir.path().join("b.toml"), [0xff, 0xfe]).unwrap();
        fs::write(dir.path().join("c.toml"), "third").unwrap();
        let text = list_files_text(dir.path(), "toml").unwrap();
        let seen: Vec<_> = text
            .iter()
            .map(|(path, raw)| {
                let name = path.file_name().unwrap().to_str().unwrap();
                (name, raw.as_deref().ok())
            })
            .collect();
        assert_eq!(
            seen,
            [
                ("a.toml", Some("first")),
                ("b.toml", None),
                ("c.toml", Some("third"))
            ]
        );
    }
}
