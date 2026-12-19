//! Launch-time selection of upstreams already authorized by the sealed pin.
//!
//! Routes only narrow authority. They never replace a binding's executable,
//! credential reference, scope, or policy, and discovery never starts workers.

use anyhow::{bail, Result};
use locus_core::{Binding, Session};
use std::collections::BTreeSet;

#[derive(Debug, Clone, Default)]
pub(crate) struct Routes {
    providers: BTreeSet<String>,
}

impl Routes {
    pub(crate) fn insert(&mut self, provider: &str) -> Result<()> {
        // Provider selectors cannot carry tool names, namespace aliases, paths,
        // or commands. Keep diagnostics values-free for malformed input.
        if provider.len() > 64
            || provider.contains("__")
            || !provider
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_lowercase)
            || !provider
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_' || c == b'-')
        {
            bail!(
                "--route requires a lowercase provider name (letters, digits, _ or -; max 64 bytes) — \
                 e.g. `locus-mcp --route github` (list binding providers with `locus binding list`)"
            );
        }
        self.providers.insert(provider.to_owned());
        Ok(())
    }

    pub(crate) fn is_enabled(&self) -> bool {
        !self.providers.is_empty()
    }

    pub(crate) fn allows_tool(&self, tool: &str) -> bool {
        !self.is_enabled()
            || tool
                .split_once('.')
                .is_some_and(|(provider, _)| self.providers.contains(provider))
    }

    pub(crate) fn validate(&self, session: &Session, bindings: &[(String, Binding)]) -> Result<()> {
        if !self.is_enabled() {
            return Ok(());
        }
        if session.is_namespaced() || bindings.len() != 1 {
            bail!(
                "--route requires one exclusively pinned binding, but the current pin is \
                 namespaced or spans several bindings; pin a single binding with \
                 `locus enter <alias>`, then restart the MCP server"
            );
        }
        let (label, binding) = &bindings[0];
        let alias = locus_core::recovery::alias_or_placeholder(label);
        for provider in &self.providers {
            let Some(bound) = binding.provider(provider) else {
                bail!(
                    "routed provider `{provider}` is absent from the pinned binding; list its \
                     providers with `locus binding show {alias}` and drop that `--route`, or pin \
                     a binding that includes it with `locus enter <alias>`"
                );
            };
            if !bound.has_upstream() {
                bail!(
                    "routed provider `{provider}` has no upstream MCP configured in the pinned \
                     binding; add a `[binding.providers.upstream]` table to \
                     `$LOCUS_HOME/bindings/{alias}.toml` (recipes: `locus topic upstream`), then re-pin \
                     with `locus enter {alias}` and restart the MCP server"
                );
            }
        }
        Ok(())
    }
}

/// Same presence-based marker as RQ-LOCUS-SPAWN-LEAK. The existing provider
/// marker also protects workers launched by versions predating that change.
pub(crate) fn is_upstream_child() -> bool {
    std::env::var_os("LOCUS_MCP_UPSTREAM_CHILD").is_some()
        || std::env::var_os("LOCUS_WORKER_PROVIDER").is_some()
}

