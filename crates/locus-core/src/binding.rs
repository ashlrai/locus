//! Binding — the atomic unit of authority.
//!
//! principal × tenant × providers × credential_refs × policy

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Fix shared by community-adapter contract errors: rebuild the binding from
/// the installed, currently trusted envelope.
const COMMUNITY_REBIND: &str = "re-create the binding from the installed adapter with `locus binding add <alias> --from-adapter <adapter-id> --force`";

/// Least-privilege scope for a single provider account.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Scope {
    /// Supabase project ref, Vercel project id, etc.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_ref: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team_id: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only: Option<bool>,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub orgs: Vec<String>,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repos: Vec<String>,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub projects: Vec<String>,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<String>,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<String>,

    /// Catch-all for provider-specific keys without schema churn.
    #[serde(default, flatten)]
    pub extra: BTreeMap<String, toml::Value>,
}

/// Upstream MCP stdio spawn for a provider (auto-spawn when pinned).
///
/// TOML (inline, preferred):
/// ```toml
/// [[binding.providers]]
/// provider = "github"
/// account = "acme"
/// credential_ref = "phm:GH_TOKEN_ACME"
/// upstream = { command = "npx", args = ["-y", "@pkg"] }
/// ```
///
/// Built-in recipe (expands to command/args — see `locus upstream list`):
/// ```toml
/// upstream = { recipe = "github-mcp", resolve_secrets = true }
/// ```
///
/// Nested table (applies to the most recent `[[binding.providers]]` entry):
/// ```toml
/// [binding.providers.upstream]
/// command = "python3"
/// args = ["-u", "-c", "..."]
/// resolve_secrets = true
/// ```
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(deny_unknown_fields)]
pub struct UpstreamSpec {
    /// Optional built-in recipe id (e.g. `github-mcp`, `filesystem-mcp`).
    /// When set and `command` is empty, Locus fills command/args from the
    /// recipe table (`adapters/recipes.toml`). Explicit `command` / `args`
    /// override the recipe defaults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipe: Option<String>,
    /// Executable (e.g. `npx`, `python3`, path to MCP binary).
    /// Optional when `recipe` is set — filled by [`Self::expand`].
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub command: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Resolve `phm:` / `env:` credential_refs into the child env when spawning.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub resolve_secrets: bool,
    /// Require a supported OS sandbox backend for this worker.
    ///
    /// `None` adopts a recipe's default, `Some(true)` requires isolation, and
    /// `Some(false)` explicitly opts out. `LOCUS_WORKER_SANDBOX=1` still forces
    /// isolation globally. See docs/workers.md.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<bool>,
    /// Opt-in network isolation for sandboxed workers (default: network allowed).
    ///
    /// When true (or `LOCUS_WORKER_SANDBOX_NO_NETWORK=1`): bwrap `--unshare-net`,
    /// Seatbelt omits outbound allows (macOS best-effort). Only applies when
    /// sandbox is on; the Linux `path` backend fails closed if this is set.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sandbox_no_network: bool,
    /// Full publisher-signed community contract, captured in the sealed binding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub community_adapter: Option<Box<crate::marketplace::CommunityAdapterManifest>>,
}

impl UpstreamSpec {
    pub fn new(command: impl Into<String>) -> Self {
        Self {
            recipe: None,
            command: command.into(),
            args: Vec::new(),
            resolve_secrets: false,
            sandbox: None,
            sandbox_no_network: false,
            community_adapter: None,
        }
    }

    /// Spec that expands a built-in recipe at validate / spawn time.
    #[cfg(test)]
    pub fn from_recipe(recipe: impl Into<String>) -> Self {
        Self {
            recipe: Some(recipe.into()),
            command: String::new(),
            args: Vec::new(),
            resolve_secrets: false,
            sandbox: None,
            sandbox_no_network: false,
            community_adapter: None,
        }
    }

    pub fn with_args(mut self, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.args = args.into_iter().map(Into::into).collect();
        self
    }

    pub fn resolve_secrets(mut self, yes: bool) -> Self {
        self.resolve_secrets = yes;
        self
    }

    /// Explicitly enable or disable the OS sandbox.
    pub fn sandbox(mut self, yes: bool) -> Self {
        self.sandbox = Some(yes);
        self
    }

    /// True when this table declares an upstream (recipe and/or command).
    pub fn is_declared(&self) -> bool {
        !self.command.trim().is_empty()
            || self.recipe.as_ref().is_some_and(|r| !r.trim().is_empty())
    }

    /// Expand a recipe into concrete `command` / `args` when needed.
    ///
    /// - No recipe → requires non-empty `command`.
    /// - Recipe set → look up builtins; empty `command`/`args` take recipe
    ///   defaults; non-empty fields win (full override, not merge).
    /// - Pure recipe path (empty command *and* empty args): adopt
    ///   `recipe.default_resolve_secrets` when false.
    /// - Sandbox-compatible recipes adopt `recipe.default_sandbox` when omitted,
    ///   including command or args overrides.
    /// - Sandbox-incompatible recipes are unavailable unless the binding
    ///   explicitly acknowledges `sandbox = false`.
    ///
    /// Note: `resolve_secrets` still uses a bool default, while `sandbox` uses
    /// `Option<bool>` so omission remains distinguishable from explicit false.
    pub fn expand(&self) -> crate::Result<Self> {
        let recipe_name = self
            .recipe
            .as_ref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty());

        let Some(name) = recipe_name else {
            if self.command.trim().is_empty() {
                return Err(crate::LocusError::msg(
                    "provider.upstream.command must be non-empty when upstream is set (or set recipe) — \
                     set `command = \"...\"` or `recipe = \"...\"` in `[binding.providers.upstream]` (see `locus topic upstream`)",
                ));
            }
            return Ok(self.clone());
        };

