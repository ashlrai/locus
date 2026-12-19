//! Opt-in migration of npx Locus MCP registrations to a native executable.

use anyhow::{anyhow, bail, Context, Result};
use serde_json::value::RawValue;
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

type Object<'a> = BTreeMap<String, &'a RawValue>;

struct Change {
    path: PathBuf,
    original: String,
    updated: String,
}

pub struct Rewrite(Vec<Change>);

fn native_binary() -> Result<PathBuf> {
    const NAME: &str = if cfg!(windows) {
        "locus-mcp.exe"
    } else {
        "locus-mcp"
    };
    let mut candidates = Vec::new();
    if let Some(dir) = std::env::current_exe()
        .ok()
        .as_deref()
        .and_then(Path::parent)
    {
        candidates.push(dir.join(NAME));
    }
    if let Some(home) = locus_core::store::user_home_dir() {
        candidates.push(home.join(".locus/bin").join(NAME));
    }
    if let Some(path) = std::env::var_os("PATH") {
        candidates.extend(std::env::split_paths(&path).map(|dir| dir.join(NAME)));
    }
    for candidate in candidates {
        if is_native(&candidate) {
            return candidate.canonicalize().context("resolve locus-mcp binary");
        }
    }
    bail!(
        "native locus-mcp binary not found next to `locus`, in ~/.locus/bin, or on PATH: \
         `--rewrite-configs` needs a native executable to replace npx entries — \
         install both binaries with `cargo install --locked --path crates/locus-cli` \
         (or `npm install -g @ashlrai/locus-mcp`), or omit `--rewrite-configs` (`locus pin <alias>`)"
    )
}

fn is_native(path: &Path) -> bool {
    if !locus_core::is_executable_file(path) {
        return false;
    }
    let mut magic = [0; 4];
    if fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut magic))
        .is_err()
    {
        return false;
    }
    matches!(
        &magic,
        b"\x7fELF"
            | b"\xcf\xfa\xed\xfe"
            | b"\xfe\xed\xfa\xcf"
            | b"\xca\xfe\xba\xbe"
            | b"\xbe\xba\xfe\xca"
    ) || magic.starts_with(b"MZ")
}

// Only accept the documented package and harmless npx switches before it.
// Everything after the package belongs to the MCP server and is retained.
fn package_offset(command: &str, args: &[String]) -> Option<usize> {
    let name = command.rsplit(['/', '\\']).next()?;
    if name != "npx" && name != "npx.cmd" {
        return None;
    }
    for (i, arg) in args.iter().enumerate() {
        let is_package = ["@ashlrai/locus-mcp", "locus-mcp"].iter().any(|package| {
            arg == *package
                || arg
                    .strip_prefix(&format!("{package}@"))
                    .is_some_and(|version| !version.is_empty() && !version.contains('/'))
        });
        if is_package {
            return Some(i + 1);
        }
        if !matches!(arg.as_str(), "-y" | "--yes" | "--") {
            return None;
        }
    }
    None
}

fn object(raw: &RawValue) -> Result<Object<'_>> {
    Ok(serde_json::from_str(raw.get())?)
}

fn json_servers<'a>(
    obj: &Object<'a>,
    source: &'a str,
    binary: &str,
    edits: &mut Vec<(usize, usize, String)>,
) -> Result<()> {
    let Some(servers) = obj.get("mcpServers") else {
        return Ok(());
    };
    let servers = object(servers).context("mcpServers must be an object")?;
    for server in servers.values() {
        let Ok(entry) = object(server) else { continue };
        let (Some(command), Some(args)) = (entry.get("command"), entry.get("args")) else {
            continue;
        };
        let (Ok(command_value), Ok(args_value)) = (
            serde_json::from_str::<String>(command.get()),
            serde_json::from_str::<Vec<String>>(args.get()),
        ) else {
            continue;
        };
        let Some(offset) = package_offset(&command_value, &args_value) else {
            continue;
        };
        for (raw, replacement) in [
            (*command, serde_json::to_string(binary)?),
            (*args, serde_json::to_string(&args_value[offset..])?),
        ] {
            let start = raw.get().as_ptr() as usize - source.as_ptr() as usize;
            edits.push((start, start + raw.get().len(), replacement));
        }
    }
    Ok(())
}

