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
        Err(e) => return Err(e),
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
}