        let recipe = crate::recipes::get_recipe(name)?;
        let command = if self.command.trim().is_empty() {
            recipe.command.clone()
        } else {
            self.command.clone()
        };
        let args = if self.args.is_empty() {
            recipe.args.clone()
        } else {
            self.args.clone()
        };
        if command.trim().is_empty() {
            return Err(crate::LocusError::msg(format!(
                "upstream recipe `{name}` resolved to an empty command"
            )));
        }
        // Secret resolution keeps its historical pure-recipe behavior.
        // Sandbox omission always means recipe default, independent of command
        // or argument overrides; only explicit false opts out.
        let pure_recipe = self.command.trim().is_empty() && self.args.is_empty();
        let resolve_secrets = if pure_recipe {
            self.resolve_secrets || recipe.default_resolve_secrets
        } else {
            self.resolve_secrets
        };
        let sandbox = Some(recipe.resolve_sandbox_choice(self.sandbox)?);

        Ok(Self {
            recipe: self.recipe.clone(),
            command,
            args,
            resolve_secrets,
            sandbox,
            sandbox_no_network: self.sandbox_no_network,
            community_adapter: self.community_adapter.clone(),
        })
    }

    pub fn validate(&self) -> crate::Result<()> {
        self.expand()?;
        Ok(())
    }
}

/// One provider account inside a Binding.
///
/// Unknown keys are rejected: `scope` and `upstream` are optional, so a
/// typo'd key would silently drop a scope freeze — a fail-open.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ProviderBinding {
    pub provider: String,
    pub account: String,
    /// Explicit pointer: `phm:NAME` or `env:VAR` — never the secret.
    /// `test:` is accepted only when this crate is compiled for unit tests.
    pub credential_ref: String,
    #[serde(default)]
    pub scope: Scope,
    /// Optional upstream MCP server to auto-spawn for this provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream: Option<UpstreamSpec>,
}

impl ProviderBinding {
    /// Construct a provider binding without upstream (synthetic tools only).
    pub fn new(
        provider: impl Into<String>,
        account: impl Into<String>,
        credential_ref: impl Into<String>,
    ) -> Self {
        Self {
            provider: provider.into(),
            account: account.into(),
            credential_ref: credential_ref.into(),
            scope: Scope::default(),
            upstream: None,
        }
    }

    /// Capture the full signed executable contract; scopes are still supplied by the operator.
    pub fn with_community_adapter(
        mut self,
        manifest: crate::marketplace::CommunityAdapterManifest,
    ) -> crate::error::Result<Self> {
        let mut upstream = manifest.upstream.clone().ok_or_else(|| {
            crate::error::LocusError::msg(
                "community adapter has no executable upstream, so there is nothing for Locus to run; reinstall it with `locus adapter install <adapter-id>` or pick another with `locus adapter search`",
            )
        })?;
        if upstream.community_adapter.is_some() {
            return Err(crate::error::LocusError::msg(
                "nested community adapter contracts are refused: the adapter's upstream already carries another adapter envelope; ask the publisher for a flat manifest, then reinstall with `locus adapter install <adapter-id>`",
            ));
        }
        upstream.community_adapter = Some(Box::new(manifest));
        self.upstream = Some(upstream);
        self.verified_community_adapter()?;
        Ok(self)
    }

    /// Recheck current publisher trust and executable equality before any worker effect.
    pub fn verified_community_adapter(
        &self,
    ) -> crate::error::Result<Option<&crate::marketplace::CommunityAdapterManifest>> {
        let Some(upstream) = self.upstream.as_ref() else {
            return Ok(None);
        };
        let Some(manifest) = upstream.community_adapter.as_deref() else {
            return Ok(None);
        };
        crate::marketplace::verify_community_manifest_with_keys(
            manifest,
            &crate::adapter_trust::load_merged_trust_keys_default(),
        )?;
        if crate::adapter_registry::builtin_manifest()?
            .providers
            .iter()
            .any(|provider| provider.id.eq_ignore_ascii_case(&self.provider))
        {
            return Err(crate::error::LocusError::msg(format!(
                "community adapters cannot replace a built-in provider: `{0}` is built in (see `locus adapter list`); create the binding with `locus binding add <alias> --provider {0}` instead of --from-adapter",
                self.provider
            )));
        }
        let expected = manifest.upstream.as_ref().ok_or_else(|| {
            crate::error::LocusError::msg(format!(
                "community adapter lacks signed upstream: the envelope stored in this binding has no executable; reinstall with `locus adapter install {}`, then {COMMUNITY_REBIND}",
                self.provider
            ))
        })?;
        let mut actual = upstream.clone();
        actual.community_adapter = None;
        if expected.community_adapter.is_some()
            || actual != *expected
            || self.provider != manifest.entry.id
        {
            return Err(crate::error::LocusError::msg(format!(
                "community adapter executable or provider differs from signed contract: provider `{}` no longer matches the envelope signed for `{}` (the binding file was edited, or the adapter was updated); {COMMUNITY_REBIND}",
                self.provider, manifest.entry.id
            )));
        }
        Ok(Some(manifest))
    }

    /// Only concrete scalar selectors have a qualified upstream freeze contract.
    pub fn community_frozen_values(
        &self,
    ) -> crate::error::Result<BTreeMap<String, serde_json::Value>> {
        let Some(manifest) = self.verified_community_adapter()? else {
            return Ok(BTreeMap::new());
        };
        let scope = serde_json::to_value(&self.scope)?;
        let mut values = BTreeMap::new();
        for key in &manifest.entry.frozen_selectors {
            let value = scope
                .get(key)
                .filter(|v| v.is_string() || v.is_boolean() || v.is_number())
                .ok_or_else(|| {
                    crate::error::LocusError::msg(format!(
                        "community adapter frozen selector `{key}` needs a concrete scalar binding scope: the binding does not set it, so the tool would run on an unqualified target; set it with `locus binding add <alias> --from-adapter {} --scope {key}=<value> --force` (built-in selectors such as project_ref use their own flag, see `locus binding add --help`)",
                        self.provider
                    ))
                })?;
            values.insert(key.clone(), value.clone());
        }
        Ok(values)
    }

