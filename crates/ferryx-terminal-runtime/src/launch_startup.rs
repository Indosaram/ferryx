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
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use ferryx_agent_control_proto::{HubPaneEnv, LaunchPermission, LaunchProfile};

pub const AGENT_LAUNCH_UNSUPPORTED: &str = "AGENT_LAUNCH_UNSUPPORTED";
/// A conversation whose launch profile was retired after going unused.
pub const LAUNCH_PROFILE_EXPIRED: &str = "LAUNCH_PROFILE_EXPIRED";
/// A supervisor, channel or job conversation resumed by anyone but the hub, which alone gives it
/// its guard and its own memory.
pub const LAUNCH_PROFILE_HUB_ONLY: &str = "LAUNCH_PROFILE_HUB_ONLY";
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

/// One capability entry from `crates/ferryx-agent-detect/src/launch_capabilities.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentCapabilityEntry {
    pub supported: bool,
    pub argv: Vec<String>,
}

/// Per-agent launch capability record for `LaunchProfile` translation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentLaunchCapabilityRecord {
    pub per_launch_mcp: AgentCapabilityEntry,
    pub instructions: AgentCapabilityEntry,
    pub read_only: AgentCapabilityEntry,
    /// Starts the agent in a folder the hub made without its first-run question about it.
    pub trust_folder: AgentCapabilityEntry,
    /// Starts the agent with none of the owner's own configuration beyond its login.
    pub isolated: AgentCapabilityEntry,
    /// [`Self::isolated`] keeps the launch's own MCP servers.
    pub isolated_with_mcp: AgentCapabilityEntry,
}

/// The launch capabilities observed for `agent_id` (an id, alias or command name), from the
/// agent registry's `launch_capabilities.json`. `None` for an agent never probed, so every
/// profile it is asked for is refused.
pub fn launch_capability_for_agent(agent_id: &str) -> Option<AgentLaunchCapabilityRecord> {
    use ferryx_agent_detect::registry;
    let id = registry::resolve(agent_id).map_or(agent_id, |spec| spec.id);
    let observed = registry::launch_capabilities(id)?;
    let entry = |entry: &registry::LaunchCapabilityEntry| AgentCapabilityEntry {
        supported: entry.supported,
        argv: entry.argv.clone(),
    };
    Some(AgentLaunchCapabilityRecord {
        per_launch_mcp: entry(&observed.per_launch_mcp),
        instructions: entry(&observed.instructions),
        read_only: entry(&observed.read_only),
        trust_folder: entry(&observed.trust_folder),
        isolated: entry(&observed.isolated),
        isolated_with_mcp: entry(&observed.isolated_with_mcp),
    })
}

/// `argv` with `value` in place of `placeholder`, or after it when the flags name no place.
fn filled(argv: &[String], placeholder: &str, value: String) -> Vec<String> {
    if argv.iter().any(|arg| arg == placeholder) {
        argv.iter()
            .map(|arg| {
                if arg == placeholder {
                    value.clone()
                } else {
                    arg.clone()
                }
            })
            .collect()
    } else {
        argv.iter().cloned().chain(std::iter::once(value)).collect()
    }
}

