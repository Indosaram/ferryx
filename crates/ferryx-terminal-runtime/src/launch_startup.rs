//! Host-built agent launch plans for `POST /api/v1/sessions` (`Startup::AgentLaunch`).
//!
//! Clients name a canonical registry `agentType` and optional structured launch parameters
//! (`model`, `effort`, `permissionMode`); they never supply `command`, `args`, or `argv`.
//! Every CLI flag emitted here is confirmed against the agent's CLI help; any unconfirmed option
//! or value returns [`AGENT_LAUNCH_UNSUPPORTED`] rather than being silently dropped.
//!
//! Explicit idle detection in `agent_detect::manifests/*.toml`:
//! - Explicit `state = "idle"` (`visible_idle = true`): `aider`, `antigravity`, `claude`,
//!   `cline`, `codex`, `copilot`, `crush`, `cursor`, `gjc`, `grok`, `kimi`, `maho` (shares
//!   `omo.toml`), `omo`, `omp`, `opencode`, `pi`.
//! - No explicit idle rule: `droid` (`droid.toml` only matches login/confirmation blockers because
//!   its logged-in idle and working screens are unverified).
use std::path::{Path, PathBuf};

pub const AGENT_LAUNCH_UNSUPPORTED: &str = "AGENT_LAUNCH_UNSUPPORTED";
pub const AGENT_NOT_INSTALLED: &str = "AGENT_NOT_INSTALLED";

const MAX_LAUNCH_OPTION_BYTES: usize = 256;

/// The session-only settings that make agy ask before it acts. Without a mode it starts in Auto,
/// `--mode` has no name for the asking one, and the empty string is what its own `/config` saves
/// for it (measured on agy 1.6.5).
pub const AGY_SUPERVISED_SETTINGS: &str = r#"{"agentMode":"","toolPermission":"request-review"}"#;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentLaunchPlan {
    pub agent_id: &'static str,
    pub command: String,
    pub args: Vec<String>,
}

fn validate_option_value(raw: &str) -> Result<&str, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || raw.len() > MAX_LAUNCH_OPTION_BYTES
        || raw.chars().any(char::is_control)
        || trimmed.starts_with('-')
    {
        return Err(AGENT_LAUNCH_UNSUPPORTED);
    }
    Ok(trimmed)
}

fn is_safe_model_char(c: char) -> bool {
    c.is_ascii_alphanumeric()
        || matches!(
            c,
            '.' | '_' | '/' | ':' | '@' | '+' | ',' | '=' | '[' | ']' | '-'
        )
}

fn validate_model_value(raw: &str) -> Result<&str, &'static str> {
    let trimmed = validate_option_value(raw)?;
    if !raw.chars().all(is_safe_model_char) || trimmed.contains("..") {
        return Err(AGENT_LAUNCH_UNSUPPORTED);
    }
    Ok(trimmed)
}