fn rewrite_json(source: &str, binary: &str, claude: bool) -> Result<String> {
    let root: Object<'_> = serde_json::from_str(source).context("invalid JSON config")?;
    let mut edits = Vec::new();
    json_servers(&root, source, binary, &mut edits)?;
    if claude {
        if let Some(projects) = root.get("projects") {
            for project in object(projects)
                .context("projects must be an object")?
                .values()
            {
                if let Ok(project) = object(project) {
                    json_servers(&project, source, binary, &mut edits)?;
                }
            }
        }
    }
    let mut output = source.to_owned();
    edits.sort_by_key(|edit| std::cmp::Reverse(edit.0));
    for (start, end, replacement) in edits {
        output.replace_range(start..end, &replacement);
    }
    Ok(output)
}

fn rewrite_toml(source: &str, binary: &str) -> Result<String> {
    // Name the line only: toml_edit's own message quotes the offending line,
    // which in a client config can be a credential.
    let mut doc = source
        .parse::<toml_edit::DocumentMut>()
        .map_err(|e| match e.span() {
            Some(span) => anyhow!(
                "invalid TOML config at line {}; fix that line (or move the file aside) and re-run",
                source[..span.start.min(source.len())].matches('\n').count() + 1
            ),
            None => anyhow!("invalid TOML config; fix the file (or move it aside) and re-run"),
        })?;
    if let Some(servers) = doc
        .get_mut("mcp_servers")
        .and_then(toml_edit::Item::as_table_like_mut)
    {
        for (_, entry) in servers.iter_mut() {
            let Some(entry) = entry.as_table_like_mut() else {
                continue;
            };
            let Some(command) = entry.get("command").and_then(toml_edit::Item::as_str) else {
                continue;
            };
            let Some(args) = entry.get("args").and_then(toml_edit::Item::as_array) else {
                continue;
            };
            let Some(args_value) = args
                .iter()
                .map(|v| v.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>()
            else {
                continue;
            };
            let Some(offset) = package_offset(command, &args_value) else {
                continue;
            };
            let cmd = entry
                .get_mut("command")
                .and_then(toml_edit::Item::as_value_mut)
                .expect("string value");
            let decor = cmd.decor().clone();
            *cmd = toml_edit::Value::from(binary);
            *cmd.decor_mut() = decor;
            let args = entry
                .get_mut("args")
                .and_then(toml_edit::Item::as_array_mut)
                .expect("array value");
            for _ in 0..offset {
                args.remove(0);
            }
        }
    }
    Ok(doc.to_string())
}

/// User configs `pin --rewrite-configs` may rewrite, relative to the home
/// directory, with the entry shape each one uses.
pub(crate) const HOME_CONFIGS: [(&str, u8); 3] = [
    (".codex/config.toml", 0),
    (".claude.json", 1),
    (".cursor/mcp.json", 2),
];

pub fn prepare() -> Result<Rewrite> {
    let binary = native_binary()?;
    let binary = binary.to_str().context("locus-mcp path is not UTF-8")?;
    let home = locus_core::store::user_home_dir().context(
        "cannot find your home directory: `--rewrite-configs` edits client configs under $HOME — \
         set HOME and re-run `locus pin <alias> --rewrite-configs`, or pin without rewriting (`locus pin <alias>`)",
    )?;
    let mut changes = Vec::new();
    for (relative, kind) in HOME_CONFIGS {
        let path = home.join(relative);
        let original = match read_config(&path) {
            Ok((data, _)) => data,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(read_error(&path, err)),
        };
        let updated = if kind == 0 {
            rewrite_toml(&original, binary)
        } else {
            rewrite_json(&original, binary, kind == 1)
        }
        .map_err(|err| {
            anyhow!(
                "refusing to rewrite {} ({err:#}): Locus never modifies a client config it cannot parse \
                 so other MCP servers are not lost — fix the file or move it aside, then re-run \
                 `locus pin <alias> --rewrite-configs` (or omit `--rewrite-configs` to pin without rewriting)",
                path.display()
            )
        })?;
        if updated != original {
            changes.push(Change {
                path,
                original,
                updated,
            });
        }
    }
    Ok(Rewrite(changes))
}

const NOT_REGULAR_SYMLINK: &str = "it is a symlink";
const NOT_REGULAR_FILE: &str = "it is not a regular file";
const NOT_REGULAR_HARDLINK: &str = "it has multiple hard links";

/// A config read failure, phrased as what to do. Symlinks, hard links and
/// non-regular files are refused on purpose (the write could land in another
/// file, such as a client auth file); say so instead of a raw `os error`.
fn read_error(path: &Path, err: std::io::Error) -> anyhow::Error {
    #[cfg(unix)]
    let is_symlink_loop = err.raw_os_error() == Some(libc::ELOOP);
    #[cfg(not(unix))]
    let is_symlink_loop = false;
    let reason = if is_symlink_loop {
        Some(NOT_REGULAR_SYMLINK)
    } else if err.kind() == std::io::ErrorKind::InvalidInput {
        [NOT_REGULAR_SYMLINK, NOT_REGULAR_FILE, NOT_REGULAR_HARDLINK]
            .into_iter()
            .find(|r| err.to_string() == *r)
    } else {
        None
    };
    match reason {
        Some(reason) => anyhow!(
            "refusing to rewrite {}: {reason} — Locus only rewrites a regular file with a single link, \
             so the edit cannot land in another file (such as a client auth file); replace it with a \
             regular copy of the file it points to, then re-run `locus pin <alias> --rewrite-configs`, \
             or pin without rewriting (`locus pin <alias>`)",
            path.display()
        ),
        None => anyhow::Error::new(err).context(format!(
            "cannot read {} for `--rewrite-configs`; check its permissions, or pin without rewriting (`locus pin <alias>`)",
            path.display()
        )),
    }
}

// Open without following a final symlink, and inspect the opened file before
// reading it. This also refuses hard links to an unrelated authentication file.
fn read_config(path: &Path) -> std::io::Result<(String, fs::Metadata)> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(not(unix))]
    if fs::symlink_metadata(path)?.file_type().is_symlink() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            NOT_REGULAR_SYMLINK,
        ));
    }
    let mut file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            NOT_REGULAR_FILE,
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.nlink() != 1 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                NOT_REGULAR_HARDLINK,
            ));
        }
    }
    let mut content = String::new();
    file.read_to_string(&mut content)?;
    Ok((content, metadata))
}

