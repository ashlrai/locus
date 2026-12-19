//! Per-tenant model-API spend isolation — one implementation for both
//! providers. Anthropic and OpenAI expose the same five synthetic phase-1
//! tools over the same freeze semantics; they differ only in the provider
//! name and the spelling of the scope partition (`scope.project_ref` freezes
//! the Anthropic *workspace* id and the OpenAI *project* id).

use super::{freeze_string_arg, AdapterTool, ProviderAdapter, ToolCallResult};
use crate::binding::{Binding, ProviderBinding};
use crate::error::Result;
use serde_json::{json, Value};

/// The provider-specific constants a model-API adapter needs.
struct ModelApiSpec {
    /// Provider slug used in tool names, the `provider` field and messages.
    name: &'static str,
    /// Display name used in tool descriptions.
    display: &'static str,
    /// What `scope.project_ref` freezes, in lowercase prose (workspace /
    /// project).
    partition_label: &'static str,
    /// Canonical arg and response key for the partition (workspace_id /
    /// project_id).
    partition_key: &'static str,
    /// Bare-word alias frozen alongside the canonical key ("project_ref" is
    /// always an alias too).
    partition_alias: &'static str,
    /// Admin credential env var named in the phase-2 note.
    admin_key_env: &'static str,
}

const ANTHROPIC: ModelApiSpec = ModelApiSpec {
    name: "anthropic",
    display: "Anthropic",
    partition_label: "workspace",
    partition_key: "workspace_id",
    partition_alias: "workspace",
    admin_key_env: "ANTHROPIC_ADMIN_KEY",
};

const OPENAI: ModelApiSpec = ModelApiSpec {
    name: "openai",
    display: "OpenAI",
    partition_label: "project",
    partition_key: "project_id",
    partition_alias: "project",
    admin_key_env: "OPENAI_ADMIN_KEY",
};

