//! Visible diagnostics for credential refs that do not resolve.
//!
//! `phm:` references fail closed since Locus v0.5.1 (`resolve` returns
//! `unsupported-integration` before any vault access), and `env:` references
//! resolve only from the parent environment, so every issue this module
//! renders is produced by the core resolver — it just turns
//! `CredentialResolutionIssue`s into operator lines naming the binding, the
//! env vars left unset and the cause.
//!
//! Values never leave [`locus_core::resolve`]'s `Zeroizing` buffer here, and
//! locator names never appear in any output (only provider/source/code).

use locus_core::{safe_provider_label, CredentialResolutionIssue};

/// `phantom reveal` exited non-zero, printed nothing, or could not spawn.
pub(crate) const REVEAL_FAILED: &str = "reveal-failed";
/// `phantom reveal` outlived the core deadline and was killed.
pub(crate) const REVEAL_TIMEOUT: &str = "reveal-timeout";

/// Human cause for one issue. `phantom_on_path` disambiguates the generic
/// `unavailable` code that the `phantom list` check and exec resolution share.
pub(crate) fn cause(issue: &CredentialResolutionIssue, phantom_on_path: bool) -> &'static str {
    match (issue.source.as_str(), issue.code.as_str()) {
        (_, REVEAL_FAILED) => {
            "phantom refused or failed `reveal` (current Phantom Secrets refuses non-interactive reveal)"
        }
        (_, REVEAL_TIMEOUT) => "phantom reveal timed out",
        ("phantom", "unavailable") if !phantom_on_path => "phantom not on PATH",
        ("phantom", "unavailable") => {
            "name not listed by `phantom list` (absent from the vault, or list failed)"
        }
        ("phantom", "unsupported-integration") => {
            "Phantom credential integration unsupported; use an explicit env:VAR reference and supply its value"
        }
        ("environment", "unavailable") => "environment variable not set; supply the value for the env:VAR reference",
        ("gateway", code) if locus_core::gateway::REFUSAL_CODES.contains(&code) => {
            "the [gateway] block in config.toml was refused, so no gateway URL was set and no credential was resolved; fix the block or set enabled = false"
        }
        (_, "unsupported-mapping") => "no env var mapping for this provider",
        (_, "invalid-adapter-contract") => "community adapter contract rejected",
        _ => "credential unavailable",
    }
}