    /// Enforce the signed surface, local policy and frozen arguments at actual dispatch.
    pub fn community_tool_args(
        &self,
        policy: &Policy,
        tool: &str,
        args: &serde_json::Value,
    ) -> crate::error::Result<serde_json::Value> {
        let Some(manifest) = self.verified_community_adapter()? else {
            return Ok(args.clone());
        };
        if !manifest.entry.tools.iter().any(|name| name == tool) {
            // Bounded: a signed surface can list hundreds of tools.
            let mut signed = manifest
                .entry
                .tools
                .iter()
                .take(8)
                .cloned()
                .collect::<Vec<_>>();
            if manifest.entry.tools.len() > signed.len() {
                signed.push("…".to_string());
            }
            return Err(crate::error::LocusError::msg(format!(
                "tool `{tool}` is outside the signed community adapter surface: adapter `{0}` signs only {1}; call one of those, or install a version that signs it with `locus adapter install {0}`",
                self.provider,
                signed.join(", ")
            )));
        }
        if self.scope.read_only == Some(true)
            && manifest
                .entry
                .destructive_tools
                .iter()
                .any(|name| name == tool)
        {
            return Err(crate::error::LocusError::msg(format!(
                "community adapter destructive tool `{tool}` denied by read_only scope: this binding pins `{0}` read-only; use a non-destructive tool, or have a human re-create the binding without --read-only (`locus binding add <alias> --from-adapter {0} --force`)",
                self.provider
            )));
        }
        if crate::policy::evaluate(policy, tool).decision != crate::policy::Decision::Allow {
            return Err(crate::error::LocusError::msg(format!(
                "community adapter tool `{tool}` requires closed policy authorization: the binding policy does not resolve it to allow, and community tools have no approval path; a human can add a `[[binding.policy.rules]]` entry with `match = \"{tool}\"` and `action = \"allow\"` to the binding file (inspect it with `locus binding show <alias>`)"
            )));
        }
        let frozen = self.community_frozen_values()?;
        fn scan(
            value: &serde_json::Value,
            frozen: &BTreeMap<String, serde_json::Value>,
            depth: usize,
        ) -> crate::error::Result<()> {
            if depth > 32 {
                return Err(crate::error::LocusError::msg(
                    "community adapter arguments exceed bounded freeze depth: they nest deeper than 32 levels, so frozen selectors cannot be checked; flatten the arguments and call the tool again",
                ));
            }
            match value {
                serde_json::Value::Object(object) => {
                    for (key, value) in object {
                        if frozen.get(key).is_some_and(|expected| expected != value) {
                            return Err(crate::error::LocusError::msg(format!(
                                "community adapter frozen selector override refused: argument `{key}` differs from the value pinned by the binding scope; omit `{key}` (Locus injects the pinned value), or have a human pin a binding for the other target with `locus switch <alias>`"
                            )));
                        }
                        scan(value, frozen, depth + 1)?;
                    }
                }
                serde_json::Value::Array(array) => {
                    for value in array {
                        scan(value, frozen, depth + 1)?;
                    }
                }
                _ => {}
            }
            Ok(())
        }
        scan(args, &frozen, 0)?;
        let mut result = args.clone();
        let object = result.as_object_mut().ok_or_else(|| {
            crate::error::LocusError::msg(
                "community adapter arguments must be an object: pass a JSON object (`{}` when the tool takes no arguments) so Locus can inject the frozen selectors",
            )
        })?;
        for (key, value) in frozen {
            object.entry(key).or_insert(value);
        }
        Ok(result)
    }

    /// True when this provider should spawn an MCP stdio worker.
    pub fn has_upstream(&self) -> bool {
        self.upstream.as_ref().is_some_and(|u| u.is_declared())
    }
}

/// One ordered structured policy rule (`[[binding.policy.rules]]`).
///
/// First matching rule wins during evaluation (see [`crate::policy::evaluate`]).
///
/// ```toml
/// [[binding.policy.rules]]
/// match = "supabase.*"
/// action = "allow"
/// [[binding.policy.rules]]
/// match = "*.delete*"
/// action = "require_approval"
/// [[binding.policy.rules]]
/// match = "vercel.deploy.prod"
/// action = "dual_control"
/// ```
///
/// Unknown keys are rejected: every field is required, so a stray key is
/// always a typo — and a silently-dropped gate is a fail-open.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PolicyRule {
    /// Tool-name glob (`*` greedy). Field name in TOML/JSON is `match`.
    #[serde(rename = "match")]
    pub match_glob: String,
    /// `allow` | `deny` | `require_approval` | `dual_control`
    pub action: String,
}

impl PolicyRule {
    pub fn new(match_glob: impl Into<String>, action: impl Into<String>) -> Self {
        Self {
            match_glob: match_glob.into(),
            action: action.into(),
        }
    }
}

/// Session / tool-call policy for a Binding.
///
/// Unknown keys are rejected: every field is optional, so a typo'd gate key
/// (`require_approvals`, `dual_controll`) would otherwise deserialize to an
/// empty list and silently disable the gate — a fail-open. Rejecting the
/// file keeps policy edits honest.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    #[serde(default = "default_allow")]
    pub default: String, // "allow" | "deny"

    /// Ordered structured rules. First match wins before legacy globs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<PolicyRule>,

    /// Legacy: tool globs that require a human grant before execution.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub require_approval: Vec<String>,

    /// Legacy: tool globs that need two distinct principal grants before approval.
    ///
    /// Matching tools also go through the require_approval gate even if they
    /// are not listed in `require_approval`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dual_control: Vec<String>,

    /// When true, every tool matched by `require_approval` (legacy globs or
    /// structured `require_approval` rules) needs dual-control (two distinct
    /// principals). Combined with explicit `dual_control` globs/rules.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dual_control_all_approvals: bool,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_ttl: Option<String>,

    /// Default pin TTL when no `--ttl` is passed (e.g. "2h"); always capped by `max_ttl`.
    ///
    /// Deliberately excluded from `binding_fingerprint` so tuning it never
    /// freezes a live session for drift.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_ttl: Option<String>,

    /// Opt-in upper bound on a pin's total lifetime, measured from the human
    /// pin (`pinned_at`), that `locus renew` may extend to (e.g. "24h", "3d").
    /// Unset (the default) disables self-renew: every pin then ends at its
    /// TTL and needs a human `locus enter`.
    ///
    /// Excluded from `binding_fingerprint` like `default_ttl`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_session_lifetime: Option<String>,

    #[serde(default = "default_parallel")]
    pub parallel_sessions: u32,
}