/// Resolves a structured `agentLaunch` startup into a host-built `(command, args)` plan.
///
/// Unknown agents and unconfirmed option flags or values always fail closed with
/// [`AGENT_LAUNCH_UNSUPPORTED`]; no requested option is ever silently ignored.
pub fn resolve_agent_launch_plan(
    agent_type: &str,
    model: Option<&str>,
    effort: Option<&str>,
    permission_mode: Option<&str>,
) -> Result<AgentLaunchPlan, &'static str> {
    let spec = ferryx_agent_detect::registry::by_id(agent_type).ok_or(AGENT_LAUNCH_UNSUPPORTED)?;
    let command = spec
        .command_names
        .first()
        .copied()
        .filter(|name| !name.is_empty())
        .ok_or(AGENT_LAUNCH_UNSUPPORTED)?;

    let model = model.map(validate_model_value).transpose()?;
    let effort = effort.map(validate_option_value).transpose()?;
    let permission_mode = permission_mode.map(validate_option_value).transpose()?;

    let mut args = Vec::new();
    match spec.id {
        "claude" => {
            if let Some(model) = model {
                args.push("--model".to_string());
                args.push(model.to_string());
            }
            if let Some(effort) = effort {
                if !matches!(effort, "low" | "medium" | "high" | "xhigh" | "max") {
                    return Err(AGENT_LAUNCH_UNSUPPORTED);
                }
                args.push("--effort".to_string());
                args.push(effort.to_string());
            }
            if let Some(mode) = permission_mode {
                match mode {
                    "supervised" => {}
                    "auto-accept-edits" => {
                        args.push("--permission-mode".to_string());
                        args.push("acceptEdits".to_string());
                    }
                    "auto" => {
                        args.push("--permission-mode".to_string());
                        args.push("auto".to_string());
                    }
                    "full-access" => {
                        args.push("--dangerously-skip-permissions".to_string());
                    }
                    _ => return Err(AGENT_LAUNCH_UNSUPPORTED),
                }
            }
        }
        "codex" => {
            if let Some(model) = model {
                args.push("--model".to_string());
                args.push(model.to_string());
            }
            if let Some(effort) = effort {
                if !matches!(
                    effort,
                    "none" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
                ) {
                    return Err(AGENT_LAUNCH_UNSUPPORTED);
                }
                args.push("-c".to_string());
                args.push(format!("model_reasoning_effort={effort}"));
            }
            if let Some(mode) = permission_mode {
                match mode {
                    "supervised" => {
                        args.push("-a".to_string());
                        args.push("on-request".to_string());
                    }
                    "full-access" => {
                        args.push("--dangerously-bypass-approvals-and-sandbox".to_string());
                    }
                    // `--full-auto` is not present in `codex --help`; refuse `auto` and
                    // `auto-accept-edits` rather than guessing an unconfirmed flag.
                    _ => return Err(AGENT_LAUNCH_UNSUPPORTED),
                }
            }
        }
        "omo" | "maho" => {
            if let Some(model) = model {
                args.push("--model".to_string());
                args.push(model.to_string());
            }
            if let Some(effort) = effort {
                if !matches!(
                    effort,
                    "off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
                ) {
                    return Err(AGENT_LAUNCH_UNSUPPORTED);
                }
                args.push("--thinking".to_string());
                args.push(effort.to_string());
            }
            if permission_mode.is_some() {
                return Err(AGENT_LAUNCH_UNSUPPORTED);
            }
        }
        "opencode" => {
            if let Some(model) = model {
                args.push("--model".to_string());
                args.push(model.to_string());
            }
            if effort.is_some() {
                return Err(AGENT_LAUNCH_UNSUPPORTED);
            }
            if let Some(mode) = permission_mode {
                match mode {
                    "supervised" => {}
                    "full-access" => args.push("--auto".to_string()),
                    _ => return Err(AGENT_LAUNCH_UNSUPPORTED),
                }
            }
        }
        "cline" => {
            if let Some(model) = model {
                args.push("--model".to_string());
                args.push(model.to_string());
            }
            if let Some(effort) = effort {
                if !matches!(effort, "none" | "low" | "medium" | "high" | "xhigh") {
                    return Err(AGENT_LAUNCH_UNSUPPORTED);
                }
                args.push("--thinking".to_string());
                args.push(effort.to_string());
            }
            if let Some(mode) = permission_mode {
                match mode {
                    "supervised" => {}
                    "full-access" => args.push("--yolo".to_string()),
                    _ => return Err(AGENT_LAUNCH_UNSUPPORTED),
                }
            }
        }
        "antigravity" => {
            if let Some(model) = model {
                args.push("--model".to_string());
                args.push(model.to_string());
            }
            if let Some(effort) = effort {
                if !matches!(effort, "none" | "low" | "medium" | "high" | "xhigh" | "max") {
                    return Err(AGENT_LAUNCH_UNSUPPORTED);
                }
                args.push("--effort".to_string());
                args.push(effort.to_string());
            }
            if let Some(mode) = permission_mode {
                match mode {
                    "supervised" => {
                        args.push("--settings".to_string());
                        args.push(AGY_SUPERVISED_SETTINGS.to_string());
                    }
                    "auto-accept-edits" => {
                        args.push("--mode".to_string());
                        args.push("accept-edits".to_string());
                    }
                    "auto" => {
                        args.push("--mode".to_string());
                        args.push("auto".to_string());
                    }
                    "full-access" => {
                        args.push("--dangerously-skip-permissions".to_string());
                    }
                    _ => return Err(AGENT_LAUNCH_UNSUPPORTED),
                }
            }
        }
        "cursor" => {
            if let Some(model) = model {
                args.push("--model".to_string());
                args.push(model.to_string());
            }
            if effort.is_some() {
                return Err(AGENT_LAUNCH_UNSUPPORTED);
            }
            if let Some(mode) = permission_mode {
                match mode {
                    "supervised" => {}
                    "full-access" => args.push("--yolo".to_string()),
                    _ => return Err(AGENT_LAUNCH_UNSUPPORTED),
                }
            }
        }
        "copilot" => {
            if let Some(model) = model {
                args.push("--model".to_string());
                args.push(model.to_string());
            }
            if effort.is_some() || permission_mode.is_some() {
                return Err(AGENT_LAUNCH_UNSUPPORTED);
            }
        }
        "kimi" => {
            if let Some(model) = model {
                args.push("--model".to_string());
                args.push(model.to_string());
            }
            if effort.is_some() {
                return Err(AGENT_LAUNCH_UNSUPPORTED);
            }
            if let Some(mode) = permission_mode {
                match mode {
                    "supervised" => {}
                    "full-access" => args.push("--yolo".to_string()),
                    _ => return Err(AGENT_LAUNCH_UNSUPPORTED),
                }
            }
        }
        _ => {
            if model.is_some() || effort.is_some() || permission_mode.is_some() {
                return Err(AGENT_LAUNCH_UNSUPPORTED);
            }
        }
    }

    Ok(AgentLaunchPlan {
        agent_id: spec.id,
        command: command.to_string(),
        args,
    })
}