/// One line per issue: binding, provider, env vars left unset, source, cause.
/// Never includes locator names or values.
pub(crate) fn describe_unresolved(
    binding: &locus_core::Binding,
    issues: &[CredentialResolutionIssue],
) -> Vec<String> {
    // Probing Phantom's status can spawn `phantom --version`; only pay for it
    // when an issue actually needs the "phantom not on PATH" disambiguation.
    let phantom_probe_needed = issues
        .iter()
        .any(|issue| issue.source == "phantom" && issue.code == "unavailable");
    let phantom_on_path = phantom_probe_needed && locus_core::phantom_on_path();
    issues
        .iter()
        .map(|issue| {
            if issue.source == "gateway"
                && locus_core::gateway::REFUSAL_CODES.contains(&issue.code.as_str())
            {
                return format!(
                    "binding={} provider=gateway source=gateway code={} env=-: {}",
                    binding.alias,
                    issue.code,
                    cause(issue, false)
                );
            }
            let mut vars: Vec<String> = Vec::new();
            for p in binding
                .providers
                .iter()
                .filter(|p| safe_provider_label(&p.provider) == issue.provider)
            {
                for key in
                    locus_core::credential::inject_keys_for_binding_provider(p).unwrap_or_default()
                {
                    if !vars.contains(&key) {
                        vars.push(key);
                    }
                }
            }
            let env = if vars.is_empty() {
                "-".to_string()
            } else {
                vars.join(",")
            };
            format!(
                "binding={} provider={} source={} code={} env={}: {}",
                binding.alias,
                if binding
                    .providers
                    .iter()
                    .any(|p| safe_provider_label(&p.provider) == issue.provider)
                {
                    issue.provider.as_str()
                } else {
                    "unknown"
                },
                match issue.source.as_str() {
                    "phantom" => "phantom",
                    "environment" => "environment",
                    "test" => "test",
                    _ => "unknown",
                },
                match issue.code.as_str() {
                    "unavailable"
                    | "unsupported-integration"
                    | "unsupported-mapping"
                    | "invalid-adapter-contract"
                    | REVEAL_FAILED
                    | REVEAL_TIMEOUT => issue.code.as_str(),
                    _ => "unavailable",
                },
                env,
                cause(issue, phantom_on_path)
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn issue(provider: &str, source: &str, code: &str) -> CredentialResolutionIssue {
        CredentialResolutionIssue {
            provider: provider.into(),
            source: source.into(),
            code: code.into(),
        }
    }

    #[test]
    fn causes_are_distinct_and_value_free() {
        assert!(cause(&issue("github", "phantom", REVEAL_FAILED), true).contains("reveal"));
        assert!(
            cause(&issue("github", "phantom", "unsupported-integration"), true)
                .contains("use an explicit env:VAR")
        );
        assert_eq!(
            cause(&issue("github", "phantom", "unavailable"), false),
            "phantom not on PATH"
        );
        assert!(cause(&issue("github", "phantom", "unavailable"), true).contains("phantom list"));
        assert_eq!(
            cause(&issue("github", "environment", "unavailable"), true),
            "environment variable not set; supply the value for the env:VAR reference"
        );
    }

    #[test]
    fn diagnostics_do_not_echo_runtime_credentials_or_error_payloads() {
        // Runtime-only canary: never include diagnostic output in assertion messages.
        let canary = format!(
            "runtime_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let mut binding = locus_core::Binding::parse_toml(
            r#"[binding]
 id = "bnd_diag"
 alias = "diag"
 tenant = "diag"
 [[binding.providers]]
 provider = "github"
 account = "diag"
 credential_ref = "env:GH_TOKEN"
 "#,
        )
        .unwrap();
        for reference in [
            format!("phm:{canary}"),
            format!("env:{canary}"),
            canary.clone(),
        ] {
            binding.providers[0].credential_ref = reference;
            let lines = describe_unresolved(
                &binding,
                &[
                    issue("github", "phantom", REVEAL_FAILED),
                    issue("github", &canary, &canary),
                    issue(&canary, &canary, &canary),
                ],
            )
            .join("\n");
            assert!(!lines.contains(&canary));
            assert!(lines.contains("source=unknown code=unavailable"));
            assert!(lines.contains("env=GH_TOKEN,GITHUB_TOKEN"));
        }
    }

    #[test]
    fn a_refused_gateway_block_names_its_source_and_closed_code() {
        let binding = locus_core::Binding::parse_toml(
            r#"[binding]
id = "bnd_diag"
alias = "diag"
tenant = "diag"
[[binding.providers]]
provider = "github"
account = "diag"
credential_ref = "env:GH_TOKEN"
"#,
        )
        .unwrap();
        for code in locus_core::gateway::REFUSAL_CODES {
            let lines = describe_unresolved(&binding, &[issue("gateway", "gateway", code)]);
            assert_eq!(lines.len(), 1);
            assert!(
                lines[0].starts_with(&format!(
                    "binding=diag provider=gateway source=gateway code={code} env=-: the [gateway] block"
                )),
                "{}",
                lines[0]
            );
        }
        // A code outside the closed set is never echoed, gateway source or not.
        let lines = describe_unresolved(
            &binding,
            &[issue("gateway", "gateway", "https://gw.example.com")],
        );
        assert_eq!(
            lines,
            ["binding=diag provider=unknown source=unknown code=unavailable env=-: credential unavailable"]
        );
    }

    #[test]
    fn describe_matches_providers_case_insensitively() {
        let binding = locus_core::Binding::parse_toml(
            r#"
[binding]
id = "bnd_acme"
alias = "acme"
tenant = "acme"

[[binding.providers]]
provider = "GitHub"
account = "acme"
credential_ref = "env:GH_ACME"
"#,
        )
        .unwrap();
        let lines = describe_unresolved(&binding, &[issue("github", "environment", "unavailable")]);
        assert_eq!(lines.len(), 1);
        assert!(
            lines[0].starts_with("binding=acme provider=github source=environment"),
            "{}",
            lines[0]
        );
        assert!(
            lines[0].contains("env=GH_TOKEN,GITHUB_TOKEN"),
            "{}",
            lines[0]
        );
        assert!(lines[0].ends_with("supply the value for the env:VAR reference"));
    }

    #[test]
    fn describe_names_binding_and_env_vars_not_locator() {
        let binding = locus_core::Binding::parse_toml(
            r#"
[binding]
id = "bnd_acme"
alias = "acme"
tenant = "acme"

[[binding.providers]]
provider = "github"
account = "acme"
credential_ref = "phm:GH_TOKEN_SECRET_LOCATOR"
"#,
        )
        .unwrap();
        let lines = describe_unresolved(&binding, &[issue("github", "phantom", REVEAL_FAILED)]);
        assert_eq!(lines.len(), 1);
        let line = &lines[0];
        assert!(line.contains("binding=acme"), "{line}");
        assert!(
            line.contains("env=GH_TOKEN,GITHUB_TOKEN,GITHUB_PERSONAL_ACCESS_TOKEN"),
            "{line}"
        );
        assert!(line.contains("code=reveal-failed"), "{line}");
        assert!(!line.contains("GH_TOKEN_SECRET_LOCATOR"), "{line}");
    }
}
