//! Pure cwd-plausibility and paired-host startup mapping helpers shared by
//! `daemon::session_service` and `src-tauri/src/ipc/terminal.rs`.

use std::path::Path;

use crate::daemon::protocol::TerminalStartup;
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};

/// A session cwd is only meaningful as an absolute path. A probe that captured command output
/// (`cwd|rtd info error: No such file or directory`), a relative leftover, or anything carrying
/// control characters must never be treated as a directory, served to callers, or inherited by
/// another pane's spawn.
pub fn is_plausible_absolute_cwd(path: &Path) -> bool {
    path.is_absolute() && !path.to_string_lossy().chars().any(char::is_control)
}

/// Shape check for a *stored* session cwd that may point at another host (an SSH/paired remote
/// root is a Windows path). Rejects the output-text shapes probes capture (`… error: No such file
/// or directory`) so a poisoned value is never served back to a pane as its cwd.
pub fn is_plausible_session_cwd_text(value: &str) -> bool {
    if value.is_empty() || value.chars().any(char::is_control) || value.contains('|') {
        return false;
    }
    if Path::new(value).is_absolute() || value.starts_with('/') {
        return true;
    }
    // Windows-style absolute paths are not `is_absolute()` when the host is POSIX.
    let bytes = value.as_bytes();
    (bytes.len() >= 3 && bytes[1] == b':' && matches!(bytes[2], b'\\' | b'/'))
        || value.starts_with("\\\\")
}

pub fn paired_resume_startup(
    startup: Option<&TerminalStartup>,
) -> crate::remote::machine_protocol::Startup {
    match startup {
        Some(TerminalStartup::AgentResume {
            agent_type,
            provider_session,
        }) => {
            // The owning daemon resolves its provider store by ID and proves cwd there; never
            // send a desktop-side transcript path as authority for a remote file.
            let mut provider_session = provider_session.clone();
            if crate::terminal::resume_cwd::machine_spawn_admits_agent(agent_type) {
                provider_session.transcript_path = None;
            }
            crate::remote::machine_protocol::Startup::AgentResume {
                agent_type: agent_type.clone(),
                provider_session,
            }
        }
        Some(TerminalStartup::AgentContinue {
            agent_type,
            provider_session,
            mode,
        }) => {
            let mut provider_session = provider_session.clone();
            if crate::terminal::resume_cwd::machine_spawn_admits_agent(agent_type) {
                provider_session.transcript_path = None;
            }
            crate::remote::machine_protocol::Startup::AgentContinue {
                agent_type: agent_type.clone(),
                provider_session,
                mode: *mode,
            }
        }
        _ => crate::remote::machine_protocol::Startup::Shell,
    }
}