pub fn is_launch_command_installed_in(command: &str, search_paths: &[PathBuf]) -> bool {
    let command = command.trim();
    if command.is_empty() {
        return false;
    }
    if command.contains('/') || command.contains('\\') {
        return Path::new(command).is_file();
    }
    ferryx_scope::agent_discovery::resolve_binary(command, search_paths).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_flags_match_confirmed_cli_contract() {
        let bare = resolve_agent_launch_plan("claude", None, None, None).unwrap();
        assert_eq!(bare.agent_id, "claude");
        assert_eq!(bare.command, "claude");
        assert!(bare.args.is_empty());

        let supervised =
            resolve_agent_launch_plan("claude", Some("opus"), Some("xhigh"), Some("supervised"))
                .unwrap();
        assert_eq!(
            supervised.args,
            vec!["--model", "opus", "--effort", "xhigh"]
        );

        let accept_edits =
            resolve_agent_launch_plan("claude", None, Some("max"), Some("auto-accept-edits"))
                .unwrap();
        assert_eq!(
            accept_edits.args,
            vec!["--effort", "max", "--permission-mode", "acceptEdits"]
        );

        let auto = resolve_agent_launch_plan("claude", None, None, Some("auto")).unwrap();
        assert_eq!(auto.args, vec!["--permission-mode", "auto"]);

        let full = resolve_agent_launch_plan("claude", None, None, Some("full-access")).unwrap();
        assert_eq!(full.args, vec!["--dangerously-skip-permissions"]);

        assert_eq!(
            resolve_agent_launch_plan("claude", None, Some("minimal"), None),
            Err(AGENT_LAUNCH_UNSUPPORTED)
        );
        assert_eq!(
            resolve_agent_launch_plan("claude", None, None, Some("yolo")),
            Err(AGENT_LAUNCH_UNSUPPORTED)
        );
    }

    #[test]
    fn codex_flags_match_confirmed_cli_and_refuse_unconfirmed_modes() {
        let supervised =
            resolve_agent_launch_plan("codex", Some("gpt-5.4"), Some("high"), Some("supervised"))
                .unwrap();
        assert_eq!(supervised.command, "codex");
        assert_eq!(
            supervised.args,
            vec![
                "--model",
                "gpt-5.4",
                "-c",
                "model_reasoning_effort=high",
                "-a",
                "on-request",
            ]
        );

        let full =
            resolve_agent_launch_plan("codex", None, Some("xhigh"), Some("full-access")).unwrap();
        assert_eq!(
            full.args,
            vec![
                "-c",
                "model_reasoning_effort=xhigh",
                "--dangerously-bypass-approvals-and-sandbox",
            ]
        );

        for mode in ["auto", "auto-accept-edits"] {
            assert_eq!(
                resolve_agent_launch_plan("codex", None, None, Some(mode)),
                Err(AGENT_LAUNCH_UNSUPPORTED),
                "codex must refuse unconfirmed permissionMode {mode}"
            );
        }
        assert_eq!(
            resolve_agent_launch_plan("codex", None, Some("ultra"), None),
            Err(AGENT_LAUNCH_UNSUPPORTED)
        );
    }

    #[test]
    fn omo_and_maho_support_model_and_thinking_but_refuse_permission_mode() {
        for (agent, expected_bin) in [("omo", "omo"), ("maho", "mhc")] {
            let plan =
                resolve_agent_launch_plan(agent, Some("anthropic/opus"), Some("minimal"), None)
                    .unwrap();
            assert_eq!(plan.agent_id, agent);
            assert_eq!(plan.command, expected_bin);
            assert_eq!(
                plan.args,
                vec!["--model", "anthropic/opus", "--thinking", "minimal"]
            );

            for mode in ["supervised", "auto-accept-edits", "auto", "full-access"] {
                assert_eq!(
                    resolve_agent_launch_plan(agent, None, None, Some(mode)),
                    Err(AGENT_LAUNCH_UNSUPPORTED),
                    "{agent} must refuse permissionMode {mode}"
                );
            }
        }
    }

    #[test]
    fn remaining_option_bearing_agents_honor_only_confirmed_flags() {
        assert_eq!(
            resolve_agent_launch_plan("opencode", Some("openai/gpt-5"), None, Some("full-access"))
                .unwrap()
                .args,
            vec!["--model", "openai/gpt-5", "--auto"]
        );
        assert!(
            resolve_agent_launch_plan("opencode", None, None, Some("supervised"))
                .unwrap()
                .args
                .is_empty()
        );
        assert_eq!(
            resolve_agent_launch_plan("opencode", None, Some("high"), None),
            Err(AGENT_LAUNCH_UNSUPPORTED)
        );
        assert_eq!(
            resolve_agent_launch_plan("opencode", None, None, Some("auto")),
            Err(AGENT_LAUNCH_UNSUPPORTED)
        );

        assert_eq!(
            resolve_agent_launch_plan("cline", Some("sonnet"), Some("xhigh"), Some("full-access"))
                .unwrap()
                .args,
            vec!["--model", "sonnet", "--thinking", "xhigh", "--yolo"]
        );
        assert_eq!(
            resolve_agent_launch_plan("cline", None, Some("max"), None),
            Err(AGENT_LAUNCH_UNSUPPORTED)
        );
        assert_eq!(
            resolve_agent_launch_plan("cline", None, None, Some("auto")),
            Err(AGENT_LAUNCH_UNSUPPORTED)
        );

        let agy = resolve_agent_launch_plan(
            "antigravity",
            Some("gemini-pro"),
            Some("max"),
            Some("auto-accept-edits"),
        )
        .unwrap();
        assert_eq!(agy.command, "agy");
        assert_eq!(
            agy.args,
            vec![
                "--model",
                "gemini-pro",
                "--effort",
                "max",
                "--mode",
                "accept-edits",
            ]
        );
        let supervised =
            resolve_agent_launch_plan("antigravity", None, None, Some("supervised")).unwrap();
        assert_eq!(supervised.args, vec!["--settings", AGY_SUPERVISED_SETTINGS]);
        // A paired host is sent the same choice, not the flag.
        assert_eq!(
            crate::ipc_terminal::terminal_agent_launch_to_machine_startup(
                &supervised.command,
                &supervised.args,
                None,
            ),
            Some(
                ferryx_daemon_client::remote::machine_protocol::Startup::AgentLaunch {
                    agent_type: "antigravity".into(),
                    model: None,
                    effort: None,
                    permission_mode: Some("supervised".into()),
                }
            )
        );
        assert_eq!(
            resolve_agent_launch_plan("antigravity", None, None, Some("auto"))
                .unwrap()
                .args,
            vec!["--mode", "auto"]
        );
        assert_eq!(
            resolve_agent_launch_plan("antigravity", None, None, Some("full-access"))
                .unwrap()
                .args,
            vec!["--dangerously-skip-permissions"]
        );

        let cursor =
            resolve_agent_launch_plan("cursor", Some("sonnet"), None, Some("full-access")).unwrap();
        assert_eq!(cursor.command, "cursor-agent");
        assert_eq!(cursor.args, vec!["--model", "sonnet", "--yolo"]);
        assert_eq!(
            resolve_agent_launch_plan("cursor", None, Some("high"), None),
            Err(AGENT_LAUNCH_UNSUPPORTED)
        );
        assert_eq!(
            resolve_agent_launch_plan("cursor", None, None, Some("auto")),
            Err(AGENT_LAUNCH_UNSUPPORTED)
        );

        let copilot = resolve_agent_launch_plan("copilot", Some("gpt-5"), None, None).unwrap();
        assert_eq!(copilot.command, "copilot");
        assert_eq!(copilot.args, vec!["--model", "gpt-5"]);
        assert_eq!(
            resolve_agent_launch_plan("copilot", None, Some("high"), None),
            Err(AGENT_LAUNCH_UNSUPPORTED)
        );
        assert_eq!(
            resolve_agent_launch_plan("copilot", None, None, Some("full-access")),
            Err(AGENT_LAUNCH_UNSUPPORTED)
        );

        let kimi =
            resolve_agent_launch_plan("kimi", Some("k2"), None, Some("full-access")).unwrap();
        assert_eq!(kimi.command, "kimi");
        assert_eq!(kimi.args, vec!["--model", "k2", "--yolo"]);
        assert_eq!(
            resolve_agent_launch_plan("kimi", None, Some("high"), None),
            Err(AGENT_LAUNCH_UNSUPPORTED)
        );
        assert_eq!(
            resolve_agent_launch_plan("kimi", None, None, Some("auto-accept-edits")),
            Err(AGENT_LAUNCH_UNSUPPORTED)
        );
    }

    #[test]
    fn bare_registry_agents_launch_without_options_and_refuse_unconfirmed_flags() {
        for agent in ["aider", "crush", "droid", "gjc", "grok", "omp", "pi"] {
            let plan = resolve_agent_launch_plan(agent, None, None, None).unwrap();
            assert_eq!(plan.agent_id, agent);
            assert!(
                plan.args.is_empty(),
                "{agent} bare launch should pass no args"
            );
            assert_eq!(
                resolve_agent_launch_plan(agent, Some("m"), None, None),
                Err(AGENT_LAUNCH_UNSUPPORTED),
                "{agent} must refuse model"
            );
            assert_eq!(
                resolve_agent_launch_plan(agent, None, Some("high"), None),
                Err(AGENT_LAUNCH_UNSUPPORTED),
                "{agent} must refuse effort"
            );
            assert_eq!(
                resolve_agent_launch_plan(agent, None, None, Some("full-access")),
                Err(AGENT_LAUNCH_UNSUPPORTED),
                "{agent} must refuse permissionMode"
            );
        }
    }

    #[test]
    fn unknown_agent_and_flag_smuggling_values_are_refused() {
        assert_eq!(
            resolve_agent_launch_plan("not-an-agent", None, None, None),
            Err(AGENT_LAUNCH_UNSUPPORTED)
        );
        assert_eq!(
            resolve_agent_launch_plan("claude", Some("--dangerously-skip-permissions"), None, None),
            Err(AGENT_LAUNCH_UNSUPPORTED)
        );
        assert_eq!(
            resolve_agent_launch_plan("claude", Some("opus\0--bad"), None, None),
            Err(AGENT_LAUNCH_UNSUPPORTED)
        );
        assert_eq!(
            resolve_agent_launch_plan("claude", Some("  "), None, None),
            Err(AGENT_LAUNCH_UNSUPPORTED)
        );
    }

    #[test]
    fn model_validation_rejects_injection_payloads_and_allows_real_model_ids() {
        for model in [
            "anthropic/claude-opus-4-6",
            "gpt-5.4-mini",
            "claude-opus-4-8[context=1m,effort=high,fast=false]",
            "provider/model:xhigh",
            "model@2026+1_a",
        ] {
            let plan = resolve_agent_launch_plan("claude", Some(model), None, None)
                .unwrap_or_else(|err| panic!("valid model {model} failed: {err}"));
            assert_eq!(plan.args, vec!["--model", model]);
        }

        for model in [
            "foo\"&calc.exe",
            "foo&calc.exe",
            "a b",
            " opus",
            "../evil",
            "foo/../bar",
            "foo|bar",
            "%COMSPEC%",
            "foo^bar",
            "foo<bar",
            "foo>bar",
            "foo;bar",
            "$HOME",
            "foo`id`",
            "foo(bar)",
            "foo\\bar",
        ] {
            assert_eq!(
                resolve_agent_launch_plan("claude", Some(model), None, None),
                Err(AGENT_LAUNCH_UNSUPPORTED),
                "unsafe model {model} must be rejected"
            );
        }
    }

    #[test]
    fn install_check_looks_up_the_command_on_the_search_paths() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!is_launch_command_installed_in(
            "claude",
            &[dir.path().to_path_buf()]
        ));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let bin = dir.path().join("claude");
            std::fs::write(&bin, "#!/bin/sh\nexit 0\n").unwrap();
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert!(is_launch_command_installed_in(
                "claude",
                &[dir.path().to_path_buf()]
            ));
        }
    }

    /// Whether `agent_id` has an explicit `state = "idle"` rule in the shipped manifests. `maho`
    /// renders `omo`'s TUI and is detected by `omo.toml`.
    fn has_explicit_idle_detection(agent_id: &str) -> bool {
        use ferryx_agent_detect::RuleState;

        let Some(spec) = ferryx_agent_detect::registry::by_id(agent_id) else {
            return false;
        };
        let manifest_id = if spec.id == "maho" { "omo" } else { spec.id };
        ferryx_agent_detect::SHIPPED_MANIFESTS
            .iter()
            .filter_map(|raw| ferryx_agent_detect::load_manifest_from_str(raw).ok())
            .find(|manifest| manifest.id == manifest_id)
            .is_some_and(|manifest| {
                manifest
                    .rules
                    .iter()
                    .any(|rule| rule.state == RuleState::Idle && rule.visible_idle)
            })
    }

    #[test]
    fn explicit_idle_detection_matches_shipped_manifests() {
        for spec in ferryx_agent_detect::registry::AGENTS {
            let expected = spec.id != "droid";
            assert_eq!(
                has_explicit_idle_detection(spec.id),
                expected,
                "explicit idle detection mismatch for {}",
                spec.id
            );
        }
        assert!(!has_explicit_idle_detection("unknown-agent"));
    }
}