fn default_allow() -> String {
    "allow".into()
}
fn default_parallel() -> u32 {
    4
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            default: default_allow(),
            rules: Vec::new(),
            require_approval: Vec::new(),
            dual_control: Vec::new(),
            dual_control_all_approvals: false,
            max_ttl: Some("8h".into()),
            default_ttl: None,
            max_session_lifetime: None,
            parallel_sessions: default_parallel(),
        }
    }
}

impl Policy {
    /// `Some("allow" | "deny")` when `default` is a recognized keyword —
    /// compared trimmed and case-insensitively, like rule actions.
    ///
    /// `None` means the value is malformed; callers must fail closed rather
    /// than guess at intent (a typo such as `default = "denny"` must never
    /// silently allow).
    pub fn normalized_default(&self) -> Option<&'static str> {
        match self.default.trim().to_ascii_lowercase().as_str() {
            "allow" => Some("allow"),
            "deny" => Some("deny"),
            _ => None,
        }
    }

    /// Whether this tool needs two distinct principal grants.
    ///
    /// True when:
    /// - a structured rule with `action = "dual_control"` matches, or
    /// - a legacy `dual_control` glob matches, or
    /// - `dual_control_all_approvals` and the tool is gated by
    ///   `require_approval` (legacy glob or structured rule).
    pub fn requires_dual_control(&self, tool: &str) -> bool {
        use crate::policy::glob_match;

        // Structured dual_control rules (any match — dual is additive even if
        // a higher-priority rule already decided require_approval).
        for rule in &self.rules {
            if rule.action.eq_ignore_ascii_case("dual_control")
                && glob_match(&rule.match_glob, tool)
            {
                return true;
            }
        }

        if self.dual_control_all_approvals {
            for pat in &self.require_approval {
                if glob_match(pat, tool) {
                    return true;
                }
            }
            for rule in &self.rules {
                if rule.action.eq_ignore_ascii_case("require_approval")
                    && glob_match(&rule.match_glob, tool)
                {
                    return true;
                }
            }
        }
        for pat in &self.dual_control {
            if glob_match(pat, tool) {
                return true;
            }
        }
        false
    }
}

/// Human-editable binding body (inside `[binding]` or file root).
///
/// Unknown keys are rejected: `policy` and `providers` are optional, so a
/// typo'd `[binding.policyy]` section would silently default policy to
/// allow-all — a fail-open.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct BindingBody {
    pub id: String,
    pub alias: String,
    pub tenant: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub principal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub policy: Policy,
    #[serde(default)]
    pub providers: Vec<ProviderBinding>,
}

/// Resolved binding used at runtime.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Binding {
    pub id: String,
    pub alias: String,
    pub tenant: String,
    pub principal: Option<String>,
    pub description: Option<String>,
    pub policy: Policy,
    pub providers: Vec<ProviderBinding>,
}

impl Binding {
    pub fn from_body(b: BindingBody) -> Self {
        Self {
            id: b.id,
            alias: b.alias,
            tenant: b.tenant,
            principal: b.principal,
            description: b.description,
            policy: b.policy,
            providers: b.providers,
        }
    }

    pub fn parse_toml(s: &str) -> crate::Result<Self> {
        // Prefer structured [binding] form
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wrapped {
            binding: BindingBody,
        }
        if let Ok(w) = toml::from_str::<Wrapped>(s) {
            return Ok(Self::from_body(w.binding));
        }

        // Flat form: top-level fields
        let body: BindingBody = toml::from_str(s)?;
        Ok(Self::from_body(body))
    }

    pub fn to_toml(&self) -> crate::Result<String> {
        #[derive(Serialize)]
        struct Wrapped<'a> {
            binding: &'a BindingBody,
        }
        let body = BindingBody {
            id: self.id.clone(),
            alias: self.alias.clone(),
            tenant: self.tenant.clone(),
            principal: self.principal.clone(),
            description: self.description.clone(),
            policy: self.policy.clone(),
            providers: self.providers.clone(),
        };
        Ok(toml::to_string_pretty(&Wrapped { binding: &body })?)
    }

    pub fn provider(&self, name: &str) -> Option<&ProviderBinding> {
        self.providers
            .iter()
            .find(|p| p.provider.eq_ignore_ascii_case(name))
    }

    pub fn provider_names(&self) -> Vec<&str> {
        self.providers.iter().map(|p| p.provider.as_str()).collect()
    }

    /// The policy fields checked by [`Binding::validate`]. Their errors echo
    /// only policy values (never credential refs), so a loaded binding can
    /// report them verbatim.
    pub fn validate_policy(&self) -> crate::Result<()> {
        // Fail closed at save/load, not at tool-call time: an unrecognized
        // policy.default must never read as allow.
        if self.policy.normalized_default().is_none() {
            return Err(crate::LocusError::msg(format!(
                "invalid policy.default '{}': use \"allow\" or \"deny\"",
                self.policy.default
            )));
        }
        if let Some(ref v) = self.policy.default_ttl {
            // Fail closed at save/load, not at pin: a bad default_ttl must never
            // silently fall back to max_ttl.
            let bad = || {
                crate::LocusError::msg(format!(
                    "invalid policy.default_ttl '{v}': use 30m / 2h / 1d (min 1m)"
                ))
            };
            if v.trim().is_empty() {
                return Err(bad());
            }
            let parsed = crate::session::parse_ttl(v).map_err(|_| bad())?;
            if parsed < chrono::Duration::minutes(1) {
                return Err(bad());
            }
        }
        if let Some(ref v) = self.policy.max_ttl {
            // Parsed at every pin; refuse at save/load so a typo names the
            // field instead of surfacing as a bare "invalid ttl" at `enter`.
            crate::session::parse_ttl(v).map_err(|_| {
                crate::LocusError::msg(format!("invalid policy.max_ttl '{v}': use 30m / 8h / 1d"))
            })?;
        }
        if let Some(ref v) = self.policy.max_session_lifetime {
            let bad = || {
                crate::LocusError::msg(format!(
                    "invalid policy.max_session_lifetime '{v}': use 12h / 1d / 7d (min 1m, max 30d)"
                ))
            };
            if v.trim().is_empty() {
                return Err(bad());
            }
            let parsed = crate::session::parse_ttl(v).map_err(|_| bad())?;
            if parsed < chrono::Duration::minutes(1) || parsed > chrono::Duration::days(30) {
                return Err(bad());
            }
        }
        Ok(())
    }

    pub fn validate(&self) -> crate::Result<()> {
        if self.id.is_empty() || self.alias.is_empty() || self.tenant.is_empty() {
            return Err(crate::LocusError::msg(
                "binding id, alias, and tenant are required: set `id`, `alias`, and `tenant` under `[binding]`, \
                 or create a valid file with `locus binding add <alias>`",
            ));
        }
        validate_name_component("alias", &self.alias)?;
        // id is also used in paths / seals — keep to the same charset
        validate_name_component("id", &self.id)?;
        if let Some(ref p) = self.principal {
            validate_name_component("principal", p)?;
        }
        self.validate_policy()?;
        if self.providers.is_empty() {
            return Err(crate::LocusError::msg(
                "binding must declare at least one provider: add a `[[binding.providers]]` table \
                 or run `locus binding add <alias>`",
            ));
        }
        for p in &self.providers {
            if p.provider.is_empty() || p.account.is_empty() || p.credential_ref.is_empty() {
                return Err(crate::LocusError::msg(
                    "each provider needs provider, account, and credential_ref: set all three under \
                     `[[binding.providers]]` (e.g. `credential_ref = \"env:GITHUB_TOKEN\"`) or run `locus binding add <alias>`",
                ));
            }
            crate::credential::CredentialRef::validate(&p.credential_ref)?;
            if let Some(up) = &p.upstream {
                up.validate()?;
            }
        }
        Ok(())
    }
}