/// Converts a desktop `TerminalStartup::AgentLaunch` (`command`, `args`, `account_id`) into a
/// host-validated `machine_protocol::Startup::AgentLaunch` (`agent_type`, `model`, `effort`,
/// `permission_mode`).
///
/// Returns `None` whenever the launch cannot be represented losslessly (custom executable path,
/// unrecognized agent command, custom/unknown CLI flag, or explicit `account_id`), so callers
/// refuse with `UNSUPPORTED` instead of silently dropping user arguments.
pub fn terminal_agent_launch_to_machine_startup(
    command: &str,
    args: &[String],
    account_id: Option<&str>,
) -> Option<crate::remote::machine_protocol::Startup> {
    if account_id.is_some_and(|id| !id.trim().is_empty()) {
        return None;
    }
    let trimmed = command.trim();
    if trimmed.is_empty() || trimmed.contains('/') || trimmed.contains('\\') {
        return None;
    }
    let base = trimmed
        .strip_suffix(".exe")
        .or_else(|| trimmed.strip_suffix(".EXE"))
        .unwrap_or(trimmed);
    let spec = crate::agent_detect::registry::resolve(base)?;
    let agent_type = spec.id;

    let mut model: Option<String> = None;
    let mut effort: Option<String> = None;
    let mut permission_mode: Option<String> = None;
    let mut index = 0usize;
    while index < args.len() {
        let flag = args[index].as_str();
        match (agent_type, flag) {
            (
                "claude" | "codex" | "omo" | "maho" | "opencode" | "cline" | "antigravity"
                | "cursor" | "copilot" | "kimi",
                "--model",
            ) => {
                if model.is_some() || index + 1 >= args.len() {
                    return None;
                }
                model = Some(args[index + 1].clone());
                index += 2;
            }
            ("claude" | "antigravity", "--effort") => {
                if effort.is_some() || index + 1 >= args.len() {
                    return None;
                }
                effort = Some(args[index + 1].clone());
                index += 2;
            }
            ("omo" | "maho" | "cline", "--thinking") => {
                if effort.is_some() || index + 1 >= args.len() {
                    return None;
                }
                effort = Some(args[index + 1].clone());
                index += 2;
            }
            ("codex", "-c") => {
                if effort.is_some() || index + 1 >= args.len() {
                    return None;
                }
                let value = args[index + 1].strip_prefix("model_reasoning_effort=")?;
                effort = Some(value.to_string());
                index += 2;
            }
            ("claude", "--permission-mode") => {
                if permission_mode.is_some() || index + 1 >= args.len() {
                    return None;
                }
                let mapped = match args[index + 1].as_str() {
                    "acceptEdits" => "auto-accept-edits",
                    "auto" => "auto",
                    _ => return None,
                };
                permission_mode = Some(mapped.to_string());
                index += 2;
            }
            ("antigravity", "--mode") => {
                if permission_mode.is_some() || index + 1 >= args.len() {
                    return None;
                }
                let mapped = match args[index + 1].as_str() {
                    "accept-edits" => "auto-accept-edits",
                    "auto" => "auto",
                    _ => return None,
                };
                permission_mode = Some(mapped.to_string());
                index += 2;
            }
            ("claude" | "antigravity", "--dangerously-skip-permissions")
            | ("codex", "--dangerously-bypass-approvals-and-sandbox")
            | ("opencode", "--auto")
            | ("cline" | "cursor" | "kimi", "--yolo") => {
                if permission_mode.is_some() {
                    return None;
                }
                permission_mode = Some("full-access".to_string());
                index += 1;
            }
            ("codex", "-a") => {
                if permission_mode.is_some() || index + 1 >= args.len() {
                    return None;
                }
                if args[index + 1] != "on-request" {
                    return None;
                }
                permission_mode = Some("supervised".to_string());
                index += 2;
            }
            _ => return None,
        }
    }

    // Prove the remote host's `resolve_agent_launch_plan` accepts this exact tuple before sending.
    crate::terminal::launch_startup::resolve_agent_launch_plan(
        agent_type,
        model.as_deref(),
        effort.as_deref(),
        permission_mode.as_deref(),
    )
    .ok()?;

    Some(crate::remote::machine_protocol::Startup::AgentLaunch {
        agent_type: agent_type.to_string(),
        model,
        effort,
        permission_mode,
    })
}

pub fn paired_remote_startup(
    startup: Option<&TerminalStartup>,
) -> Result<crate::remote::machine_protocol::Startup, IpcError> {
    match startup {
        Some(TerminalStartup::AgentLaunch {
            command,
            args,
            account_id,
        }) => terminal_agent_launch_to_machine_startup(command, args, account_id.as_deref())
            .ok_or_else(crate::ssh::projects::unsupported),
        Some(TerminalStartup::SetupCommand { .. }) => Err(crate::ssh::projects::unsupported()),
        other => Ok(paired_resume_startup(other)),
    }
}

/// Maps remote capability/launch refusals on a `Startup::AgentLaunch` create back to structured
/// `IpcErrorCode::Unsupported` so the desktop UI can fall back cleanly to typing in a plain shell.
pub fn map_remote_agent_launch_error(err: IpcError, is_agent_launch: bool) -> IpcError {
    if !is_agent_launch {
        return err;
    }
    let unsupported = matches!(
        &err.code,
        IpcErrorCode::Custom(code)
            if code == "PAIRED_HOST_CAPABILITY_UNAVAILABLE"
                || code == crate::terminal::launch_startup::AGENT_LAUNCH_UNSUPPORTED
    );
    if unsupported {
        let mut mapped = IpcError::new(IpcErrorCode::Unsupported, err.message);
        if let Some(details) = err.details {
            mapped = mapped.with_details(details);
        }
        return mapped;
    }
    err
}
