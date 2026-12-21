//! `locus status`: `locus.status.v1` JSON and the existing human output.

use super::{
    cwd, exit, json_out, pin_time_left, status_pin_check, store, wedged_session_recovery,
    PIN_EXPIRY_WARN_SECS,
};
use anyhow::Result;
use colored::Colorize;
use locus_core::find_workspace;
use serde_json::json;

pub(super) fn run(oneline: bool, json: bool) -> Result<()> {
    let s = store()?;
    // Drift check + whoami in one pass: one pin read, one broker round trip.
    let pin = s
        .check_pin()
        .map_err(|e| wedged_session_recovery(anyhow::Error::new(e)))?;
    let require_pin = find_workspace(&cwd())?
        .map(|(_, cfg)| cfg.require_pin)
        .unwrap_or(false);
    match pin {
        None => {
            if json {
                json_out::print_line(
                    json_out::STATUS,
                    &json!({
                        "pinned": false,
                        "require_pin": require_pin,
                    }),
                )?;
            } else if oneline {
                // Hook-friendly tokens:
                //   unpinned | require_pin | frozen | invalid | alias:tenant
                if require_pin {
                    println!("require_pin");
                } else {
                    println!("unpinned");
                }
            } else {
                if require_pin {
                    println!("no pin — workspace requires one: `locus enter <alias>`");
                } else {
                    println!("no pin — run `locus enter <alias>`");
                }
            }
        }
        Some(pin) => {
            let session = &pin.session;
            let seal_ok = pin.seal_ok;
            let frozen = session.frozen;
            let mut check = status_pin_check(session, seal_ok, pin.whoami);
            if frozen && check.recovery.is_none() {
                // A frozen pin verifies fine, so the check above names no
                // fix; re-pinning the same aliases is the documented one.
                check.recovery = Some(frozen_recovery(session));
            }
            let ok = seal_ok && check.usable && !frozen && !session.is_expired();
            if json {
                json_out::print_line(
                    json_out::STATUS,
                    &json!({
                        "pinned": true,
                        "binding": session.binding_alias,
                        "tenant": session.tenant,
                        "session_id": session.session_id,
                        "seal_ok": seal_ok,
                        "frozen": frozen,
                        "frozen_reason": session.frozen_reason,
                        "expired": session.is_expired(),
                        "require_pin": require_pin,
                        "mode": if session.is_namespaced() { "namespaced" } else { "exclusive" },
                        "namespaces": session.all_aliases(),
                        "authority_verified": check.verified,
                        "expires_at": session.expires_at.to_rfc3339(),
                        "expires_in_secs": session.expires_in_secs(),
                        "ok": ok,
                        "error": check.error,
                        "recovery": check.recovery,
                    }),
                )?;
            } else if oneline {
                if frozen {
                    println!("frozen");
                } else if !ok {
                    println!("invalid");
                } else {
                    println!("{}:{}", session.binding_alias, session.tenant);
                }
            } else {
                let mark = if frozen {
                    "FROZEN".red()
                } else if ok && !check.verified {
                    "UNVERIFIED".yellow()
                } else if ok {
                    "ok".green()
                } else {
                    "INVALID".red()
                };
                println!(
                    "{} {} ({})  {}",
                    mark,
                    session.binding_alias.cyan().bold(),
                    session.tenant,
                    session.session_id.dimmed()
                );
                if !frozen {
                    let left = (session.expires_at - chrono::Utc::now()).num_seconds();
                    let line = format!("  expires  {}", pin_time_left(left));
                    if left < PIN_EXPIRY_WARN_SECS {
                        println!(
                            "{}  {}",
                            line.yellow(),
                            format!("(renew: locus enter {})", session.binding_alias).dimmed()
                        );
                    } else {
                        println!("{}", line.dimmed());
                    }
                }
                if frozen {
                    println!(
                        "  session_frozen: re-pin ({})",
                        session.frozen_reason.as_deref().unwrap_or("binding_drift")
                    );
                }
                if let Some(error) = &check.error {
                    let label = if ok { "note " } else { "error" };
                    println!("  {label}    {error}");
                }
                if let Some(recovery) = &check.recovery {
                    println!("  recover  {}", recovery.cyan());
                }
            }
            if !ok {
                exit::ExitCode::Unsafe.exit();
            }
        }
    }
    Ok(())
}

/// The re-pin that replaces a frozen session: `locus enter <alias>`, or
/// `locus pin --ns a,b` for a namespaced pin. Aliases that are not plain
/// names become `<alias>` so the hint never interpolates shell syntax.
fn frozen_recovery(session: &locus_core::Session) -> String {
    use locus_core::recovery::alias_or_placeholder;
    if session.is_namespaced() {
        let all = session.all_aliases();
        let aliases: Vec<&str> = all.iter().map(|a| alias_or_placeholder(a)).collect();
        format!("locus pin --ns {}", aliases.join(","))
    } else {
        format!(
            "locus enter {}",
            alias_or_placeholder(&session.binding_alias)
        )
    }
}