impl ModelApiSpec {
    fn tools(&self, provider: &ProviderBinding, binding: &Binding) -> Vec<AdapterTool> {
        let name = self.name;
        let display = self.display;
        let label = self.partition_label;
        let key = self.partition_key;
        let org = provider
            .scope
            .account_id
            .as_deref()
            .unwrap_or(provider.account.as_str());
        let partition = provider.scope.project_ref.as_deref().unwrap_or("<unset>");
        let selector_props = json!({
            "org_id": {
                "type": "string",
                "description": format!("{display} organization id. Ignored if binding freezes it; mismatch is denied.")
            },
            key: {
                "type": "string",
                "description": format!("{display} {label} id. Ignored if binding freezes it; mismatch is denied.")
            }
        });
        vec![
            AdapterTool {
                name: format!("{name}.scope"),
                description: format!(
                    "Frozen {display} scope for tenant `{}`: org={org}, {label}={partition}. org_id and {key} are frozen.",
                    binding.tenant
                ),
                input_schema: json!({
                    "type": "object",
                    "properties": selector_props,
                    "additionalProperties": false
                }),
                provider: name.into(),
                destructive: false,
            },
            AdapterTool {
                name: format!("{name}.whoami"),
                description: format!(
                    "Show which {display} identity this pin uses: org={org}, {label}={partition}. Does not call the {display} API."
                ),
                input_schema: json!({"type":"object","properties":{},"additionalProperties":false}),
                provider: name.into(),
                destructive: false,
            },
            AdapterTool {
                name: format!("{name}.usage"),
                description: format!(
                    "SYNTHETIC read-only usage/spend stub for org={org}, {label}={partition}. Reports the frozen spend boundary; does not call the Admin API in phase 1."
                ),
                input_schema: json!({
                    "type": "object",
                    "properties": selector_props,
                    "additionalProperties": false
                }),
                provider: name.into(),
                destructive: false,
            },
            AdapterTool {
                name: format!("{name}.keys.list"),
                description: format!(
                    "SYNTHETIC read-only API-key listing stub for org={org}, {label}={partition}. Returns no key material ever; does not call the Admin API in phase 1."
                ),
                input_schema: json!({
                    "type": "object",
                    "properties": selector_props,
                    "additionalProperties": false
                }),
                provider: name.into(),
                destructive: false,
            },
            AdapterTool {
                name: format!("{name}.keys.create"),
                description: format!(
                    "SYNTHETIC destructive API-key create stub — policy-gated. Frozen org={org}, {label}={partition}. Does not create keys in phase 1."
                ),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "confirm": { "type": "boolean" },
                        "name": { "type": "string", "description": "Key label (synthetic)." },
                        "org_id": {
                            "type": "string",
                            "description": "Ignored if binding freezes org_id; mismatch is denied."
                        },
                        key: {
                            "type": "string",
                            "description": format!("Ignored if binding freezes {key}; mismatch is denied.")
                        }
                    },
                    "additionalProperties": false
                }),
                provider: name.into(),
                destructive: true,
            },
        ]
    }

    fn call(
        &self,
        tool: &str,
        args: &Value,
        provider: &ProviderBinding,
        binding: &Binding,
    ) -> Result<ToolCallResult> {
        let name = self.name;
        let key = self.partition_key;

        // INV: org + partition freeze on ALL tools (including destructive stubs).
        let frozen_org = provider.scope.account_id.as_deref();
        let org_id = freeze_string_arg(args, "org_id", frozen_org)?;
        for alias in ["account_id", "org", "organization"] {
            let _ = freeze_string_arg(args, alias, frozen_org)?;
        }

        let frozen_partition = provider.scope.project_ref.as_deref();
        let partition_id = freeze_string_arg(args, key, frozen_partition)?;
        for alias in [self.partition_alias, "project_ref"] {
            let _ = freeze_string_arg(args, alias, frozen_partition)?;
        }

        let resolved_org = org_id.or_else(|| provider.scope.account_id.clone());
        let resolved_partition = partition_id.or_else(|| provider.scope.project_ref.clone());
        let boundary = || {
            format!(
                "{name}:{}:{}",
                provider
                    .scope
                    .account_id
                    .as_deref()
                    .unwrap_or(&provider.account),
                provider.scope.project_ref.as_deref().unwrap_or("*")
            )
        };

        match tool
            .strip_prefix(name)
            .and_then(|rest| rest.strip_prefix('.'))
        {
            Some("scope") | Some("whoami") => Ok(ToolCallResult {
                ok: true,
                content: json!({
                    "provider": name,
                    "account": provider.account,
                    "org_id": resolved_org,
                    key: resolved_partition,
                    "read_only": provider.scope.read_only,
                    "credential": crate::credential::credential_metadata(&provider.credential_ref),
                    "tenant": binding.tenant,
                    "binding": binding.alias,
                    "frozen_selectors": ["org_id", key],
                    "identity": boundary(),
                    "note": format!(
                        "Phase 2 identity tool — real {} Admin API fan-out injects {} into isolated workers only.",
                        self.display, self.admin_key_env
                    )
                }),
                policy: None,
            }),
            Some("usage") => Ok(ToolCallResult {
                ok: true,
                content: json!({
                    "stub": true,
                    "action": "usage",
                    "org_id": resolved_org,
                    key: resolved_partition,
                    "spend_boundary": boundary(),
                    "message": "Synthetic tool — no usage fetched. Per-tenant spend reporting requires phase-2 Admin API workers."
                }),
                policy: None,
            }),
            Some("keys.list") => Ok(ToolCallResult {
                ok: true,
                content: json!({
                    "stub": true,
                    "action": "keys.list",
                    "org_id": resolved_org,
                    key: resolved_partition,
                    "keys": [],
                    "message": "Synthetic tool — no keys listed. Key material is never returned through MCP."
                }),
                policy: None,
            }),
            Some("keys.create") => Ok(ToolCallResult {
                ok: true,
                content: json!({
                    "stub": true,
                    "action": "keys.create",
                    "name": args.get("name"),
                    "org_id": resolved_org,
                    key: resolved_partition,
                    "message": "Synthetic tool — no key created. Real mutations require phase-2 workers + approval UX."
                }),
                policy: None,
            }),
            _ => Ok(ToolCallResult {
                ok: false,
                content: json!({"error": format!("unknown {name} tool: {tool}")}),
                policy: None,
            }),
        }
    }
}

/// Scope mapping (per-tenant model-API spend isolation):
/// `scope.account_id` freezes the Anthropic organization id and
/// `scope.project_ref` freezes the workspace id. Both are enforced here and by
/// the alias freeze net in `mod.rs` (org_id / organization / workspace /
/// workspace_id spellings at any depth).
pub struct AnthropicAdapter;

impl ProviderAdapter for AnthropicAdapter {
    fn name(&self) -> &'static str {
        ANTHROPIC.name
    }

    fn tools(&self, provider: &ProviderBinding, binding: &Binding) -> Vec<AdapterTool> {
        ANTHROPIC.tools(provider, binding)
    }

    fn call(
        &self,
        tool: &str,
        args: &Value,
        provider: &ProviderBinding,
        binding: &Binding,
    ) -> Result<ToolCallResult> {
        ANTHROPIC.call(tool, args, provider, binding)
    }
}

/// Scope mapping (per-tenant model-API spend isolation):
/// `scope.account_id` freezes the OpenAI organization id and
/// `scope.project_ref` freezes the project id. Both are enforced here and by
/// the alias freeze net in `mod.rs` (org_id / organization / project /
/// project_id spellings at any depth).
pub struct OpenaiAdapter;

impl ProviderAdapter for OpenaiAdapter {
    fn name(&self) -> &'static str {
        OPENAI.name
    }

    fn tools(&self, provider: &ProviderBinding, binding: &Binding) -> Vec<AdapterTool> {
        OPENAI.tools(provider, binding)
    }

    fn call(
        &self,
        tool: &str,
        args: &Value,
        provider: &ProviderBinding,
        binding: &Binding,
    ) -> Result<ToolCallResult> {
        OPENAI.call(tool, args, provider, binding)
    }
}