impl Rewrite {
    pub fn apply(self) -> Result<()> {
        for change in self.0 {
            // Do not overwrite changes made since preparation.
            let (current, metadata) =
                read_config(&change.path).map_err(|err| read_error(&change.path, err))?;
            if current != change.original {
                bail!(
                    "config changed during pin: {} — another process modified the file while pinning, \
                     so Locus left it untouched; re-run `locus pin <alias> --rewrite-configs` to retry",
                    change.path.display()
                );
            }
            let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%S%.9fZ");
            let mut backup = change.path.as_os_str().to_os_string();
            backup.push(format!(".{stamp}.bak"));
            let backup = PathBuf::from(backup);
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options
                .open(&backup)
                .with_context(|| format!("create backup {}", backup.display()))?;
            file.write_all(change.original.as_bytes())?;
            file.sync_all()?;
            locus_core::fs_atomic::write_replacing(
                &change.path,
                change.updated.as_bytes(),
                Some(&metadata.permissions()),
                0o600,
            )
            .with_context(|| format!("replace {}", change.path.display()))?;
            eprintln!(
                "Updated {} (backup {})",
                change.path.display(),
                backup.display()
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_known_npx_invocations_are_migrated() {
        let source = r#"{"mcpServers":{"a":{"command":"npx","args":["--yes","@ashlrai/locus-mcp","--http"]},"b":{"command":"npx","args":["--package=other","locus-mcp"]},"c":{"command":"node","args":["locus-mcp"]},"d":{"command":"npx","args":["locus-mcp-extra"]}}}"#;
        let output = rewrite_json(source, "/native/locus-mcp", false).unwrap();
        let v: serde_json::Value = serde_json::from_str(&output).unwrap();
        assert_eq!(v["mcpServers"]["a"]["args"], serde_json::json!(["--http"]));
        for name in ["b", "c", "d"] {
            let original: serde_json::Value = serde_json::from_str(source).unwrap();
            assert_eq!(v["mcpServers"][name], original["mcpServers"][name]);
        }
        assert_eq!(
            rewrite_json(&output, "/native/locus-mcp", false).unwrap(),
            output
        );
    }

    #[test]
    fn versioned_package_is_supported() {
        assert_eq!(
            package_offset("npx", &["-y".into(), "@ashlrai/locus-mcp@latest".into()]),
            Some(2)
        );
        assert_eq!(package_offset("npx", &["locus-mcp@".into()]), None);
    }

    #[test]
    fn malformed_toml_names_the_line_without_quoting_it() {
        let source = "[mcp_servers]\nok = 1\ntoken = sk-not-quoted-secret\n";
        let err = rewrite_toml(source, "/native/locus-mcp")
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "invalid TOML config at line 3; fix that line (or move the file aside) and re-run"
        );
    }

    #[test]
    fn toml_inline_tables_and_other_servers_are_preserved() {
        let source = "# comment\n[mcp_servers]\nlocus = { command = 'npx', args = ['-y', 'locus-mcp', '--http'], env = { KEEP = 'yes' } }\nother = { command = 'npx', args = ['other'] }\n";
        let output = rewrite_toml(source, "/native/locus-mcp").unwrap();
        let doc = output.parse::<toml_edit::DocumentMut>().unwrap();
        assert_eq!(
            doc["mcp_servers"]["locus"]["command"].as_str(),
            Some("/native/locus-mcp")
        );
        assert_eq!(
            doc["mcp_servers"]["locus"]["args"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert!(
            output.contains("# comment")
                && output.contains("other = { command = 'npx', args = ['other'] }")
        );
        assert_eq!(rewrite_toml(&output, "/native/locus-mcp").unwrap(), output);
    }

    #[test]
    fn concurrent_config_edit_during_apply_names_retry_command() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp.json");
        let original = r#"{"mcpServers":{}}"#.to_string();
        fs::write(&path, &original).unwrap();
        let rewrite = Rewrite(vec![Change {
            path: path.clone(),
            original,
            updated: r#"{"mcpServers":{"locus":{}}}"#.to_string(),
        }]);
        fs::write(&path, r#"{"mcpServers":{"edited":{}}}"#).unwrap();
        let err = rewrite.apply().unwrap_err().to_string();
        assert!(err.contains("config changed during pin"), "{err}");
        assert!(
            err.contains("`locus pin <alias> --rewrite-configs`"),
            "{err}"
        );
    }

    /// Symlinked, hard-linked or non-regular configs are refused with the
    /// reason and the two ways forward, never a raw `os error`.
    #[cfg(unix)]
    #[test]
    fn unsafe_config_shapes_name_the_reason_and_fix() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("auth.json");
        fs::write(&target, "{}").unwrap();
        let link = dir.path().join("link.json");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let hard = dir.path().join("hard.json");
        fs::hard_link(&target, &hard).unwrap();
        let sub = dir.path().join("dir.json");
        fs::create_dir(&sub).unwrap();
        for (path, reason) in [
            (&link, "it is a symlink"),
            (&hard, "it has multiple hard links"),
            (&sub, "it is not a regular file"),
        ] {
            let err = read_config(path).unwrap_err();
            let msg = format!("{:#}", read_error(path, err));
            assert!(msg.contains("refusing to rewrite"), "{msg}");
            assert!(msg.contains(reason), "{msg}");
            assert!(
                msg.contains("`locus pin <alias> --rewrite-configs`"),
                "{msg}"
            );
            assert!(msg.contains("`locus pin <alias>`"), "{msg}");
            assert!(!msg.contains("os error"), "{msg}");
        }
    }

    #[test]
    fn other_read_failures_keep_the_cause_and_name_the_fallback() {
        let path = Path::new("/nonexistent/config.toml");
        let err = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        let msg = format!("{:#}", read_error(path, err));
        assert!(
            msg.contains("cannot read /nonexistent/config.toml"),
            "{msg}"
        );
        assert!(msg.contains("permission denied"), "{msg}");
        assert!(msg.contains("`locus pin <alias>`"), "{msg}");
    }
}
