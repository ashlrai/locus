//! Private atomic workspace update shared by Store and its regression tests.

use crate::binding::Binding;
use crate::error::{LocusError, Result};
use crate::workspace::WorkspaceConfig;
use std::{fs, path::Path};

/// Read an existing `.locus.toml` through one `O_NOFOLLOW` fd, checked with
/// `fstat` to be a regular file, so a symlink swapped in can never be read.
/// `Ok(None)` when absent.
pub(crate) fn read_locus_toml_nofollow(file: &Path) -> Result<Option<(String, fs::Permissions)>> {
    use std::io::Read;
    let mut f = match crate::fs_atomic::open_read_nofollow(file) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        #[cfg(unix)]
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
            return Err(LocusError::msg(format!(
                "{} is a symlink; refusing to write through it — \
                 Locus never follows `.locus.toml` symlinks; replace it with a regular file or remove it, \
                 then re-run `locus workspace --default <alias>`",
                file.display()
            )))
        }
        Err(e) => return Err(e.into()),
    };
    let metadata = f.metadata()?;
    if !metadata.is_file() {
        return Err(LocusError::msg(format!(
            "{} is not a regular file; refusing to write it — \
             remove or move it aside, then re-run `locus workspace --default <alias>`",
            file.display()
        )));
    }
    let mut text = String::new();
    f.read_to_string(&mut text)?;
    Ok(Some((text, metadata.permissions())))
}

/// Atomically set `default_binding` in a `.locus.toml`, keeping other keys.
pub(crate) fn write_default_binding(file: &Path, binding: &Binding) -> Result<()> {
    write_default_binding_with_sync(file, binding, crate::fs_atomic::sync_dir)
}

pub(crate) fn write_default_binding_with_sync(
    file: &Path,
    binding: &Binding,
    sync_parent: impl FnOnce(&Path) -> std::io::Result<()>,
) -> Result<()> {
    use std::io::Write;
    let existing = read_locus_toml_nofollow(file)?;
    // Recheck the policy from the exact read used to build the update: a
    // policy changed since planning must not allow a blocked winner through.
    if let Some((text, _)) = &existing {
        let cfg = WorkspaceConfig::parse(text)?;
        if !cfg.allows(&binding.alias) && !cfg.allows(&binding.id) {
            return Err(LocusError::binding_not_allowed(
                &binding.alias,
                file,
                &cfg.allowed_bindings,
            ));
        }
    }
    // Edit in place so a hand-written (usually committed) `.locus.toml` keeps
    // its comments, key order and formatting; only `default_binding` changes.
    let mut doc = match &existing {
        Some((text, _)) => text
            .parse::<toml_edit::DocumentMut>()
            .map_err(|e| LocusError::msg(format!("{}: {e}", file.display())))?,
        None => {
            let mut d = toml_edit::DocumentMut::new();
            d["version"] = toml_edit::value(1);
            d
        }
    };
    let mut value = toml_edit::Value::from(binding.alias.as_str());
    if let Some(old) = doc
        .get("default_binding")
        .and_then(toml_edit::Item::as_value)
    {
        // Keep the operator's inline comment and spacing around the value.
        *value.decor_mut() = old.decor().clone();
    }
    doc["default_binding"] = toml_edit::Item::Value(value);
    let text = doc.to_string();
    let dir = file
        .parent()
        .ok_or_else(|| LocusError::msg("workspace file has no parent"))?;
    let tmp = dir.join(format!(
        ".locus.toml.{}.tmp",
        crate::fs_atomic::temp_nonce()
    ));
    let mut o = fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        use std::os::unix::fs::PermissionsExt;
        let mode = existing
            .as_ref()
            .map(|(_, permissions)| permissions.mode() & 0o777)
            .unwrap_or(0o644);
        o.mode(mode).custom_flags(libc::O_NOFOLLOW);
    }
    let res = (|| -> std::io::Result<()> {
        let mut f = o.open(&tmp)?;
        f.write_all(text.as_bytes())?;
        if let Some((_, permissions)) = existing {
            // fchmod restores bits removed by umask using the same fd whose
            // contents are synced below; never chmod through the target path.
            f.set_permissions(permissions)?;
        }
        f.sync_all()?;
        fs::rename(&tmp, file)?;
        // File fsync alone does not make its new directory entry durable.
        sync_parent(dir)
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res.map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn non_regular_and_symlink_workspace_files_name_fix_command() {
        let dir = tempdir().unwrap();
        let subdir = dir.path().join(".locus.toml");
        fs::create_dir(&subdir).unwrap();
        let err = read_locus_toml_nofollow(&subdir).unwrap_err().to_string();
        assert!(err.contains("not a regular file"), "{err}");
        assert!(err.contains("`locus workspace --default <alias>`"), "{err}");

        #[cfg(unix)]
        {
            let target = dir.path().join("target.toml");
            fs::write(&target, "version = 1\n").unwrap();
            let link = dir.path().join("link.toml");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            let err = read_locus_toml_nofollow(&link).unwrap_err().to_string();
            assert!(err.contains("is a symlink"), "{err}");
            assert!(err.contains("`locus workspace --default <alias>`"), "{err}");
        }
    }
}
