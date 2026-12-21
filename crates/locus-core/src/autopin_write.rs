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
    let existing = read_locus_toml_nofollow(file)?;
    let malformed = |e: &dyn std::fmt::Display| {
        LocusError::msg(format!(
            "workspace policy malformed at {}: {e} — nothing was written; fix the TOML in that \
             file, or regenerate it with `locus workspace --default <alias> --force`",
            file.display()
        ))
    };
    // Recheck the policy from the exact read used to build the update: a
    // policy changed since planning must not allow a blocked winner through.
    if let Some((text, _)) = &existing {
        let cfg = WorkspaceConfig::parse(text).map_err(|e| malformed(&e))?;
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
            .map_err(|e| malformed(&e))?,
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
    crate::fs_atomic::write_replacing(
        file,
        text.as_bytes(),
        existing.as_ref().map(|(_, permissions)| permissions),
        0o644,
    )?;
    // File fsync alone does not make its new directory entry durable.
    sync_parent(dir)?;
    Ok(())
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

    fn binding(alias: &str) -> Binding {
        Binding::parse_toml(&format!(
            "[binding]\nid='bnd_{alias}'\nalias='{alias}'\ntenant='t'\n\
             [[binding.providers]]\nprovider='github'\naccount='a'\ncredential_ref='env:X'\n"
        ))
        .unwrap()
    }

    #[test]
    fn absent_file_is_created_as_a_version_1_workspace() {
        let dir = tempdir().unwrap();
        let file = dir.path().join(".locus.toml");
        write_default_binding(&file, &binding("acme")).unwrap();
        let cfg = WorkspaceConfig::parse(&fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(cfg.version, 1);
        assert_eq!(cfg.default_binding.as_deref(), Some("acme"));
        assert!(!cfg.require_pin);
    }

    #[test]
    fn rewrite_changes_only_default_binding_and_keeps_the_operators_text() {
        let dir = tempdir().unwrap();
        let file = dir.path().join(".locus.toml");
        fs::write(
            &file,
            "# team policy\nversion = 1\ndefault_binding = \"personal\" # old\n\
             allowed_bindings = [\"personal\", \"acme\"]\nrequire_pin = true\n",
        )
        .unwrap();
        write_default_binding(&file, &binding("acme")).unwrap();
        let text = fs::read_to_string(&file).unwrap();
        assert!(text.starts_with("# team policy\n"), "{text}");
        assert!(text.contains("default_binding = \"acme\" # old"), "{text}");
        let cfg = WorkspaceConfig::parse(&text).unwrap();
        assert_eq!(cfg.allowed_bindings, ["personal", "acme"]);
        assert!(cfg.require_pin);
        // Writing the same value again is a no-op on content.
        write_default_binding(&file, &binding("acme")).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), text);
    }

    #[test]
    fn allowlist_accepts_the_binding_id_as_well_as_the_alias() {
        let dir = tempdir().unwrap();
        let file = dir.path().join(".locus.toml");
        fs::write(&file, "allowed_bindings = [\"bnd_acme\"]\n").unwrap();
        write_default_binding(&file, &binding("acme")).unwrap();
        assert!(fs::read_to_string(&file)
            .unwrap()
            .contains("default_binding = \"acme\""));
    }

    #[cfg(unix)]
    #[test]
    fn rewrite_keeps_the_existing_file_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let file = dir.path().join(".locus.toml");
        fs::write(&file, "version = 1\n").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o640)).unwrap();
        write_default_binding(&file, &binding("acme")).unwrap();
        let mode = fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o640);
    }

    #[test]
    fn a_failed_directory_sync_is_reported_not_swallowed() {
        let dir = tempdir().unwrap();
        let file = dir.path().join(".locus.toml");
        let err = write_default_binding_with_sync(&file, &binding("acme"), |_| {
            Err(std::io::Error::other("sync boom"))
        })
        .unwrap_err()
        .to_string();
        assert!(err.contains("sync boom"), "{err}");
    }
}