/// Translates a [`LaunchProfile`] into CLI arguments for `agent_id` using `capability`.
/// An agent without a capability record, and any request the record does not mark supported,
/// is refused with [`AGENT_LAUNCH_UNSUPPORTED`].
///
/// The hub's own asks ([`HubPaneEnv::isolated`], [`HubPaneEnv::trust_folder`]) come first. An
/// isolated launch ignores the folder's project files altogether, so it needs no folder trust.
pub fn translate_launch_profile(
    agent_id: &str,
    profile: &LaunchProfile,
    capability: Option<&AgentLaunchCapabilityRecord>,
    mcp_config_path: Option<&Path>,
) -> Result<Vec<String>, &'static str> {
    let capability = capability.ok_or(AGENT_LAUNCH_UNSUPPORTED)?;
    validate_profile_env(&profile.env)?;
    validate_hub_env(&profile.hub_env)?;
    let mut args = Vec::new();
    if profile.hub_env.isolated {
        let entry = if profile.mcp_servers.is_empty() {
            &capability.isolated
        } else {
            &capability.isolated_with_mcp
        };
        if !entry.supported {
            return Err(AGENT_LAUNCH_UNSUPPORTED);
        }
        args.extend(entry.argv.iter().cloned());
    } else if profile.hub_env.trust_folder && capability.trust_folder.supported {
        // An agent with no observed per-run trust starts as it is: its own question, if it asks
        // one, is told to the owner by the hub within a bound (D-2), never answered for him.
        args.extend(capability.trust_folder.argv.iter().cloned());
    }
    if let Some(instructions_file) = profile.instructions_file.as_deref() {
        if !capability.instructions.supported
            || !Path::new(instructions_file).is_absolute()
            || instructions_file.chars().any(char::is_control)
        {
            return Err(AGENT_LAUNCH_UNSUPPORTED);
        }
        args.extend(filled(
            &capability.instructions.argv,
            "{instructions}",
            instructions_file.to_string(),
        ));
    }
    if !profile.mcp_servers.is_empty() {
        if !capability.per_launch_mcp.supported {
            return Err(AGENT_LAUNCH_UNSUPPORTED);
        }
        for server in &profile.mcp_servers {
            if server.name.trim().is_empty() || server.command.trim().is_empty() {
                return Err(AGENT_LAUNCH_UNSUPPORTED);
            }
        }
        let path = mcp_config_path.ok_or(AGENT_LAUNCH_UNSUPPORTED)?;
        args.extend(filled(
            &capability.per_launch_mcp.argv,
            "{mcpConfig}",
            path.to_string_lossy().into_owned(),
        ));
    }
    match profile.permission {
        None => {}
        Some(LaunchPermission::ReadOnly) => {
            if !capability.read_only.supported {
                return Err(AGENT_LAUNCH_UNSUPPORTED);
            }
            args.extend(capability.read_only.argv.iter().cloned());
        }
        Some(mode) => {
            let plan = resolve_agent_launch_plan(agent_id, None, None, Some(mode.as_str()))?;
            args.extend(plan.args);
        }
    }
    Ok(args)
}

/// A profile may not set the variables Ferryx itself owns: that would hand a pane a vault
/// rendezvous or an identity it was not given.
fn validate_profile_env(env: &BTreeMap<String, String>) -> Result<(), &'static str> {
    let refused = env.iter().any(|(key, value)| {
        let upper = key.to_ascii_uppercase();
        key.is_empty()
            || key.contains(['=', '\0'])
            || value.contains('\0')
            || upper.starts_with("FERRYX_")
            || upper.starts_with("KEYFERRYX_")
    });
    if refused {
        return Err(AGENT_LAUNCH_UNSUPPORTED);
    }
    Ok(())
}

/// Whether `agent_id` can be started in the permission mode `mode`. Ferryx asks an agent only for
/// a mode it has; one without permission modes runs in its own normal mode.
pub fn takes_permission(agent_id: &str, mode: LaunchPermission) -> bool {
    match mode {
        LaunchPermission::ReadOnly => {
            launch_capability_for_agent(agent_id).is_some_and(|record| record.read_only.supported)
        }
        mode => resolve_agent_launch_plan(agent_id, None, None, Some(mode.as_str())).is_ok(),
    }
}