/// Safe name for path components and identity labels: ASCII alnum + `-` `_`.
/// Rejects empty, path separators, `..`, and other punctuation (prompt / path injection).
pub fn validate_name_component(field: &str, value: &str) -> crate::Result<()> {
    const NAME_FIX: &str = "pick a plain name like `acme-prod` (letters, digits, '-', '_')";
    if value.is_empty() {
        return Err(crate::LocusError::msg(format!(
            "invalid {field}: must not be empty — {NAME_FIX}"
        )));
    }
    if value.contains('/') || value.contains('\\') || value.contains("..") || value.contains('\0') {
        return Err(crate::LocusError::msg(format!(
            "invalid {field} '{value}': path separators and '..' are not allowed — {NAME_FIX}"
        )));
    }
    if !value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(crate::LocusError::msg(format!(
            "invalid {field} '{value}': spaces and punctuation are not allowed — {NAME_FIX}"
        )));
    }
    if value.len() > 128 {
        return Err(crate::LocusError::msg(format!(
            "invalid {field}: exceeds maximum length (128) — {NAME_FIX}"
        )));
    }
    Ok(())
}

/// Summary for list/status (never includes secrets).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BindingSummary {
    pub id: String,
    pub alias: String,
    pub tenant: String,
    pub providers: Vec<String>,
    pub description: Option<String>,
}

impl From<&Binding> for BindingSummary {
    fn from(b: &Binding) -> Self {
        Self {
            id: b.id.clone(),
            alias: b.alias.clone(),
            tenant: b.tenant.clone(),
            providers: b.providers.iter().map(|p| p.provider.clone()).collect(),
            description: b.description.clone(),
        }
    }
}

/// Levenshtein distance over chars (small alias strings only).
pub fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut cur = vec![i + 1; b.len() + 1];
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            cur[j + 1] = (prev[j] + cost).min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        prev = cur;
    }
    prev[b.len()]
}