/// Refuse direct self-reference before even starting a child. The child-side
/// markers remain necessary for shell scripts and other opaque wrappers.
pub(crate) fn check_upstream(binding: &Binding, provider: &str) -> Result<()> {
    let Some(spec) = binding.provider(provider).and_then(|p| p.upstream.as_ref()) else {
        return Ok(());
    };
    let expanded = spec.expand()?;
    let path = std::path::Path::new(&expanded.command);
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let is_self = std::env::current_exe()
        .ok()
        .and_then(|exe| {
            let exe = std::fs::canonicalize(exe).ok()?;
            let command = std::fs::canonicalize(path).ok()?;
            Some(exe == command)
        })
        .unwrap_or(false);
    if is_self
        || matches!(name, "locus-mcp" | "locus-mcp.exe")
        || (matches!(name, "locus" | "locus.exe") && expanded.args.iter().any(|arg| arg == "mcp"))
    {
        bail!(
            "refusing recursive multiplexor launch: an upstream cannot be locus-mcp or locus mcp — \
             remove `locus-mcp`/`locus mcp` from that binding's `[binding.providers.upstream]` table \
             (inspect with `locus binding show <alias>`)"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use locus_core::binding::UpstreamSpec;
    use locus_core::{PinSource, SealKey, SessionMode};

    fn fixture() -> (Binding, Session) {
        let binding = Binding::parse_toml(
            "[binding]\nid='bnd_route'\nalias='route'\ntenant='example'\n\
             [[binding.providers]]\nprovider='github'\naccount='example'\n\
             credential_ref='env:ROUTE_FIXTURE'\n\
             [binding.providers.upstream]\ncommand='synthetic-worker-not-launched'\n",
        )
        .unwrap();
        let session = Session::new(
            &binding.id,
            &binding.alias,
            &binding.tenant,
            None,
            PinSource::Explicit,
            None,
            chrono::Duration::minutes(5),
            String::new(),
            &SealKey::from_bytes([7; 32]),
        );
        (binding, session)
    }

    #[test]
    fn insert_accepts_only_canonical_provider_names() {
        let mut routes = Routes::default();
        for valid in ["a", "github", "a-b_c9", &"p".repeat(64)] {
            routes
                .insert(valid)
                .unwrap_or_else(|e| panic!("{valid}: {e}"));
        }
        // Selector grammar: lowercase ASCII letter first, then letters,
        // digits, `_` and `-`; never the `__` namespace separator, dots, or
        // more than 64 bytes. Errors stay value-free by contract.
        for invalid in [
            "",
            "9github",
            "_github",
            "-x",
            "GitHub",
            "GITHUB",
            "github.com",
            "a__b",
            "g h",
            "gh/../x",
            "g\u{fc}n",
            &"p".repeat(65),
        ] {
            let e = routes.insert(invalid).unwrap_err().to_string();
            assert!(
                e.contains("--route requires a lowercase provider name"),
                "{invalid}: {e}"
            );
            assert!(
                !e.contains(invalid) || invalid.is_empty(),
                "error echoes input: {e}"
            );
        }
        // Re-inserting is idempotent.
        routes.insert("github").unwrap();
        routes.insert("github").unwrap();
    }

    #[test]
    fn allows_tool_is_allow_all_until_a_route_is_selected() {
        let mut routes = Routes::default();
        assert!(!routes.is_enabled());
        // With no --route the catalog is unfiltered, even for names that are
        // not provider tools (locus.peers.*, control calls take other paths).
        for tool in ["github.scope", "anything", "x", "locus.peers.list", ""] {
            assert!(routes.allows_tool(tool), "{tool}");
        }

        routes.insert("github").unwrap();
        routes.insert("supabase").unwrap();
        assert!(routes.is_enabled());
        for tool in [
            "github.scope",
            "github.create_pr",
            "github.a.b",
            "supabase.table.delete",
        ] {
            assert!(routes.allows_tool(tool), "{tool}");
        }
        for tool in [
            // Unrouted provider.
            "vercel.scope",
            // Prefix games: routed == exact provider name before the first dot.
            "githubx.scope",
            "github-actions.scope",
            "GITHUB.scope",
            // Every provider tool is `provider.tool`; a bare name is not.
            "github",
            "",
        ] {
            assert!(!routes.allows_tool(tool), "{tool}");
        }
    }

    #[test]
    fn routes_require_one_exclusive_binding_and_a_pinned_upstream() {
        let (mut binding, session) = fixture();
        let bindings = vec![(binding.alias.clone(), binding.clone())];
        let mut routes = Routes::default();
        assert!(routes.validate(&session, &[]).is_ok());
        routes.insert("github").unwrap();
        assert!(routes.validate(&session, &bindings).is_ok());
        let none = routes.validate(&session, &[]).unwrap_err().to_string();
        assert!(none.contains("`locus enter <alias>`"), "{none}");
        assert!(routes
            .validate(&session, &[bindings[0].clone(), bindings[0].clone()])
            .is_err());
        let mut namespaced = session.clone();
        namespaced.mode = SessionMode::Namespaced;
        namespaced.namespaces = vec!["other".into()];
        assert!(routes.validate(&namespaced, &bindings).is_err());
        binding.providers[0].upstream = None;
        let unconfigured = [("route".into(), binding)];
        let err = routes
            .validate(&session, &unconfigured)
            .unwrap_err()
            .to_string();
        assert!(err.contains("`$LOCUS_HOME/bindings/route.toml`"), "{err}");
        assert!(err.contains("`locus enter route`"), "{err}");
        routes.insert("supabase").unwrap();
        let err = routes
            .validate(&session, &bindings)
            .unwrap_err()
            .to_string();
        assert!(err.contains("`supabase`"), "{err}");
        assert!(err.contains("`locus binding show route`"), "{err}");
        let hostile = [("$(id)".to_string(), bindings[0].1.clone())];
        let err = routes.validate(&session, &hostile).unwrap_err().to_string();
        assert!(err.contains("`locus binding show <alias>`"), "{err}");
        assert!(!err.contains("$(id)"), "{err}");
    }

    #[test]
    fn recursive_commands_and_current_executable_aliases_are_refused() {
        let (mut binding, _) = fixture();
        assert!(check_upstream(&binding, "missing").is_ok());
        for (command, args, allowed) in [
            ("/trusted/locus-mcp", vec![], false),
            ("locus-mcp.exe", vec![], false),
            ("locus", vec!["mcp"], false),
            ("locus.exe", vec!["--verbose", "mcp"], false),
            ("locus", vec!["whoami"], true),
            ("synthetic-worker-not-launched", vec!["mcp"], true),
        ] {
            let mut spec = UpstreamSpec::new(command);
            spec.args = args.into_iter().map(str::to_owned).collect();
            binding.providers[0].upstream = Some(spec);
            assert_eq!(check_upstream(&binding, "github").is_ok(), allowed);
        }
        #[cfg(unix)]
        {
            let dir = tempfile::tempdir().unwrap();
            let link = dir.path().join("worker-link");
            std::os::unix::fs::symlink(std::env::current_exe().unwrap(), &link).unwrap();
            binding.providers[0].upstream = Some(UpstreamSpec::new(link.to_str().unwrap()));
            assert!(check_upstream(&binding, "github").is_err());
        }
        binding.providers[0].upstream = None;
        assert!(check_upstream(&binding, "github").is_ok());

        let mut routes = Routes::default();
        let route_err = routes.insert("UPPER").unwrap_err().to_string();
        assert!(
            route_err.contains("`locus-mcp --route github`"),
            "{route_err}"
        );
        assert!(route_err.contains("`locus binding list`"), "{route_err}");

        binding.providers[0].upstream = Some(UpstreamSpec::new("/trusted/locus-mcp"));
        let rec_err = check_upstream(&binding, "github").unwrap_err().to_string();
        assert!(
            rec_err.contains("`locus binding show <alias>`"),
            "{rec_err}"
        );
    }

    #[test]
    fn route_selectors_accept_plain_provider_names_only() {
        for ok in ["github", "a", "my-provider_2", &"a".repeat(64)] {
            Routes::default()
                .insert(ok)
                .unwrap_or_else(|e| panic!("{ok}: {e}"));
        }
        for bad in [
            "",
            "Github",
            "1github",
            "-x",
            "_x",
            "git hub",
            "github.scope",
            "github/../x",
            "a__b",
            "ünï",
            &"a".repeat(65),
        ] {
            let mut routes = Routes::default();
            assert!(routes.insert(bad).is_err(), "{bad:?} must be rejected");
            assert!(!routes.is_enabled(), "{bad:?} must not enable routing");
        }
    }

    #[test]
    fn routing_narrows_tools_to_selected_providers() {
        let mut routes = Routes::default();
        // No routes: nothing is narrowed, including un-namespaced control tools.
        assert!(!routes.is_enabled());
        assert!(routes.allows_tool("github.search"));
        assert!(routes.allows_tool("locus_whoami"));

        routes.insert("github").unwrap();
        routes.insert("github").unwrap(); // idempotent
        assert!(routes.is_enabled());
        assert!(routes.allows_tool("github.search"));
        assert!(routes.allows_tool("github.repos.list"));
        assert!(!routes.allows_tool("vercel.deploy"));
        assert!(!routes.allows_tool("githubx.search"));
        assert!(
            !routes.allows_tool("github"),
            "bare name has no provider prefix"
        );
        assert!(!routes.allows_tool(".search"));
        assert!(!routes.allows_tool("locus_whoami"));
    }
}