/// The hub's own variables are set as they are, so each must be what its type says: absolute
/// folders, and function names a shell exports. A value with a NUL or a line break is refused.
pub fn validate_hub_env(env: &HubPaneEnv) -> Result<(), &'static str> {
    let folder = |path: &str| Path::new(path).is_absolute() && !path.chars().any(char::is_control);
    let folders = env
        .path_prefix
        .iter()
        .chain(&env.memory_home)
        .map(String::as_str)
        .chain(env.account_home.as_ref().map(|home| home.variable().1))
        .chain(
            env.private_agent
                .iter()
                .flat_map(|private| private.folders()),
        );
    let functions = env.bash_functions.iter().all(|(name, body)| {
        !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
            && !body.contains('\0')
    });
    let guard_run = env.guard_run.as_deref().is_none_or(|run| {
        !run.is_empty()
            && run
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    });
    if folders.into_iter().all(folder) && functions && guard_run {
        Ok(())
    } else {
        Err(AGENT_LAUNCH_UNSUPPORTED)
    }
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
    fn maho_launches_from_the_observed_record_and_a_resume_passes_its_flags_again() {
        let mut worker = profile();
        worker.permission = None;
        let record = launch_capability_for_agent("mhc").expect("maho was probed");
        let mcp = std::env::temp_dir().join("mcp.json");
        let args = translate_launch_profile("maho", &worker, Some(&record), Some(&mcp))
            .expect("maho takes MCP and instructions");
        let instructions = worker.instructions_file.clone().expect("instructions");
        let mcp = mcp.to_string_lossy().into_owned();
        // A resume translates the stored profile again: exactly the flags maho needs again.
        let reapply = ferryx_agent_detect::registry::launch_capabilities("maho")
            .and_then(|agent| agent.reapply_on_resume.as_ref())
            .expect("maho resume was probed");
        let expected: Vec<String> = reapply
            .argv
            .iter()
            .map(|arg| match arg.as_str() {
                "{mcpConfig}" => mcp.clone(),
                "{instructions}" => instructions.clone(),
                other => other.to_string(),
            })
            .collect();
        let mut sorted_args = args.chunks(2).map(<[String]>::to_vec).collect::<Vec<_>>();
        let mut sorted_expected = expected
            .chunks(2)
            .map(<[String]>::to_vec)
            .collect::<Vec<_>>();
        sorted_args.sort();
        sorted_expected.sort();
        assert_eq!(sorted_args, sorted_expected);
        // omo takes no flag that was not observed, and an unknown agent none at all.
        assert!(launch_capability_for_agent("omo").is_some());
        assert!(translate_launch_profile(
            "omo",
            &worker,
            launch_capability_for_agent("omo").as_ref(),
            None
        )
        .is_err());
        assert!(launch_capability_for_agent("no-such-agent").is_none());
    }

    fn profile() -> LaunchProfile {
        LaunchProfile {
            role: ferryx_agent_control_proto::LaunchRole::Worker,
            instructions_file: Some(
                std::env::temp_dir()
                    .join("instructions.md")
                    .to_string_lossy()
                    .into_owned(),
            ),
            mcp_servers: vec![ferryx_agent_control_proto::LaunchMcpServer {
                name: "core".into(),
                command: "core-mcp".into(),
                args: vec!["--token=secret".into()],
                env: BTreeMap::from([("CORE_TOKEN".into(), "secret".into())]),
            }],
            permission: Some(LaunchPermission::ReadOnly),
            env: BTreeMap::new(),
            hub_env: HubPaneEnv::default(),
            vault: false,
        }
    }

    /// The hub's own variables pass as they are, beside the refusal of every other Ferryx
    /// variable, and only in the form their type allows.
    #[test]
    fn the_hubs_own_variables_pass_and_every_other_ferryx_variable_stays_refused() {
        let mut hub = profile();
        hub.permission = None;
        let absolute = |name: &str| {
            std::env::temp_dir()
                .join(name)
                .to_string_lossy()
                .into_owned()
        };
        hub.hub_env = HubPaneEnv {
            path_prefix: Some(absolute("command-guards")),
            guard_run: Some("pane-0123abcd".into()),
            bash_functions: BTreeMap::from([("git".into(), "() { 'x' \"$@\"; }".into())]),
            memory_home: Some(absolute("memory")),
            account_home: Some(ferryx_agent_control_proto::PaneAccountHome::Claude(
                absolute("claude-work"),
            )),
            ..HubPaneEnv::default()
        };
        let record = capability(["-a", "-b", "-c"]);
        let mcp = Path::new("mcp.json");
        let args = translate_launch_profile("claude", &hub, Some(&record), Some(mcp)).unwrap();
        assert!(!args.iter().any(|arg| arg.contains("pane-0123abcd")));
        let refused = |change: &dyn Fn(&mut LaunchProfile)| {
            let mut changed = hub.clone();
            change(&mut changed);
            translate_launch_profile("claude", &changed, Some(&record), Some(mcp))
        };
        // A Ferryx variable in the free-form set is still refused.
        assert_eq!(
            refused(&|profile| {
                profile
                    .env
                    .insert("FERRYX_GUARD_RUN".into(), "pane-x".into());
            }),
            Err(AGENT_LAUNCH_UNSUPPORTED)
        );
        assert_eq!(
            refused(&|profile| profile.hub_env.memory_home = Some("relative".into())),
            Err(AGENT_LAUNCH_UNSUPPORTED)
        );
        assert_eq!(
            refused(&|profile| profile.hub_env.guard_run = Some("pane x\n".into())),
            Err(AGENT_LAUNCH_UNSUPPORTED)
        );
        assert_eq!(
            refused(&|profile| {
                profile
                    .hub_env
                    .bash_functions
                    .insert("a=b".into(), "() { :; }".into());
            }),
            Err(AGENT_LAUNCH_UNSUPPORTED)
        );
    }

    fn capability(flags: [&str; 3]) -> AgentLaunchCapabilityRecord {
        let entry = |flag: &str| AgentCapabilityEntry {
            supported: true,
            argv: vec![flag.to_string()],
        };
        AgentLaunchCapabilityRecord {
            instructions: entry(flags[0]),
            per_launch_mcp: entry(flags[1]),
            read_only: entry(flags[2]),
            ..AgentLaunchCapabilityRecord::default()
        }
    }

    #[test]
    fn profile_argv_follows_each_agents_record_and_holds_no_secret() {
        let profile = profile();
        let instructions = profile.instructions_file.clone().unwrap();
        let mcp = Path::new("mcp.json");
        for (agent, flags) in [
            ("claude", ["--append-file", "--mcp-config", "--plan"]),
            ("codex", ["-i", "-m", "--sandbox-ro"]),
            ("omo", ["--system", "--mcp", "--ro"]),
            ("maho", ["--system", "--mcp", "--ro"]),
        ] {
            let args =
                translate_launch_profile(agent, &profile, Some(&capability(flags)), Some(mcp))
                    .unwrap();
            assert_eq!(
                args,
                [
                    flags[0],
                    instructions.as_str(),
                    flags[1],
                    "mcp.json",
                    flags[2]
                ]
            );
            assert!(!args.iter().any(|arg| arg.contains("secret")));
        }
    }

    /// LV-1, D-2: the hub's folder trust becomes the agent's per-run trust flag; an agent without
    /// one starts without it (the hub tells the owner of a dialog it stands on) and is not
    /// refused, so a fallback agent still runs.
    #[test]
    fn a_hub_folder_is_trusted_for_the_run_by_the_agents_own_flag() {
        let mut trusted = profile();
        trusted.permission = None;
        trusted.hub_env.trust_folder = true;
        let mcp = Path::new("mcp.json");
        let maho = launch_capability_for_agent("maho").expect("maho was probed");
        let args = translate_launch_profile("maho", &trusted, Some(&maho), Some(mcp)).unwrap();
        assert_eq!(args.first().map(String::as_str), Some("--approve"));
        let claude = translate_launch_profile(
            "claude",
            &trusted,
            Some(&capability(["-a", "-b", "-c"])),
            Some(mcp),
        )
        .expect("an agent without a per-run trust flag still starts");
        assert!(!claude.iter().any(|arg| arg == "--approve"), "{claude:?}");
    }

    #[test]
    fn profile_is_refused_without_a_record_or_a_supported_capability() {
        let profile = profile();
        let mcp = Path::new("mcp.json");
        assert_eq!(
            translate_launch_profile("claude", &profile, None, Some(mcp)),
            Err(AGENT_LAUNCH_UNSUPPORTED)
        );
        let mut record = capability(["-a", "-b", "-c"]);
        record.read_only.supported = false;
        assert_eq!(
            translate_launch_profile("claude", &profile, Some(&record), Some(mcp)),
            Err(AGENT_LAUNCH_UNSUPPORTED)
        );
        let mut vault_env = profile;
        vault_env
            .env
            .insert("KEYFERRYX_SOCKET".into(), "stolen".into());
        assert_eq!(
            translate_launch_profile(
                "claude",
                &vault_env,
                Some(&capability(["-a", "-b", "-c"])),
                Some(mcp)
            ),
            Err(AGENT_LAUNCH_UNSUPPORTED)
        );
    }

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
    fn only_the_modes_an_agent_has_are_asked_of_it() {
        assert!(!takes_permission("maho", LaunchPermission::Auto));
        assert!(!takes_permission("maho", LaunchPermission::FullAccess));
        assert!(takes_permission("maho", LaunchPermission::ReadOnly));
        assert!(takes_permission("claude", LaunchPermission::Auto));
        assert!(!takes_permission("codex", LaunchPermission::Auto));
        assert!(takes_permission("codex", LaunchPermission::Supervised));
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