/// Closest known alias to a typo, if plausibly close: at most one edit per
/// three characters (minimum one, maximum three), so `persnal` suggests
/// `personal` but `nope` does not suggest `acme`. A wrong suggestion names
/// another tenant, so this errs toward none.
pub fn nearest_alias<'a>(missing: &str, aliases: &'a [String]) -> Option<&'a str> {
    let needle = missing.to_lowercase();
    aliases
        .iter()
        .map(|c| (edit_distance(&needle, &c.to_lowercase()), c))
        .filter(|(d, c)| {
            let longest = c.chars().count().max(needle.chars().count());
            *d <= (longest / 3).clamp(1, 3)
        })
        .min_by_key(|(d, _)| *d)
        .map(|(_, c)| c.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
[binding]
id = "bnd_acme"
alias = "acme"
tenant = "acme-corp"
description = "Acme client"

[binding.policy]
default = "allow"
max_ttl = "8h"

[[binding.providers]]
provider = "supabase"
account = "acme-prod"
credential_ref = "phm:SUPABASE_ACME"
scope = { project_ref = "abcdefghij", read_only = true }

[[binding.providers]]
provider = "github"
account = "acme-corp"
credential_ref = "phm:GH_TOKEN_ACME"
scope = { orgs = ["acme-corp"] }
"#;

    #[test]
    fn validate_rejects_bad_default_ttl() {
        for bad in ["nonsense", "0m", "-1h", " "] {
            let mut b = Binding::parse_toml(SAMPLE).unwrap();
            b.policy.default_ttl = Some(bad.into());
            let err = b.validate().unwrap_err().to_string();
            assert!(err.contains("policy.default_ttl"), "{bad}: {err}");
        }
        let mut b = Binding::parse_toml(SAMPLE).unwrap();
        b.policy.default_ttl = Some("30m".into());
        b.validate().unwrap();
    }

    #[test]
    fn validate_names_an_unparseable_max_ttl() {
        for bad in ["8x", "1.5h", "soon"] {
            let mut b = Binding::parse_toml(SAMPLE).unwrap();
            b.policy.max_ttl = Some(bad.into());
            let err = b.validate().unwrap_err().to_string();
            assert_eq!(
                err,
                format!("invalid policy.max_ttl '{bad}': use 30m / 8h / 1d"),
                "{bad}"
            );
        }
        // Everything `parse_ttl` accepted before still validates.
        for ok in ["8h", "90m", "1d", "12", ""] {
            let mut b = Binding::parse_toml(SAMPLE).unwrap();
            b.policy.max_ttl = Some(ok.into());
            b.validate().unwrap();
        }
    }

    #[test]
    fn validate_rejects_unrecognized_policy_default() {
        // Fail closed at load: a typo'd default must never read as allow.
        for bad in ["denny", "", "permit", "deny-all"] {
            let mut b = Binding::parse_toml(SAMPLE).unwrap();
            b.policy.default = bad.into();
            let err = b.validate().unwrap_err().to_string();
            assert!(err.contains("policy.default"), "{bad}: {err}");
        }
        // Same normalization the evaluator applies: case/space-insensitive.
        for ok in ["allow", "deny", "Allow", " deny "] {
            let mut b = Binding::parse_toml(SAMPLE).unwrap();
            b.policy.default = ok.into();
            b.validate().unwrap();
        }
    }

    #[test]
    fn default_ttl_roundtrips_toml_and_absent_field_stays_absent() {
        let b = Binding::parse_toml(SAMPLE).unwrap();
        assert!(b.policy.default_ttl.is_none());
        let out = b.to_toml().unwrap();
        assert!(
            !out.contains("default_ttl"),
            "absent field must not serialize"
        );

        let mut b2 = b.clone();
        b2.policy.default_ttl = Some("2h".into());
        let out2 = b2.to_toml().unwrap();
        assert!(out2.contains("default_ttl = \"2h\""), "{out2}");
        let back = Binding::parse_toml(&out2).unwrap();
        assert_eq!(back.policy.default_ttl.as_deref(), Some("2h"));
    }

    #[test]
    fn default_ttl_edit_never_changes_binding_fingerprint() {
        let b = Binding::parse_toml(SAMPLE).unwrap();
        let before = crate::session::binding_fingerprint(&b);
        let mut edited = b.clone();
        edited.policy.default_ttl = Some("30m".into());
        assert_eq!(
            before,
            crate::session::binding_fingerprint(&edited),
            "default_ttl must never trip drift-freeze"
        );
    }

    #[test]
    fn parse_sample_binding() {
        let b = Binding::parse_toml(SAMPLE).unwrap();
        assert_eq!(b.alias, "acme");
        assert_eq!(b.tenant, "acme-corp");
        assert_eq!(b.providers.len(), 2);
        assert_eq!(
            b.provider("supabase").unwrap().scope.project_ref.as_deref(),
            Some("abcdefghij")
        );
        b.validate().unwrap();
    }

    #[test]
    fn roundtrip_toml() {
        let b = Binding::parse_toml(SAMPLE).unwrap();
        let s = b.to_toml().unwrap();
        let b2 = Binding::parse_toml(&s).unwrap();
        assert_eq!(b, b2);
    }

    const SAMPLE_WITH_UPSTREAM: &str = r#"
[binding]
id = "bnd_acme"
alias = "acme"
tenant = "acme-corp"

[[binding.providers]]
provider = "github"
account = "acme"
credential_ref = "phm:GH_TOKEN_ACME"
scope = { orgs = ["acme-corp"] }
upstream = { command = "npx", args = ["-y", "@github/mcp"], resolve_secrets = true }

[[binding.providers]]
provider = "supabase"
account = "acme-prod"
credential_ref = "phm:SUPABASE_ACME"
scope = { project_ref = "abcdefghij", read_only = true }
"#;

    #[test]
    fn parse_upstream_inline() {
        let b = Binding::parse_toml(SAMPLE_WITH_UPSTREAM).unwrap();
        b.validate().unwrap();
        let gh = b.provider("github").unwrap();
        assert!(gh.has_upstream());
        let up = gh.upstream.as_ref().unwrap();
        assert_eq!(up.command, "npx");
        assert_eq!(up.args, vec!["-y", "@github/mcp"]);
        assert!(up.resolve_secrets);
        assert!(!b.provider("supabase").unwrap().has_upstream());
    }

    #[test]
    fn parse_upstream_recipe_only() {
        let toml = r#"
[binding]
id = "bnd_x"
alias = "x"
tenant = "t"

[[binding.providers]]
provider = "github"
account = "a"
credential_ref = "phm:GH"
upstream = { recipe = "github-mcp" }
"#;
        let b = Binding::parse_toml(toml).unwrap();
        b.validate().unwrap();
        let up = b.provider("github").unwrap().upstream.as_ref().unwrap();
        assert_eq!(up.recipe.as_deref(), Some("github-mcp"));
        assert!(up.command.is_empty(), "raw parse keeps command empty");
        let expanded = up.expand().unwrap();
        assert_eq!(expanded.command, "npx");
        assert!(expanded.args.iter().any(|a| a.contains("server-github")));
        assert!(expanded.resolve_secrets, "recipe default_resolve_secrets");
        assert_eq!(expanded.sandbox, Some(true));
        assert!(b.provider("github").unwrap().has_upstream());
    }

    #[test]
    fn expand_pure_recipe_adopts_default_sandbox() {
        // Real provider recipe: default_sandbox = true → pure expand enables it.
        let up = UpstreamSpec::from_recipe("github-mcp");
        assert_eq!(up.sandbox, None, "raw from_recipe leaves sandbox omitted");
        let expanded = up.expand().unwrap();
        assert_eq!(expanded.sandbox, Some(true));
        assert!(expanded.resolve_secrets);

        // Explicit sandbox = true still true after expand.
        let forced = UpstreamSpec::from_recipe("github-mcp").sandbox(true);
        assert_eq!(forced.expand().unwrap().sandbox, Some(true));

        // Explicit false is distinguishable from omission and remains an opt-out.
        let opted_out = UpstreamSpec::from_recipe("github-mcp").sandbox(false);
        assert_eq!(opted_out.expand().unwrap().sandbox, Some(false));

        // Demo recipe stays sandbox-off unless the binding forces it.
        let demo = UpstreamSpec::from_recipe("everything-mcp");
        assert_eq!(demo.expand().unwrap().sandbox, Some(false));
        let demo_on = UpstreamSpec::from_recipe("everything-mcp").sandbox(true);
        assert_eq!(demo_on.expand().unwrap().sandbox, Some(true));
    }

    #[test]
    fn recipe_command_only_override_inherits_default_sandbox() {
        let command_only = UpstreamSpec {
            recipe: Some("github-mcp".into()),
            command: "custom-mcp".into(),
            args: Vec::new(),
            resolve_secrets: false,
            sandbox: None,
            sandbox_no_network: false,
            community_adapter: None,
        };
        let expanded = command_only.expand().unwrap();
        assert_eq!(expanded.command, "custom-mcp");
        assert_eq!(expanded.sandbox, Some(true));
        assert!(
            !expanded.resolve_secrets,
            "explicit command keeps resolve_secrets as written"
        );

        let opted_out = UpstreamSpec {
            sandbox: Some(false),
            ..command_only
        };
        assert_eq!(opted_out.expand().unwrap().sandbox, Some(false));
    }

    #[test]
    fn recipe_args_only_override_inherits_default_sandbox() {
        let args_only = UpstreamSpec {
            recipe: Some("github-mcp".into()),
            command: String::new(),
            args: vec!["--custom-arg".into()],
            resolve_secrets: false,
            sandbox: None,
            sandbox_no_network: false,
            community_adapter: None,
        };
        let expanded = args_only.expand().unwrap();
        assert_eq!(expanded.command, "npx");
        assert_eq!(expanded.args, vec!["--custom-arg"]);
        assert_eq!(expanded.sandbox, Some(true));
    }

    #[test]
    fn recipe_toml_distinguishes_omitted_and_explicit_false_sandbox() {
        let omitted: UpstreamSpec = toml::from_str("recipe = \"github-mcp\"").unwrap();
        let opted_out: UpstreamSpec =
            toml::from_str("recipe = \"github-mcp\"\nsandbox = false").unwrap();
        assert_eq!(omitted.sandbox, None);
        assert_eq!(omitted.expand().unwrap().sandbox, Some(true));
        assert_eq!(opted_out.sandbox, Some(false));
        assert_eq!(opted_out.expand().unwrap().sandbox, Some(false));
        let serialized = toml::to_string(&opted_out).unwrap();
        assert!(serialized.contains("sandbox = false"));
    }

    #[test]
    fn incompatible_recipe_requires_explicit_unsandboxed_acknowledgement() {
        for id in ["github-official", "vercel-mcp"] {
            let omitted = UpstreamSpec::from_recipe(id);
            let err = omitted.expand().unwrap_err().to_string();
            assert!(err.contains("unavailable by default"), "{id}: {err}");
            assert!(err.contains("sandbox = false"), "{id}: {err}");

            let falsely_sandboxed = UpstreamSpec::from_recipe(id).sandbox(true);
            let err = falsely_sandboxed.expand().unwrap_err().to_string();
            assert!(err.contains("not compatible"), "{id}: {err}");

            let acknowledged = UpstreamSpec::from_recipe(id).sandbox(false);
            let expanded = acknowledged.expand().unwrap();
            assert_eq!(expanded.sandbox, Some(false));

            let command_override = UpstreamSpec {
                recipe: Some(id.into()),
                command: "custom-wrapper".into(),
                args: Vec::new(),
                resolve_secrets: false,
                sandbox: None,
                sandbox_no_network: false,
                community_adapter: None,
            };
            assert!(command_override.expand().is_err());
            assert_eq!(
                UpstreamSpec {
                    sandbox: Some(false),
                    ..command_override
                }
                .expand()
                .unwrap()
                .sandbox,
                Some(false)
            );
        }
    }

    #[test]
    fn recipe_args_override() {
        let up = UpstreamSpec::from_recipe("filesystem-mcp").with_args([
            "-y",
            "@modelcontextprotocol/server-filesystem",
            "/tmp/locus-demo",
        ]);
        let expanded = up.expand().unwrap();
        assert_eq!(expanded.command, "npx");
        assert_eq!(
            expanded.args,
            vec![
                "-y",
                "@modelcontextprotocol/server-filesystem",
                "/tmp/locus-demo"
            ]
        );
    }

    #[test]
    fn unknown_recipe_fails_validate() {
        let toml = r#"
[binding]
id = "bnd_x"
alias = "x"
tenant = "t"

[[binding.providers]]
provider = "github"
account = "a"
credential_ref = "env:X"
upstream = { recipe = "not-a-real-recipe" }
"#;
        let b = Binding::parse_toml(toml).unwrap();
        let err = b.validate().unwrap_err().to_string();
        assert!(err.contains("unknown") || err.contains("recipe"), "{err}");
    }

    #[test]
    fn parse_upstream_nested_table() {
        let toml = r#"
[binding]
id = "bnd_x"
alias = "x"
tenant = "t"

[[binding.providers]]
provider = "github"
account = "a"
credential_ref = "env:X"
scope = { orgs = ["o"] }

[binding.providers.upstream]
command = "python3"
args = ["-u", "-c", "print(1)"]
resolve_secrets = false
"#;
        let b = Binding::parse_toml(toml).unwrap();
        b.validate().unwrap();
        let up = b.provider("github").unwrap().upstream.as_ref().unwrap();
        assert_eq!(up.command, "python3");
        assert_eq!(up.args.len(), 3);
        assert!(!up.resolve_secrets);
    }

    #[test]
    fn upstream_empty_command_fails_validate() {
        let toml = r#"
[binding]
id = "bnd_x"
alias = "x"
tenant = "t"

[[binding.providers]]
provider = "github"
account = "a"
credential_ref = "env:X"
upstream = { command = "" }
"#;
        let b = Binding::parse_toml(toml).unwrap();
        assert!(b.validate().is_err());
    }

    #[test]
    fn roundtrip_preserves_upstream() {
        let b = Binding::parse_toml(SAMPLE_WITH_UPSTREAM).unwrap();
        let s = b.to_toml().unwrap();
        let b2 = Binding::parse_toml(&s).unwrap();
        assert_eq!(b, b2);
        assert!(b2.provider("github").unwrap().has_upstream());
    }

    #[test]
    fn validate_rejects_empty_providers() {
        let raw = r#"
[binding]
id = "bnd_empty"
alias = "empty"
tenant = "t"
providers = []
"#;
        let b = Binding::parse_toml(raw).unwrap();
        let err = b.validate().unwrap_err().to_string();
        assert!(err.contains("at least one provider"), "unexpected: {err}");
    }

    #[test]
    fn validate_rejects_bad_alias() {
        for alias in ["has space", "bad!", "slash/x", "dot.x", ""] {
            let body = BindingBody {
                id: "bnd_x".into(),
                alias: alias.into(),
                tenant: "t".into(),
                principal: None,
                description: None,
                policy: Policy::default(),
                providers: vec![ProviderBinding {
                    provider: "github".into(),
                    account: "a".into(),
                    credential_ref: "phm:X".into(),
                    scope: Scope::default(),
                    upstream: None,
                }],
            };
            let b = Binding::from_body(body);
            let err = b.validate().unwrap_err().to_string();
            if alias.is_empty() {
                assert!(
                    err.contains("required") || err.contains("alias"),
                    "empty alias: {err}"
                );
            } else {
                assert!(
                    err.contains("invalid alias") || err.contains(alias),
                    "alias={alias:?}: {err}"
                );
            }
        }
    }

    #[test]
    fn parse_toml_malformed_is_error() {
        let err = Binding::parse_toml("not = [valid").unwrap_err();
        let msg = err.to_string();
        assert!(!msg.is_empty());
    }

    #[test]
    fn validate_rejects_incomplete_provider() {
        let raw = r#"
[binding]
id = "bnd_bad"
alias = "badprov"
tenant = "t"

[[binding.providers]]
provider = "github"
account = ""
credential_ref = "phm:X"
"#;
        let b = Binding::parse_toml(raw).unwrap();
        let err = b.validate().unwrap_err().to_string();
        assert!(
            err.contains("provider") || err.contains("account") || err.contains("credential_ref"),
            "unexpected: {err}"
        );
    }

    #[test]
    fn upstream_rejects_literal_environment_and_unknown_credential_fields() {
        // FAKE fixture constructed at runtime; never an actual credential.
        let fake = ["FAKE", "credential", "fixture"].join("_");
        for field in ["env", "headers", "credentials"] {
            let raw = format!("command = 'fake-mcp'\n[{field}]\nTOKEN = '{fake}'\n");
            assert!(toml::from_str::<UpstreamSpec>(&raw).is_err());
        }
        let spec: UpstreamSpec =
            toml::from_str("command = 'fake-mcp'\nresolve_secrets = true").unwrap();
        assert!(spec.resolve_secrets);
    }

    #[test]
    fn validate_rejects_raw_and_unsupported_credential_refs() {
        let mut b = Binding::parse_toml(SAMPLE).unwrap();
        for raw in [
            "ghp_raw_token_canary",
            "sk-live-raw-token-canary",
            "oauth:provider:token",
        ] {
            b.providers[0].credential_ref = raw.into();
            let err = b.validate().unwrap_err().to_string();
            assert!(!err.contains(raw), "validation error leaked candidate ref");
        }
        for raw in ["phm:", "env:BAD-NAME"] {
            b.providers[0].credential_ref = raw.into();
            assert!(b.validate().is_err());
        }
    }

    #[test]
    fn validate_rejects_bad_principal_and_alias() {
        let mut b = Binding::parse_toml(SAMPLE).unwrap();
        b.principal = Some("../evil".into());
        assert!(b.validate().is_err());
        b.principal = Some("mason".into());
        b.validate().unwrap();
        b.alias = "../escape".into();
        assert!(b.validate().is_err());
        b.alias = "acme".into();
        b.principal = Some("user name".into());
        assert!(b.validate().is_err());
    }

    #[test]
    fn validate_name_component_charset() {
        assert!(validate_name_component("alias", "acme").is_ok());
        assert!(validate_name_component("principal", "mason_1").is_ok());
        assert!(validate_name_component("alias", "../x").is_err());
        assert!(validate_name_component("alias", "a/b").is_err());
        assert!(validate_name_component("principal", "").is_err());
        // The charset rule is stated once, with an example name to use.
        let err = validate_name_component("alias", "bad alias!")
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "invalid alias 'bad alias!': spaces and punctuation are not allowed — \
             pick a plain name like `acme-prod` (letters, digits, '-', '_')"
        );
    }

    #[test]
    fn edit_distance_and_nearest_alias() {
        assert_eq!(edit_distance("personal", "personal"), 0);
        assert_eq!(edit_distance("personol", "personal"), 1);
        assert_eq!(edit_distance("", "abc"), 3);

        let aliases = vec![
            "personal".to_string(),
            "ashlrai".to_string(),
            "cash-margin-partners".to_string(),
        ];
        assert_eq!(nearest_alias("personol", &aliases), Some("personal"));
        assert_eq!(nearest_alias("ashlari", &aliases), Some("ashlrai"));
        // Case-insensitive.
        assert_eq!(nearest_alias("Personal", &aliases), Some("personal"));
        // A completely different word gets no suggestion.
        assert_eq!(nearest_alias("zzzzzzzzzz", &aliases), None);
        // Every letter different in a short word is not a typo.
        let short = vec!["acme".to_string(), "personal".to_string()];
        assert_eq!(nearest_alias("nope", &short), None);
        assert_eq!(nearest_alias("acmee", &short), Some("acme"));
    }

    #[test]
    fn binding_validation_errors_are_actionable() {
        let missing_core = Binding::from_body(BindingBody {
            id: "".into(),
            alias: "acme".into(),
            tenant: "acme".into(),
            principal: None,
            description: None,
            policy: Policy::default(),
            providers: vec![],
        });
        let err = missing_core.validate().unwrap_err().to_string();
        assert!(err.contains("`locus binding add <alias>`"), "{err}");

        let no_providers = Binding::from_body(BindingBody {
            id: "bnd_1".into(),
            alias: "acme".into(),
            tenant: "acme".into(),
            principal: None,
            description: None,
            policy: Policy::default(),
            providers: vec![],
        });
        let err = no_providers.validate().unwrap_err().to_string();
        assert!(err.contains("[[binding.providers]]"), "{err}");
        assert!(err.contains("`locus binding add <alias>`"), "{err}");

        let bad_upstream = UpstreamSpec {
            recipe: None,
            command: "   ".into(),
            args: vec![],
            resolve_secrets: false,
            sandbox: None,
            sandbox_no_network: false,
            community_adapter: None,
        };
        let err = bad_upstream.validate().unwrap_err().to_string();
        assert!(err.contains("`locus topic upstream`"), "{err}");

        let err = validate_name_component("alias", "bad/name")
            .unwrap_err()
            .to_string();
        assert!(err.contains("`acme-prod`"), "{err}");
    }
}
