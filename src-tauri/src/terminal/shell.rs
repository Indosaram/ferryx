// allow: SIZE_OK — Shell resolution and agent resume argv mapping
use crate::daemon::protocol::{
    AgentProviderSession, AgentProviderSessionKey, ContinueMode, TerminalStartup,
};
use portable_pty::CommandBuilder;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AgentResumeError {
    #[error("SSH startup requires daemon workspace resolution")]
    RemoteSshRequiresWorkspace,
    #[error("Unsupported agent type: {0}")]
    UnsupportedAgent(String),
    #[error("The mhc launcher is only valid for sessions it launched")]
    InvalidLauncher,
    #[error("Invalid provider session id: {0}")]
    InvalidSessionId(String),
    #[error(
        "Invalid provider session key for agent {agent}: expected {expected:?}, got {actual:?}"
    )]
    InvalidKey {
        agent: String,
        expected: AgentProviderSessionKey,
        actual: AgentProviderSessionKey,
    },
    #[error("Transcript path is required for agent {0}")]
    MissingTranscriptPath(String),
    #[error("Invalid transcript path: {0}")]
    InvalidTranscriptPath(String),
    #[error("Agent launch command is empty")]
    EmptyLaunchCommand,
    /// Refused with `WORKTREE_SETUP_COMMAND_INVALID`: the daemon re-checks the settings rule.
    #[error("{0}")]
    InvalidSetupCommand(String),
    #[error("AGENT_CONTINUE_UNSUPPORTED")]
    ContinueUnsupported(String),
}

fn has_unsafe_control_chars(s: &str) -> bool {
    s.chars().any(|c| (c as u32) <= 0x1f || (c as u32) == 0x7f)
}

pub fn validate_agent_session_id(id: &str) -> Result<String, AgentResumeError> {
    let trimmed = id.trim();
    if trimmed.is_empty() {
        return Err(AgentResumeError::InvalidSessionId(
            "id cannot be empty".to_string(),
        ));
    }
    if trimmed.len() > 512 {
        return Err(AgentResumeError::InvalidSessionId(
            "id exceeds max length of 512 characters".to_string(),
        ));
    }
    if trimmed.starts_with('-') {
        return Err(AgentResumeError::InvalidSessionId(
            "id cannot start with a dash".to_string(),
        ));
    }
    if trimmed.eq_ignore_ascii_case("latest") {
        return Err(AgentResumeError::InvalidSessionId(
            "id cannot be 'latest'".to_string(),
        ));
    }
    if has_unsafe_control_chars(trimmed) {
        return Err(AgentResumeError::InvalidSessionId(
            "id contains control characters".to_string(),
        ));
    }
    Ok(trimmed.to_string())
}

pub fn validate_transcript_path(path: Option<&str>) -> Result<Option<String>, AgentResumeError> {
    let Some(p) = path else {
        return Ok(None);
    };
    let trimmed = p.trim();
    if trimmed.is_empty() {
        return Err(AgentResumeError::InvalidTranscriptPath(
            "transcript path cannot be empty".to_string(),
        ));
    }
    if trimmed.len() > 4096 {
        return Err(AgentResumeError::InvalidTranscriptPath(
            "transcript path exceeds max length of 4096 characters".to_string(),
        ));
    }
    if trimmed.starts_with('-') {
        return Err(AgentResumeError::InvalidTranscriptPath(
            "transcript path cannot start with a dash".to_string(),
        ));
    }
    if has_unsafe_control_chars(trimmed) {
        return Err(AgentResumeError::InvalidTranscriptPath(
            "transcript path contains control characters".to_string(),
        ));
    }
    let is_absolute = trimmed.starts_with('/')
        || (trimmed.len() >= 3
            && trimmed.as_bytes()[0].is_ascii_alphabetic()
            && trimmed.as_bytes()[1] == b':'
            && matches!(trimmed.as_bytes()[2], b'\\' | b'/'))
        || trimmed.starts_with("\\\\");
    if !is_absolute {
        return Err(AgentResumeError::InvalidTranscriptPath(
            "transcript path must be absolute".to_string(),
        ));
    }
    Ok(Some(trimmed.to_string()))
}

/// Reconciles a stale persisted `agent_type` against an authoritative transcript directory so
/// session recovery cannot wedge with `InvalidLauncher` or invoke the wrong CLI after a pane
/// switches between Claude and native `mhc` (`.omo/agent/sessions`). An `mhc` launcher with an
/// omo-store transcript resolves to `maho`, which owns the `mhc` binary; omo still lists the `mhc`
/// launcher only so a session recorded before the split validates, and both resume through `mhc`
/// (the UI mirror `reconcileResumeAgentType` agrees). Mismatches without matching transcript
/// provenance are left untouched and continue to fail validation.
fn reconcile_resume_agent(
    norm_agent: &str,
    provider_session: &AgentProviderSession,
    validated_transcript: Option<&str>,
) -> String {
    let Some(transcript) = validated_transcript else {
        return norm_agent.to_string();
    };
    let normalized_path = transcript.replace('\\', "/");
    if provider_session.launcher == Some(crate::daemon::protocol::AgentLauncher::Mhc)
        && normalized_path.contains("/.omo/agent/sessions/")
    {
        return "maho".to_string();
    }
    if provider_session.launcher.is_none()
        && matches!(norm_agent, "omo" | "maho")
        && normalized_path.contains("/.claude/projects/")
    {
        return "claude".to_string();
    }
    norm_agent.to_string()
}

pub fn resolve_agent_resume_plan(
    agent_type: &str,
    provider_session: &AgentProviderSession,
) -> Result<ShellCommandPlan, AgentResumeError> {
    let raw_agent = agent_type.trim().to_ascii_lowercase();
    let validated_id = validate_agent_session_id(&provider_session.id)?;
    let validated_transcript =
        validate_transcript_path(provider_session.transcript_path.as_deref())?;
    let norm_agent = reconcile_resume_agent(
        &raw_agent,
        provider_session,
        validated_transcript.as_deref(),
    );
    // A launcher is the wire name of the binary that owns the conversation, so only an agent whose
    // registry entry lists it may carry one (maho for `mhc`, and omo for sessions recorded before
    // the split; the reconcile above already turns an omo-store `mhc` session into maho).
    let launcher_binary = match provider_session.launcher {
        None => None,
        Some(launcher) => {
            let wire = match launcher {
                crate::daemon::protocol::AgentLauncher::Mhc => "mhc",
            };
            Some(
                crate::agent_detect::registry::launch_binary(&norm_agent, wire)
                    .ok_or(AgentResumeError::InvalidLauncher)?,
            )
        }
    };

    let ensure_key = |expected: AgentProviderSessionKey| -> Result<(), AgentResumeError> {
        if provider_session.key != expected {
            Err(AgentResumeError::InvalidKey {
                agent: norm_agent.clone(),
                expected,
                actual: provider_session.key,
            })
        } else {
            Ok(())
        }
    };

    match norm_agent.as_str() {
        "claude" => {
            ensure_key(AgentProviderSessionKey::SessionId)?;
            Ok(ShellCommandPlan {
                program: "claude".to_string(),
                args: vec!["--resume".to_string(), validated_id],
            })
        }
        "codex" => {
            ensure_key(AgentProviderSessionKey::SessionId)?;
            Ok(ShellCommandPlan {
                program: "codex".to_string(),
                args: vec!["resume".to_string(), validated_id],
            })
        }
        "antigravity" => {
            ensure_key(AgentProviderSessionKey::SessionId)?;
            Ok(ShellCommandPlan {
                program: "agy".to_string(),
                args: vec!["--conversation".to_string(), validated_id],
            })
        }
        "opencode" => {
            ensure_key(AgentProviderSessionKey::SessionId)?;
            Ok(ShellCommandPlan {
                program: "opencode".to_string(),
                args: vec!["--session".to_string(), validated_id],
            })
        }
        "pi" => {
            ensure_key(AgentProviderSessionKey::SessionId)?;
            let transcript = validated_transcript
                .ok_or_else(|| AgentResumeError::MissingTranscriptPath("pi".to_string()))?;
            Ok(ShellCommandPlan {
                program: "pi".to_string(),
                args: vec!["--session".to_string(), transcript],
            })
        }
        "prime-agent" => {
            ensure_key(AgentProviderSessionKey::SessionId)?;
            let transcript = validated_transcript.ok_or_else(|| {
                AgentResumeError::MissingTranscriptPath("prime-agent".to_string())
            })?;
            Ok(ShellCommandPlan {
                program: "prime-agent".to_string(),
                args: vec!["--resume".to_string(), transcript],
            })
        }
        "mimo-code" => {
            ensure_key(AgentProviderSessionKey::SessionId)?;
            Ok(ShellCommandPlan {
                program: "mimo".to_string(),
                args: vec!["--session".to_string(), validated_id],
            })
        }
        "droid" => {
            ensure_key(AgentProviderSessionKey::SessionId)?;
            Ok(ShellCommandPlan {
                program: "droid".to_string(),
                args: vec!["--resume".to_string(), validated_id],
            })
        }
        "grok" => {
            ensure_key(AgentProviderSessionKey::SessionId)?;
            Ok(ShellCommandPlan {
                program: "grok".to_string(),
                args: vec!["--resume".to_string(), validated_id],
            })
        }
        "devin" => {
            ensure_key(AgentProviderSessionKey::SessionId)?;
            Ok(ShellCommandPlan {
                program: "devin".to_string(),
                args: vec!["--resume".to_string(), validated_id],
            })
        }
        "omp" => {
            ensure_key(AgentProviderSessionKey::SessionId)?;
            let target = validated_transcript.unwrap_or(validated_id);
            Ok(ShellCommandPlan {
                program: "omp".to_string(),
                args: vec!["--resume".to_string(), target],
            })
        }
        "omo" | "maho" => {
            ensure_key(AgentProviderSessionKey::SessionId)?;
            let resume_plan =
                crate::agent_detect::registry::resume_plan(&norm_agent).map(|(program, args)| {
                    (
                        program.to_string(),
                        args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>(),
                    )
                });
            Ok(ShellCommandPlan {
                // The launcher binary wins, so a maho session resumes `mhc` and an omo session
                // recorded before the split keeps resuming the binary that owns its conversation.
                program: launcher_binary
                    .map(str::to_string)
                    .or_else(|| resume_plan.as_ref().map(|(program, _)| program.clone()))
                    .unwrap_or_else(|| norm_agent.clone()),
                args: resume_plan
                    .map(|(_, args)| args)
                    .unwrap_or_else(|| vec!["--session".to_string()])
                    .into_iter()
                    .chain(std::iter::once(validated_id))
                    .collect(),
            })
        }
        "kimi" => {
            ensure_key(AgentProviderSessionKey::SessionId)?;
            Ok(ShellCommandPlan {
                program: "kimi".to_string(),
                args: vec!["--session".to_string(), validated_id],
            })
        }
        "gjc" => {
            ensure_key(AgentProviderSessionKey::SessionId)?;
            Ok(ShellCommandPlan {
                program: "gjc".to_string(),
                args: vec!["--resume".to_string(), validated_id],
            })
        }
        "copilot" => {
            ensure_key(AgentProviderSessionKey::SessionId)?;
            Ok(ShellCommandPlan {
                program: "copilot".to_string(),
                args: vec!["--resume".to_string(), validated_id],
            })
        }
        "cursor" | "cursor-agent" => {
            ensure_key(AgentProviderSessionKey::SessionId)?;
            Ok(ShellCommandPlan {
                program: "cursor-agent".to_string(),
                args: vec!["--resume".to_string(), validated_id],
            })
        }
        "cline" => {
            ensure_key(AgentProviderSessionKey::SessionId)?;
            Ok(ShellCommandPlan {
                program: "cline".to_string(),
                args: vec!["--id".to_string(), validated_id],
            })
        }
        "crush" => {
            ensure_key(AgentProviderSessionKey::SessionId)?;
            Ok(ShellCommandPlan {
                program: "crush".to_string(),
                args: vec!["--session".to_string(), validated_id],
            })
        }
        #[cfg(all(test, unix))]
        "ferryx-test-agent" => {
            ensure_key(AgentProviderSessionKey::SessionId)?;
            Ok(ShellCommandPlan {
                program: "/bin/cat".to_string(),
                args: Vec::new(),
            })
        }
        unsupported => Err(AgentResumeError::UnsupportedAgent(unsupported.to_string())),
    }
}

/// Host argv for a continuation. There is no client argv parameter: fork and resume are
/// selected from the provider and the validated session id alone.
pub fn resolve_agent_continue_plan(
    agent_type: &str,
    provider_session: &AgentProviderSession,
    mode: ContinueMode,
) -> Result<ShellCommandPlan, AgentResumeError> {
    let norm_agent = agent_type.trim().to_ascii_lowercase();
    match (norm_agent.as_str(), mode) {
        ("claude", ContinueMode::Fork) => {
            let mut plan = resolve_agent_resume_plan(agent_type, provider_session)?;
            plan.args.push("--fork-session".to_string());
            Ok(plan)
        }
        ("codex", ContinueMode::Fork) => {
            let plan = resolve_agent_resume_plan(agent_type, provider_session)?;
            let id = plan.args.into_iter().nth(1).ok_or_else(|| {
                AgentResumeError::InvalidSessionId("codex session id missing".to_string())
            })?;
            Ok(ShellCommandPlan {
                program: "codex".to_string(),
                args: vec!["fork".to_string(), id],
            })
        }
        (_, ContinueMode::Resume) => resolve_agent_resume_plan(agent_type, provider_session),
        (_, ContinueMode::Fork) => Err(AgentResumeError::ContinueUnsupported(norm_agent)),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetPlatform {
    Windows,
    MacOS,
    Linux,
}

impl TargetPlatform {
    pub const CURRENT: TargetPlatform = if cfg!(windows) {
        TargetPlatform::Windows
    } else if cfg!(target_os = "macos") {
        TargetPlatform::MacOS
    } else {
        TargetPlatform::Linux
    };

    #[allow(non_upper_case_globals)]
    pub const Current: TargetPlatform = Self::CURRENT;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellCommandPlan {
    pub program: String,
    pub args: Vec<String>,
}

pub fn resolve_shell_command_pure<P, E>(
    preference: Option<&str>,
    platform: TargetPlatform,
    is_executable_on_path: P,
    get_env: E,
) -> ShellCommandPlan
where
    P: Fn(&str) -> bool,
    E: Fn(&str) -> Option<String>,
{
    let clean_pref = preference
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("default"));

    match platform {
        TargetPlatform::Windows => match clean_pref {
            Some("pwsh") | Some("pwsh.exe") => ShellCommandPlan {
                program: "pwsh.exe".to_string(),
                args: Vec::new(),
            },
            Some("powershell") | Some("powershell.exe") => ShellCommandPlan {
                program: "powershell.exe".to_string(),
                args: Vec::new(),
            },
            Some("cmd") | Some("cmd.exe") => ShellCommandPlan {
                program: "cmd.exe".to_string(),
                args: Vec::new(),
            },
            Some("wsl") | Some("wsl.exe") => ShellCommandPlan {
                program: "wsl.exe".to_string(),
                args: Vec::new(),
            },
            Some(custom) => ShellCommandPlan {
                program: custom.to_string(),
                args: Vec::new(),
            },
            None => {
                let program = if is_executable_on_path("pwsh.exe") || is_executable_on_path("pwsh")
                {
                    "pwsh.exe"
                } else {
                    "powershell.exe"
                };
                ShellCommandPlan {
                    program: program.to_string(),
                    args: Vec::new(),
                }
            }
        },
        TargetPlatform::MacOS => match clean_pref {
            Some(custom) => ShellCommandPlan {
                program: custom.to_string(),
                args: Vec::new(),
            },
            None => {
                let program = get_env("SHELL")
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "/bin/zsh".to_string());
                ShellCommandPlan {
                    program,
                    // Login shells source ~/.zprofile, where Homebrew's brew shellenv and
                    // similar PATH setup live. Without this, GUI-launched daemons pass a
                    // minimal PATH and panes lose /opt/homebrew/bin entirely (starship,
                    // brew, etc. "command not found"). Matches Ghostty's login default.
                    args: vec!["-l".to_string()],
                }
            }
        },
        TargetPlatform::Linux => match clean_pref {
            Some(custom) => ShellCommandPlan {
                program: custom.to_string(),
                args: Vec::new(),
            },
            None => {
                let program = resolve_linux_default_shell(
                    get_env("SHELL"),
                    |path: &str| std::path::Path::new(path).exists(),
                    |exe: &str| is_executable_on_path(exe),
                );
                ShellCommandPlan {
                    program,
                    args: vec!["-l".to_string()],
                }
            }
        },
    }
}

/// Linux has no guaranteed login shell. `SHELL` wins when the user set it, but a
/// headless (systemd-launched) gateway has none, and Alpine/busybox, NixOS and
/// minimal container images ship no bash at all - spawning a nonexistent
/// `/bin/bash` fails the pane outright. Prefer `/bin/bash` only when it really
/// exists, then `/bin/sh`, then `sh` resolved through PATH at exec time. Mirrors
/// the remote-helper fallback in `ferryx_scope::ssh::helper`.
fn resolve_linux_default_shell<P, X>(shell_env: Option<String>, exists: X, is_on_path: P) -> String
where
    P: Fn(&str) -> bool,
    X: Fn(&str) -> bool,
{
    if let Some(shell) = shell_env
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        return shell;
    }
    if exists("/bin/bash") {
        return "/bin/bash".to_string();
    }
    if exists("/bin/sh") {
        return "/bin/sh".to_string();
    }
    if is_on_path("sh") {
        return "sh".to_string();
    }
    "sh".to_string()
}

#[cfg(test)]
type PathDiscovery = std::sync::Arc<dyn Fn() -> Vec<std::path::PathBuf> + Send + Sync>;
#[cfg(test)]
thread_local! {
    static PATH_DISCOVERY: std::cell::RefCell<Option<PathDiscovery>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn with_path_discovery<T>(discovery: PathDiscovery, work: impl FnOnce() -> T) -> T {
    struct Restore(Option<PathDiscovery>);
    impl Drop for Restore {
        fn drop(&mut self) {
            PATH_DISCOVERY.with(|slot| *slot.borrow_mut() = self.0.take());
        }
    }
    let _restore = Restore(PATH_DISCOVERY.with(|slot| slot.replace(Some(discovery))));
    work()
}

pub(crate) fn legacy_search_paths() -> Vec<std::path::PathBuf> {
    #[cfg(test)]
    if let Some(discovery) = PATH_DISCOVERY.with(|slot| slot.borrow().clone()) {
        return discovery();
    }
    // `search_paths()` now hands out the process-wide slice instead of cloning it on every call;
    // this legacy `Vec`-returning wrapper is the one place that still needs an owned copy.
    crate::ipc::agents::search_paths().to_vec()
}

fn is_on_path(exe: &str) -> bool {
    let search_paths = legacy_search_paths();
    if search_paths.iter().any(|dir| dir.join(exe).is_file()) {
        return true;
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let full = dir.join(exe);
            if full.is_file() {
                return true;
            }
        }
    }
    false
}

/// Reliable ordinary shells never consult the legacy login-shell PATH cache.
/// Lookup uses the command's inherited environment, including Windows PATHEXT.
#[cfg(test)]
pub(crate) fn resolve_ordinary_shell_command(
    preference: Option<&str>,
) -> Result<CommandBuilder, crate::terminal::PtyError> {
    let environment = CommandBuilder::new("");
    ordinary_shell_command_with_env(preference, TargetPlatform::CURRENT, |key| {
        environment.get_env(key).map(std::ffi::OsStr::to_os_string)
    })
}

#[cfg(test)]
fn ordinary_shell_command_with_env<E>(
    preference: Option<&str>,
    platform: TargetPlatform,
    get_env: E,
) -> Result<CommandBuilder, crate::terminal::PtyError>
where
    E: Fn(&str) -> Option<std::ffi::OsString>,
{
    let paths: Vec<_> = get_env("PATH")
        .map(|value| std::env::split_paths(&value).collect())
        .unwrap_or_default();
    let extensions = get_env("PATHEXT");
    let lookup =
        |program: &str| inherited_executable(program, &paths, extensions.as_deref(), platform);
    let plan = resolve_shell_command_pure(
        preference,
        platform,
        |program| lookup(program).is_some(),
        |key| get_env(key).and_then(|value| value.into_string().ok()),
    );
    let program = if plan.program.contains('/') || plan.program.contains('\\') {
        std::path::PathBuf::from(&plan.program)
    } else {
        lookup(&plan.program).ok_or_else(|| {
            crate::terminal::PtyError::SpawnError(format!(
                "Shell '{}' was not found in inherited PATH; configure an absolute path",
                plan.program
            ))
        })?
    };
    let mut command = CommandBuilder::new(program);
    command.args(&plan.args);
    Ok(command)
}

#[cfg(test)]
fn inherited_executable(
    program: &str,
    paths: &[std::path::PathBuf],
    pathext: Option<&std::ffi::OsStr>,
    platform: TargetPlatform,
) -> Option<std::path::PathBuf> {
    let extensions: Vec<_> = match platform {
        TargetPlatform::Windows => pathext
            .and_then(std::ffi::OsStr::to_str)
            .unwrap_or(".COM;.EXE;.BAT;.CMD")
            .split(';')
            .filter(|extension| !extension.is_empty())
            .collect(),
        TargetPlatform::MacOS | TargetPlatform::Linux => Vec::new(),
    };
    for dir in paths {
        let candidate = dir.join(program);
        if inherited_candidate_is_executable(&candidate, platform) {
            return Some(candidate);
        }
        if std::path::Path::new(program).extension().is_none() {
            for extension in &extensions {
                let candidate = dir.join(format!("{program}{extension}"));
                if inherited_candidate_is_executable(&candidate, platform) {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

#[cfg(test)]
fn inherited_candidate_is_executable(path: &std::path::Path, platform: TargetPlatform) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if platform != TargetPlatform::Windows {
            return std::fs::metadata(path)
                .map(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
                .unwrap_or(false);
        }
    }
    #[cfg(not(unix))]
    let _ = platform;
    path.is_file()
}

pub fn resolve_startup_command_pure<P, E>(
    preference: Option<&str>,
    startup: Option<&TerminalStartup>,
    platform: TargetPlatform,
    is_executable_on_path: P,
    get_env: E,
) -> Result<ShellCommandPlan, AgentResumeError>
where
    P: Fn(&str) -> bool,
    E: Fn(&str) -> Option<String>,
{
    match startup {
        Some(TerminalStartup::RemoteSsh { .. }) | Some(TerminalStartup::PairedDaemon { .. }) => {
            Err(AgentResumeError::RemoteSshRequiresWorkspace)
        }
        Some(TerminalStartup::AgentResume {
            agent_type,
            provider_session,
        }) => resolve_agent_resume_plan(agent_type, provider_session),
        Some(TerminalStartup::AgentContinue {
            agent_type,
            provider_session,
            mode,
        }) => resolve_agent_continue_plan(agent_type, provider_session, *mode),
        Some(TerminalStartup::AgentLaunch { command, args, .. }) => {
            if command.trim().is_empty() {
                return Err(AgentResumeError::EmptyLaunchCommand);
            }
            Ok(ShellCommandPlan {
                program: command.trim().to_string(),
                args: args.clone(),
            })
        }
        Some(TerminalStartup::SetupCommand { command }) => {
            crate::worktree::naming::validate_setup_command(command)
                .map_err(|error| AgentResumeError::InvalidSetupCommand(error.reason))?;
            let shell =
                resolve_shell_command_pure(preference, platform, &is_executable_on_path, &get_env);
            Ok(setup_command_plan(
                command,
                shell,
                platform,
                &is_executable_on_path,
            ))
        }
        None => Ok(resolve_shell_command_pure(
            preference,
            platform,
            is_executable_on_path,
            get_env,
        )),
    }
}

pub fn resolve_startup_command(
    preference: Option<&str>,
    startup: Option<&TerminalStartup>,
) -> Result<CommandBuilder, AgentResumeError> {
    let mut plan = resolve_startup_command_pure(
        preference,
        startup,
        TargetPlatform::CURRENT,
        is_on_path,
        |var| std::env::var(var).ok(),
    )?;
    if let Some(
        TerminalStartup::AgentResume { .. }
        | TerminalStartup::AgentContinue { .. }
        | TerminalStartup::AgentLaunch { .. },
    ) = startup
    {
        if !plan.program.contains('/') && !plan.program.contains('\\') {
            if let Some(resolved) =
                crate::ipc::agents::resolve_binary(&plan.program, &legacy_search_paths())
            {
                plan.program = resolved.to_string_lossy().to_string();
            }
        }
        let return_shell =
            resolve_shell_command_pure(preference, TargetPlatform::CURRENT, is_on_path, |var| {
                std::env::var(var).ok()
            });
        plan = wrap_agent_with_return_shell(plan, return_shell, TargetPlatform::CURRENT, |path| {
            std::path::Path::new(path).exists()
        });
    } else if !plan.program.contains('/') && !plan.program.contains('\\') {
        if let Some(resolved) =
            crate::ipc::agents::resolve_binary(&plan.program, &legacy_search_paths())
        {
            plan.program = resolved.to_string_lossy().to_string();
        }
    }
    let mut cmd = CommandBuilder::new(&plan.program);
    for arg in &plan.args {
        cmd.arg(arg);
    }
    Ok(cmd)
}

/// Run a repository's worktree setup command as the pane's first program and leave the pane in
/// the user's shell (`shell`) when it ends.
///
/// macOS/Linux: `/bin/sh -c <command>`, wrapped exactly like an agent launch.
///
/// Windows: the setup always runs in its own child PowerShell (`-NoProfile -NoLogo
/// -EncodedCommand`), so `exit N`, `Set-Location` or `$env:` changes end with that child and never
/// reach the user's shell, which starts in the spawn directory with the daemon's environment, as
/// on Unix. The command travels as base64 and is parsed only when it runs, so no quote or `&&` is
/// re-parsed by the Windows command-line builder and a parse error is printed, not fatal.
///
/// - The user's shell is a PowerShell (by name or path): that exact program, with its args, is
///   the pane's shell (`-NoExit`) and the setup child runs the same executable.
/// - Any other shell (cmd.exe, wsl.exe, a custom one): the PowerShell the default-shell logic
///   prefers (pwsh.exe when installed, else powershell.exe) launches the child and then the
///   user's shell. It runs with `-NoExit` and a `prompt` that starts the user's shell if the
///   script did not, so a Ctrl+C that stops the launcher script still ends in the user's shell;
///   the launcher exits with that shell's exit code.
pub fn setup_command_plan<P>(
    command: &str,
    shell: ShellCommandPlan,
    platform: TargetPlatform,
    is_executable_on_path: P,
) -> ShellCommandPlan
where
    P: Fn(&str) -> bool,
{
    match platform {
        TargetPlatform::MacOS | TargetPlatform::Linux => wrap_agent_with_return_shell(
            ShellCommandPlan {
                program: "/bin/sh".to_string(),
                args: vec!["-c".to_string(), command.to_string()],
            },
            shell,
            platform,
            // `/bin/sh` runs the command itself, so the wrapper never needs a fallback.
            |_| true,
        ),
        TargetPlatform::Windows => {
            let user_shell_is_powershell = matches!(
                windows_executable_name(&shell.program).as_str(),
                "pwsh" | "powershell"
            );
            let (program, mut args) = if user_shell_is_powershell {
                (shell.program.clone(), shell.args.clone())
            } else {
                let launcher = resolve_shell_command_pure(
                    None,
                    TargetPlatform::Windows,
                    is_executable_on_path,
                    |_| None,
                )
                .program;
                (launcher, vec!["-NoProfile".to_string()])
            };
            let child = format!(
                "& {} -NoProfile -NoLogo -EncodedCommand {}",
                powershell_single_quote(&program),
                powershell_encoded_command(&setup_child_script(command))
            );
            let script = if user_shell_is_powershell {
                child
            } else {
                let arguments: Vec<String> = shell
                    .args
                    .iter()
                    .map(|arg| windows_quote_arg(arg))
                    .collect();
                // The shell is started with Process.Start, not `&`: inside `prompt` a native
                // command's output would be captured as the prompt text, and a blocking
                // WaitForExit cannot be cut short by a Ctrl+C meant for the user's shell.
                format!(
                    "$global:ferryxShellStarted = $false\n\
                     function global:ferryxStartShell {{ $global:ferryxShellStarted = $true; $info = [Diagnostics.ProcessStartInfo]::new({}, {}); $info.UseShellExecute = $false; $shell = [Diagnostics.Process]::Start($info); $shell.WaitForExit(); [Environment]::Exit($shell.ExitCode) }}\n\
                     function global:prompt {{ if (-not $global:ferryxShellStarted) {{ ferryxStartShell }}; [Environment]::Exit(0) }}\n\
                     {child}\n\
                     ferryxStartShell",
                    powershell_single_quote(&shell.program),
                    powershell_single_quote(&arguments.join(" ")),
                )
            };
            args.extend([
                "-NoLogo".to_string(),
                "-NoExit".to_string(),
                "-EncodedCommand".to_string(),
                powershell_encoded_command(&script),
            ]);
            ShellCommandPlan { program, args }
        }
    }
}

/// The script of the setup's own PowerShell process: the user's command, carried as UTF-8 base64
/// and parsed when it runs, so a parse error is printed like any other error.
fn setup_child_script(command: &str) -> String {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    format!(
        "try {{ . ([scriptblock]::Create([Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{}')))) }} catch {{ $_ | Out-Host; exit 1 }}",
        STANDARD.encode(command.as_bytes())
    )
}

/// One argument quoted for a Windows command line the way `CommandLineToArgvW` splits it.
fn windows_quote_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '\n', '\x0b', '"']) {
        return arg.to_string();
    }
    let mut quoted = String::from('"');
    let mut backslashes = 0;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                quoted.push_str(&"\\".repeat(backslashes * 2 + 1));
                quoted.push('"');
                backslashes = 0;
            }
            _ => {
                quoted.push_str(&"\\".repeat(backslashes));
                quoted.push(ch);
                backslashes = 0;
            }
        }
    }
    quoted.push_str(&"\\".repeat(backslashes * 2));
    quoted.push('"');
    quoted
}

/// `-EncodedCommand` takes base64 of the script's UTF-16LE bytes.
pub fn powershell_encoded_command(script: &str) -> String {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let bytes: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    STANDARD.encode(bytes)
}

/// A PowerShell single-quoted literal. PowerShell also ends a single-quoted string at the
/// typographic single quotes, so every one of them is doubled too.
fn powershell_single_quote(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('\'');
    for ch in value.chars() {
        if matches!(ch, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}') {
            quoted.push(ch);
        }
        quoted.push(ch);
    }
    quoted.push('\'');
    quoted
}

/// `C:\Program Files\PowerShell\7\pwsh.exe` and `pwsh` both name `pwsh`.
fn windows_executable_name(program: &str) -> String {
    let name = program
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    name.strip_suffix(".exe")
        .map(str::to_string)
        .unwrap_or(name)
}

/// POSIX wrapper that runs a resumed agent and then replaces itself with the user's shell.
///
/// `$1` is the return shell, `$2` is non-empty when that shell must start as a login shell, and
/// the rest is the agent argv, passed as positional parameters so no argument is ever re-parsed.
/// `trap : INT QUIT` keeps the wrapper alive when Ctrl+C reaches the whole foreground process
/// group; a caught (not ignored) signal is reset to its default in the agent, so the agent still
/// receives Ctrl+C normally.
const POSIX_RETURN_SHELL_SCRIPT: &str = r#"shell="$1"; login="$2"; shift 2; trap : INT QUIT; "$@"; trap - INT QUIT; if [ -n "$login" ]; then exec "$shell" -l; fi; exec "$shell""#;

/// Run a resumed agent so that quitting it (Ctrl+C, `/quit`) lands the pane in a shell in the same
/// directory, exactly like an agent the user typed at a prompt, instead of ending the PTY.
///
/// Platforms or shells without a safe wrapper keep the direct agent launch.
pub fn wrap_agent_with_return_shell<X>(
    agent: ShellCommandPlan,
    shell: ShellCommandPlan,
    platform: TargetPlatform,
    exists: X,
) -> ShellCommandPlan
where
    X: Fn(&str) -> bool,
{
    match platform {
        TargetPlatform::MacOS | TargetPlatform::Linux => {
            if !exists("/bin/sh") {
                return agent;
            }
            let login = if shell.args.iter().any(|arg| arg == "-l") {
                "1"
            } else {
                ""
            };
            let mut args = vec![
                "-c".to_string(),
                POSIX_RETURN_SHELL_SCRIPT.to_string(),
                "ferryx-agent".to_string(),
                shell.program,
                login.to_string(),
                agent.program,
            ];
            args.extend(agent.args);
            ShellCommandPlan {
                program: "/bin/sh".to_string(),
                args,
            }
        }
        TargetPlatform::Windows => {
            let name = shell
                .program
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            let is_powershell = matches!(
                name.as_str(),
                "pwsh" | "pwsh.exe" | "powershell" | "powershell.exe"
            );
            // A double quote would be re-escaped by the Windows command-line builder, which
            // PowerShell's -Command parser does not reliably undo; keep the direct launch then.
            let has_quote = std::iter::once(&agent.program)
                .chain(agent.args.iter())
                .any(|value| value.contains('"'));
            if !is_powershell || has_quote {
                return agent;
            }
            let quote = |value: &str| format!("'{}'", value.replace('\'', "''"));
            let mut command = format!("& {}", quote(&agent.program));
            for arg in &agent.args {
                command.push(' ');
                command.push_str(&quote(arg));
            }
            let mut args = shell.args;
            args.extend([
                "-NoLogo".to_string(),
                "-NoExit".to_string(),
                "-Command".to_string(),
                command,
            ]);
            ShellCommandPlan {
                program: shell.program,
                args,
            }
        }
    }
}

pub fn remote_agent_resume_plan(
    agent: ShellCommandPlan,
    environment: &crate::ssh::runtime::RemoteEnvironment,
) -> ShellCommandPlan {
    use crate::ssh::runtime::RemotePlatform;
    match environment.platform {
        RemotePlatform::Posix => {
            // Resolve the login shell on the remote machine, not on the desktop. Agent arguments
            // remain positional parameters even when they contain whitespace or shell syntax.
            let mut args = vec![
                "-lc".into(),
                r#"trap : INT QUIT; "$@"; trap - INT QUIT; exec "${SHELL:-/bin/sh}" -l"#.into(),
                "ferryx-resume".into(),
                agent.program,
            ];
            args.extend(agent.args);
            ShellCommandPlan {
                program: "/bin/sh".into(),
                args,
            }
        }
        RemotePlatform::Windows => wrap_agent_with_return_shell(
            agent,
            ShellCommandPlan {
                program: environment.executor.program().into(),
                args: Vec::new(),
            },
            TargetPlatform::Windows,
            |_| true,
        ),
    }
}

pub fn resolve_shell_command(preference: Option<&str>) -> CommandBuilder {
    let plan = resolve_shell_command_pure(preference, TargetPlatform::CURRENT, is_on_path, |var| {
        std::env::var(var).ok()
    });
    let mut cmd = CommandBuilder::new(&plan.program);
    for arg in &plan.args {
        cmd.arg(arg);
    }
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_resume_keeps_agent_arguments_out_of_shell_source() {
        use crate::ssh::runtime::{RemoteEnvironment, RemoteExecutor, RemotePlatform};
        let environment = RemoteEnvironment {
            os: None,
            platform: RemotePlatform::Posix,
            executor: RemoteExecutor::Sh,
            version: String::new(),
            home: "/remote".into(),
            temp: "/tmp".into(),
            git: true,
        };
        let argument = "conversation with spaces; $(false)";
        let plan = remote_agent_resume_plan(
            ShellCommandPlan {
                program: "mhc".into(),
                args: vec!["--session".into(), argument.into()],
            },
            &environment,
        );
        assert_eq!(plan.program, "/bin/sh");
        assert_eq!(&plan.args[3..], &["mhc", "--session", argument]);
        assert!(!plan.args[1].contains(argument));
    }

    #[test]
    fn remote_resume_windows_uses_remote_powershell_and_returns_to_prompt() {
        use crate::ssh::runtime::{RemoteEnvironment, RemoteExecutor, RemotePlatform};
        let environment = RemoteEnvironment {
            os: None,
            platform: RemotePlatform::Windows,
            executor: RemoteExecutor::Powershell,
            version: String::new(),
            home: "C:/Users/test".into(),
            temp: "C:/Temp".into(),
            git: true,
        };
        let plan = remote_agent_resume_plan(
            ShellCommandPlan {
                program: "mhc".into(),
                args: vec!["--session".into(), "a'b".into()],
            },
            &environment,
        );
        assert_eq!(plan.program, "powershell.exe");
        assert!(plan.args.iter().any(|arg| arg == "-NoExit"));
        assert_eq!(plan.args.last().unwrap(), "& 'mhc' '--session' 'a''b'");
    }

    #[test]
    fn preparation_ordinary_shell_inherited_path_and_arguments() {
        let root = tempfile::tempdir().unwrap();
        let executable = root.path().join("custom-shell");
        std::fs::write(&executable, b"").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let path = std::env::join_paths([root.path()]).unwrap();
        let command =
            ordinary_shell_command_with_env(Some("custom-shell"), TargetPlatform::Linux, |key| {
                (key == "PATH").then(|| path.clone())
            })
            .unwrap();
        assert_eq!(command.get_argv(), &[executable.into_os_string()]);
        let login = ordinary_shell_command_with_env(None, TargetPlatform::MacOS, |key| {
            (key == "SHELL").then(|| std::ffi::OsString::from("/custom/login-shell"))
        })
        .unwrap();
        assert_eq!(login.get_argv(), &["/custom/login-shell", "-l"]);
        let missing =
            ordinary_shell_command_with_env(Some("missing-shell"), TargetPlatform::Linux, |_| None);
        assert!(matches!(
            missing,
            Err(crate::terminal::PtyError::SpawnError(_))
        ));
    }

    #[test]
    fn preparation_ordinary_shell_windows_pathext_and_default() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("pwsh.exe"), b"").unwrap();
        std::fs::write(root.path().join("custom.CMD"), b"").unwrap();
        let path = std::env::join_paths([root.path()]).unwrap();
        // The environment lookup is written inline at each call site: a closure stored in a local
        // binding is not inferred as higher-ranked over its `&str` key, so it cannot satisfy the
        // `Fn(&str)` bound ("implementation of `Fn` is not general enough").
        let default =
            ordinary_shell_command_with_env(None, TargetPlatform::Windows, |key| match key {
                "PATH" => Some(path.clone()),
                "PATHEXT" => Some(std::ffi::OsString::from(".CMD;.EXE")),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            default.get_argv(),
            &[root.path().join("pwsh.exe").into_os_string()]
        );
        let custom = ordinary_shell_command_with_env(
            Some("custom"),
            TargetPlatform::Windows,
            |key| match key {
                "PATH" => Some(path.clone()),
                "PATHEXT" => Some(std::ffi::OsString::from(".CMD;.EXE")),
                _ => None,
            },
        )
        .unwrap();
        assert_eq!(
            custom.get_argv(),
            &[root.path().join("custom.CMD").into_os_string()]
        );
    }

    #[cfg(unix)]
    #[test]
    fn preparation_inherited_path_skips_non_executable_shadow() {
        use std::os::unix::fs::PermissionsExt;
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        for (root, mode) in [(first.path(), 0o600), (second.path(), 0o700)] {
            let executable = root.join("custom-shell");
            std::fs::write(&executable, b"").unwrap();
            std::fs::set_permissions(executable, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        let resolved = inherited_executable(
            "custom-shell",
            &[first.path().to_owned(), second.path().to_owned()],
            None,
            TargetPlatform::Linux,
        );
        assert_eq!(resolved, Some(second.path().join("custom-shell")));
    }

    #[test]
    fn test_windows_default_pwsh_present() {
        let plan = resolve_shell_command_pure(
            None,
            TargetPlatform::Windows,
            |exe| exe == "pwsh.exe",
            |_| None,
        );
        assert_eq!(
            plan,
            ShellCommandPlan {
                program: "pwsh.exe".to_string(),
                args: vec![],
            }
        );
    }

    #[test]
    fn test_windows_default_pwsh_absent() {
        let plan = resolve_shell_command_pure(None, TargetPlatform::Windows, |_| false, |_| None);
        assert_eq!(
            plan,
            ShellCommandPlan {
                program: "powershell.exe".to_string(),
                args: vec![],
            }
        );
    }

    #[test]
    fn test_windows_explicit_choices() {
        for (pref, expected) in [
            ("pwsh", "pwsh.exe"),
            ("powershell", "powershell.exe"),
            ("cmd", "cmd.exe"),
            ("wsl", "wsl.exe"),
        ] {
            let plan = resolve_shell_command_pure(
                Some(pref),
                TargetPlatform::Windows,
                |_| false,
                |_| None,
            );
            assert_eq!(
                plan,
                ShellCommandPlan {
                    program: expected.to_string(),
                    args: vec![],
                },
                "failed for preference: {}",
                pref
            );
        }
    }

    #[test]
    fn test_custom_path_passthrough() {
        let custom_win = "C:\\Tools\\nu.exe";
        let plan_win = resolve_shell_command_pure(
            Some(custom_win),
            TargetPlatform::Windows,
            |_| false,
            |_| None,
        );
        assert_eq!(
            plan_win,
            ShellCommandPlan {
                program: custom_win.to_string(),
                args: vec![],
            }
        );

        let custom_unix = "/usr/local/bin/fish";
        let plan_mac = resolve_shell_command_pure(
            Some(custom_unix),
            TargetPlatform::MacOS,
            |_| false,
            |_| None,
        );
        assert_eq!(
            plan_mac,
            ShellCommandPlan {
                program: custom_unix.to_string(),
                args: vec![],
            }
        );
    }

    #[test]
    fn test_macos_default_with_shell_env() {
        let plan = resolve_shell_command_pure(
            None,
            TargetPlatform::MacOS,
            |_| false,
            |var| {
                if var == "SHELL" {
                    Some("/opt/homebrew/bin/fish".to_string())
                } else {
                    None
                }
            },
        );
        assert_eq!(
            plan,
            ShellCommandPlan {
                program: "/opt/homebrew/bin/fish".to_string(),
                args: vec!["-l".to_string()],
            }
        );
    }

    #[test]
    fn test_macos_default_without_shell_env() {
        let plan = resolve_shell_command_pure(None, TargetPlatform::MacOS, |_| false, |_| None);
        assert_eq!(
            plan,
            ShellCommandPlan {
                program: "/bin/zsh".to_string(),
                args: vec!["-l".to_string()],
            }
        );
    }

    #[test]
    fn test_custom_shell_keeps_no_login_flag() {
        let plan = resolve_shell_command_pure(
            Some("/usr/local/bin/nu"),
            TargetPlatform::MacOS,
            |_| true,
            |_| None,
        );
        assert_eq!(
            plan,
            ShellCommandPlan {
                program: "/usr/local/bin/nu".to_string(),
                args: vec![],
            }
        );
    }

    #[test]
    fn test_linux_default() {
        let with_env = resolve_shell_command_pure(
            None,
            TargetPlatform::Linux,
            |_| false,
            |var| {
                if var == "SHELL" {
                    Some("/bin/zsh".into())
                } else {
                    None
                }
            },
        );
        assert_eq!(
            with_env,
            ShellCommandPlan {
                program: "/bin/zsh".to_string(),
                args: vec!["-l".to_string()],
            }
        );

        let without_env =
            resolve_shell_command_pure(None, TargetPlatform::Linux, |_| false, |_| None);
        let expected_program = if std::path::Path::new("/bin/bash").exists() {
            "/bin/bash"
        } else if std::path::Path::new("/bin/sh").exists() {
            "/bin/sh"
        } else {
            "sh"
        };
        assert_eq!(
            without_env,
            ShellCommandPlan {
                program: expected_program.to_string(),
                args: vec!["-l".to_string()],
            }
        );
    }

    #[test]
    fn test_linux_default_shell_uses_existing_bash() {
        let program =
            resolve_linux_default_shell(None, |path: &str| path == "/bin/bash", |_: &str| false);
        assert_eq!(program, "/bin/bash");
    }

    #[test]
    fn test_linux_default_shell_falls_back_when_bash_missing() {
        // Alpine/busybox, NixOS and minimal container images: no /bin/bash.
        let with_sh =
            resolve_linux_default_shell(None, |path: &str| path == "/bin/sh", |_: &str| false);
        assert_eq!(with_sh, "/bin/sh");

        // `/bin/sh` is absent but `sh` resolves through PATH: return the bare
        // name so exec resolves it, rather than a path that does not exist.
        let via_path = resolve_linux_default_shell(None, |_: &str| false, |exe: &str| exe == "sh");
        assert_eq!(via_path, "sh");

        // Nothing found anywhere: keep a bare `sh` for exec-time resolution.
        let last_resort = resolve_linux_default_shell(None, |_: &str| false, |_: &str| false);
        assert_eq!(last_resort, "sh");
    }

    #[test]
    fn test_linux_default_shell_prefers_shell_env_over_fallbacks() {
        let from_env = resolve_linux_default_shell(
            Some("  /usr/bin/fish\n".to_string()),
            |_: &str| true,
            |_: &str| true,
        );
        assert_eq!(from_env, "/usr/bin/fish");

        let blank_env =
            resolve_linux_default_shell(Some("   ".to_string()), |_: &str| false, |_: &str| false);
        assert_eq!(blank_env, "sh");
    }

    #[test]
    fn test_empty_and_whitespace_preference_treated_as_default() {
        for pref in [
            Some(""),
            Some("   "),
            Some("\t\n"),
            Some("default"),
            Some("DEFAULT"),
        ] {
            let plan_mac =
                resolve_shell_command_pure(pref, TargetPlatform::MacOS, |_| false, |_| None);
            assert_eq!(
                plan_mac,
                ShellCommandPlan {
                    program: "/bin/zsh".to_string(),
                    args: vec!["-l".to_string()],
                },
                "failed for macos pref: {:?}",
                pref
            );

            let plan_win = resolve_shell_command_pure(
                pref,
                TargetPlatform::Windows,
                |exe| exe == "pwsh.exe",
                |_| None,
            );
            assert_eq!(
                plan_win,
                ShellCommandPlan {
                    program: "pwsh.exe".to_string(),
                    args: vec![],
                },
                "failed for windows pref: {:?}",
                pref
            );
        }
    }

    #[test]
    fn test_resolve_agent_resume_all_supported_mappings() {
        let cases = [
            (
                "claude",
                AgentProviderSessionKey::SessionId,
                "sess-1",
                None,
                "claude",
                vec!["--resume", "sess-1"],
            ),
            (
                "codex",
                AgentProviderSessionKey::SessionId,
                "sess-2",
                None,
                "codex",
                vec!["resume", "sess-2"],
            ),
            (
                "antigravity",
                AgentProviderSessionKey::SessionId,
                "conv-4",
                None,
                "agy",
                vec!["--conversation", "conv-4"],
            ),
            (
                "opencode",
                AgentProviderSessionKey::SessionId,
                "sess-5",
                None,
                "opencode",
                vec!["--session", "sess-5"],
            ),
            (
                "pi",
                AgentProviderSessionKey::SessionId,
                "sess-6",
                Some("/path/to/pi.json"),
                "pi",
                vec!["--session", "/path/to/pi.json"],
            ),
            (
                "prime-agent",
                AgentProviderSessionKey::SessionId,
                "sess-7",
                Some("/path/to/prime.json"),
                "prime-agent",
                vec!["--resume", "/path/to/prime.json"],
            ),
            (
                "mimo-code",
                AgentProviderSessionKey::SessionId,
                "sess-8",
                None,
                "mimo",
                vec!["--session", "sess-8"],
            ),
            (
                "droid",
                AgentProviderSessionKey::SessionId,
                "sess-9",
                None,
                "droid",
                vec!["--resume", "sess-9"],
            ),
            (
                "grok",
                AgentProviderSessionKey::SessionId,
                "sess-10",
                None,
                "grok",
                vec!["--resume", "sess-10"],
            ),
            (
                "devin",
                AgentProviderSessionKey::SessionId,
                "sess-11",
                None,
                "devin",
                vec!["--resume", "sess-11"],
            ),
            (
                "omp",
                AgentProviderSessionKey::SessionId,
                "sess-12",
                None,
                "omp",
                vec!["--resume", "sess-12"],
            ),
            (
                "omp",
                AgentProviderSessionKey::SessionId,
                "sess-12",
                Some("/custom/omp.json"),
                "omp",
                vec!["--resume", "/custom/omp.json"],
            ),
            (
                "omo",
                AgentProviderSessionKey::SessionId,
                "sess-13",
                None,
                "omo",
                vec!["--session", "sess-13"],
            ),
            (
                "kimi",
                AgentProviderSessionKey::SessionId,
                "sess-14",
                None,
                "kimi",
                vec!["--session", "sess-14"],
            ),
            (
                "gjc",
                AgentProviderSessionKey::SessionId,
                "1f9d2a6b9c0d1234",
                None,
                "gjc",
                vec!["--resume", "1f9d2a6b9c0d1234"],
            ),
            (
                "copilot",
                AgentProviderSessionKey::SessionId,
                "sess-15",
                None,
                "copilot",
                vec!["--resume", "sess-15"],
            ),
            (
                "cursor",
                AgentProviderSessionKey::SessionId,
                "sess-16",
                None,
                "cursor-agent",
                vec!["--resume", "sess-16"],
            ),
            (
                "cursor-agent",
                AgentProviderSessionKey::SessionId,
                "sess-17",
                None,
                "cursor-agent",
                vec!["--resume", "sess-17"],
            ),
            // Measured: `cline --id 1792653340197_ys4yu` reopened the session (local-3.md).
            (
                "cline",
                AgentProviderSessionKey::SessionId,
                "1792653340197_ys4yu",
                None,
                "cline",
                vec!["--id", "1792653340197_ys4yu"],
            ),
            // Measured: `crush --session 7f7fbfa62dd136ec` reopened the session; the hook and
            // herdr id is the UUID form, which `--session` also accepts (remote-crush.md).
            (
                "crush",
                AgentProviderSessionKey::SessionId,
                "3df112d9-e56f-4f69-b8bb-c58b5d580e89",
                None,
                "crush",
                vec!["--session", "3df112d9-e56f-4f69-b8bb-c58b5d580e89"],
            ),
        ];

        for (agent, key, id, transcript, expected_bin, expected_args) in cases {
            let session = AgentProviderSession {
                launcher: None,
                key,
                id: id.to_string(),
                transcript_path: transcript.map(|s| s.to_string()),
            };
            let plan = resolve_agent_resume_plan(agent, &session)
                .unwrap_or_else(|err| panic!("Failed to resolve {agent}: {err}"));
            assert_eq!(plan.program, expected_bin, "binary mismatch for {agent}");
            let expected_args_owned: Vec<String> =
                expected_args.into_iter().map(|s| s.to_string()).collect();
            assert_eq!(plan.args, expected_args_owned, "argv mismatch for {agent}");
        }
    }

    #[test]
    fn test_mhc_launcher_roundtrips_and_resumes_native_binary() {
        let wire = r#"{"key":"session_id","id":"native-session","launcher":"mhc"}"#;
        let session: AgentProviderSession =
            serde_json::from_str(wire).expect("decode mhc reference");
        assert_eq!(serde_json::to_string(&session).unwrap(), wire);
        let plan = resolve_agent_resume_plan("omo", &session).expect("resolve mhc");
        assert_eq!(plan.program, "mhc");
        assert_eq!(plan.args, ["--session", "native-session"]);
        assert!(matches!(
            resolve_agent_resume_plan("claude", &session),
            Err(AgentResumeError::InvalidLauncher)
        ));
        assert!(serde_json::from_str::<AgentProviderSession>(
            r#"{"key":"session_id","id":"native-session","launcher":"other"}"#
        )
        .is_err());
    }

    #[test]
    fn test_resolve_agent_resume_reconciles_stale_agent_from_transcript_path() {
        let stale_claude_for_mhc = AgentProviderSession {
            launcher: Some(crate::daemon::protocol::AgentLauncher::Mhc),
            key: AgentProviderSessionKey::SessionId,
            id: "01a25e60-4761-78c3-98b7-35d60cfd41af".to_string(),
            transcript_path: Some(
                "/Users/indo/.omo/agent/sessions/--repo--/2026-12-10_01a25e60.jsonl".to_string(),
            ),
        };
        let plan = resolve_agent_resume_plan("claude", &stale_claude_for_mhc)
            .expect("omo transcript with mhc launcher must resume mhc");
        assert_eq!(plan.program, "mhc");
        assert_eq!(
            plan.args,
            ["--session", "01a25e60-4761-78c3-98b7-35d60cfd41af"]
        );

        let stale_maho_for_claude = AgentProviderSession {
            launcher: None,
            key: AgentProviderSessionKey::SessionId,
            id: "1002c025-78e7-4873-9106-bc75c65196de".to_string(),
            transcript_path: Some(
                "/Users/indo/.claude/projects/-repo/1002c025-78e7-4873-9106-bc75c65196de.jsonl"
                    .to_string(),
            ),
        };
        let plan = resolve_agent_resume_plan("maho", &stale_maho_for_claude)
            .expect("claude transcript without mhc launcher must resume claude");
        assert_eq!(plan.program, "claude");
        assert_eq!(
            plan.args,
            ["--resume", "1002c025-78e7-4873-9106-bc75c65196de"]
        );

        let bogus_mhc_on_claude_store = AgentProviderSession {
            launcher: Some(crate::daemon::protocol::AgentLauncher::Mhc),
            key: AgentProviderSessionKey::SessionId,
            id: "1002c025-78e7-4873-9106-bc75c65196de".to_string(),
            transcript_path: Some(
                "/Users/indo/.claude/projects/-repo/1002c025-78e7-4873-9106-bc75c65196de.jsonl"
                    .to_string(),
            ),
        };
        assert!(matches!(
            resolve_agent_resume_plan("claude", &bogus_mhc_on_claude_store),
            Err(AgentResumeError::InvalidLauncher)
        ));
    }

    #[test]
    fn test_resolve_agent_resume_omo_never_uses_session_id_flag() {
        let session = AgentProviderSession {
            launcher: None,
            key: AgentProviderSessionKey::SessionId,
            id: "omo-sess-123".to_string(),
            transcript_path: None,
        };
        let plan = resolve_agent_resume_plan("omo", &session).expect("resolve omo");
        assert_eq!(plan.program, "omo");
        assert_eq!(
            plan.args,
            vec!["--session".to_string(), "omo-sess-123".to_string()]
        );
        assert!(!plan.args.iter().any(|a| a == "--session-id"));
    }

    #[test]
    fn test_agent_resume_validation_rejects_leading_dash() {
        let session = AgentProviderSession {
            launcher: None,
            key: AgentProviderSessionKey::SessionId,
            id: "--new".to_string(),
            transcript_path: None,
        };
        let err =
            resolve_agent_resume_plan("claude", &session).expect_err("must reject leading dash");
        assert!(matches!(err, AgentResumeError::InvalidSessionId(_)));
    }

    #[test]
    fn test_agent_resume_validates_bounded_absolute_transcript_paths() {
        assert_eq!(
            validate_transcript_path(Some("/tmp/run.json")).unwrap(),
            Some("/tmp/run.json".to_string())
        );
        assert_eq!(
            validate_transcript_path(Some("C:\\sessions\\run.json")).unwrap(),
            Some("C:\\sessions\\run.json".to_string())
        );
        for invalid in ["relative/run.json", "--session", "\u{7f}/tmp/run.json"] {
            assert!(
                validate_transcript_path(Some(invalid)).is_err(),
                "accepted {invalid:?}"
            );
        }
        let oversized = format!("/{}", "x".repeat(4096));
        assert!(validate_transcript_path(Some(&oversized)).is_err());
    }

    #[test]
    fn test_agent_resume_validation_rejects_latest() {
        for val in ["latest", "LATEST", "Latest", "  latest  "] {
            let session = AgentProviderSession {
                launcher: None,
                key: AgentProviderSessionKey::SessionId,
                id: val.to_string(),
                transcript_path: None,
            };
            let err =
                resolve_agent_resume_plan("claude", &session).expect_err("must reject latest");
            assert!(matches!(err, AgentResumeError::InvalidSessionId(_)));
        }
    }

    #[test]
    fn test_agent_resume_validation_rejects_control_characters() {
        let session = AgentProviderSession {
            launcher: None,
            key: AgentProviderSessionKey::SessionId,
            id: "session\x00id".to_string(),
            transcript_path: None,
        };
        let err =
            resolve_agent_resume_plan("claude", &session).expect_err("must reject control chars");
        assert!(matches!(err, AgentResumeError::InvalidSessionId(_)));

        let session2 = AgentProviderSession {
            launcher: None,
            key: AgentProviderSessionKey::SessionId,
            id: "session\x1b[31mid".to_string(),
            transcript_path: None,
        };
        let err2 =
            resolve_agent_resume_plan("claude", &session2).expect_err("must reject ESC char");
        assert!(matches!(err2, AgentResumeError::InvalidSessionId(_)));
    }

    #[test]
    fn test_agent_resume_validation_rejects_empty_or_too_long() {
        let session_empty = AgentProviderSession {
            launcher: None,
            key: AgentProviderSessionKey::SessionId,
            id: "   ".to_string(),
            transcript_path: None,
        };
        let err_empty =
            resolve_agent_resume_plan("claude", &session_empty).expect_err("must reject empty");
        assert!(matches!(err_empty, AgentResumeError::InvalidSessionId(_)));

        let long_id = "a".repeat(513);
        let session_long = AgentProviderSession {
            launcher: None,
            key: AgentProviderSessionKey::SessionId,
            id: long_id,
            transcript_path: None,
        };
        let err_long =
            resolve_agent_resume_plan("claude", &session_long).expect_err("must reject >512 chars");
        assert!(matches!(err_long, AgentResumeError::InvalidSessionId(_)));
    }

    #[test]
    fn test_agent_resume_validation_rejects_wrong_key() {
        let session_claude_wrong = AgentProviderSession {
            launcher: None,
            key: AgentProviderSessionKey::ConversationId,
            id: "sess-1".to_string(),
            transcript_path: None,
        };
        let err1 = resolve_agent_resume_plan("claude", &session_claude_wrong)
            .expect_err("claude requires session_id");
        assert!(matches!(err1, AgentResumeError::InvalidKey { .. }));

        let session_agy_wrong = AgentProviderSession {
            launcher: None,
            key: AgentProviderSessionKey::ConversationId,
            id: "conv-1".to_string(),
            transcript_path: None,
        };
        let err2 = resolve_agent_resume_plan("antigravity", &session_agy_wrong)
            .expect_err("antigravity requires session_id");
        assert!(matches!(err2, AgentResumeError::InvalidKey { .. }));
    }

    #[test]
    fn test_agent_resume_validation_rejects_missing_transcript_for_pi_and_prime() {
        let session_pi_no_transcript = AgentProviderSession {
            launcher: None,
            key: AgentProviderSessionKey::SessionId,
            id: "pi-1".to_string(),
            transcript_path: None,
        };
        let err_pi = resolve_agent_resume_plan("pi", &session_pi_no_transcript)
            .expect_err("pi requires transcript");
        assert!(matches!(err_pi, AgentResumeError::MissingTranscriptPath(_)));

        let session_prime_no_transcript = AgentProviderSession {
            launcher: None,
            key: AgentProviderSessionKey::SessionId,
            id: "prime-1".to_string(),
            transcript_path: None,
        };
        let err_prime = resolve_agent_resume_plan("prime-agent", &session_prime_no_transcript)
            .expect_err("prime requires transcript");
        assert!(matches!(
            err_prime,
            AgentResumeError::MissingTranscriptPath(_)
        ));
    }

    #[test]
    fn test_agent_resume_validation_rejects_unsupported_agent() {
        let session = AgentProviderSession {
            launcher: None,
            key: AgentProviderSessionKey::SessionId,
            id: "sess-1".to_string(),
            transcript_path: None,
        };
        let err =
            resolve_agent_resume_plan("unsupported-llm", &session).expect_err("unsupported agent");
        assert!(matches!(err, AgentResumeError::UnsupportedAgent(_)));
    }

    #[test]
    fn test_qa_happy_claude_resume_creates_command_builder_without_executing() {
        let startup = TerminalStartup::AgentResume {
            agent_type: "claude".to_string(),
            provider_session: AgentProviderSession {
                launcher: None,
                key: AgentProviderSessionKey::SessionId,
                id: "sess-claude-xyz".to_string(),
                transcript_path: None,
            },
        };

        // Assert pure plan first
        let plan = resolve_startup_command_pure(
            None,
            Some(&startup),
            TargetPlatform::MacOS,
            |_| true,
            |_| None,
        )
        .expect("resolve claude startup plan");

        assert_eq!(plan.program, "claude");
        assert_eq!(
            plan.args,
            vec!["--resume".to_string(), "sess-claude-xyz".to_string()]
        );

        // Assert CommandBuilder construction without executing Claude
        let cmd =
            resolve_startup_command(None, Some(&startup)).expect("resolve startup command builder");
        let _ = cmd; // CommandBuilder constructed without executing the process
    }

    fn provider(id: &str) -> AgentProviderSession {
        AgentProviderSession {
            launcher: None,
            key: AgentProviderSessionKey::SessionId,
            id: id.to_string(),
            transcript_path: None,
        }
    }

    #[test]
    fn agent_continue_argv_is_built_by_the_host() {
        let cases = [
            (
                "claude",
                ContinueMode::Fork,
                "claude",
                vec!["--resume", "sess-1", "--fork-session"],
            ),
            (
                "claude",
                ContinueMode::Resume,
                "claude",
                vec!["--resume", "sess-1"],
            ),
            ("codex", ContinueMode::Fork, "codex", vec!["fork", "sess-1"]),
            (
                "codex",
                ContinueMode::Resume,
                "codex",
                vec!["resume", "sess-1"],
            ),
        ];
        for (agent, mode, program, args) in cases {
            let plan =
                resolve_agent_continue_plan(agent, &provider("sess-1"), mode).expect("host argv");
            assert_eq!(plan.program, program);
            assert_eq!(plan.args, args);
        }
        let grok = resolve_agent_continue_plan("grok", &provider("grok-1"), ContinueMode::Resume)
            .expect("other providers resume through the verified builder");
        assert_eq!(
            grok,
            resolve_agent_resume_plan("grok", &provider("grok-1")).expect("resume builder")
        );
        assert!(matches!(
            resolve_agent_continue_plan("grok", &provider("grok-1"), ContinueMode::Fork),
            Err(AgentResumeError::ContinueUnsupported(_))
        ));
        let wire = serde_json::json!({
            "kind": "agentContinue",
            "agentType": "claude",
            "providerSession": {"key": "session_id", "id": "sess-1"},
            "mode": "fork",
            "args": ["--dangerously-skip-permissions"],
            "argv": ["rm", "-rf"]
        });
        let parsed = serde_json::from_value::<TerminalStartup>(wire)
            .expect("extra keys are not argv fields");
        let plan = resolve_startup_command_pure(
            None,
            Some(&parsed),
            TargetPlatform::Linux,
            |_| true,
            |_| None,
        )
        .expect("host plan");
        assert_eq!(
            plan.args,
            ["--resume", "sess-1", "--fork-session"]
                .into_iter()
                .map(str::to_string)
                .collect::<Vec<_>>()
        );
        assert!(!plan
            .args
            .iter()
            .any(|arg| arg.contains("dangerously") || arg == "rm"));
    }

    #[test]
    fn test_resolve_startup_command_omo_resolves_executable_path() {
        let startup = TerminalStartup::AgentResume {
            agent_type: "omo".to_string(),
            provider_session: AgentProviderSession {
                launcher: None,
                key: AgentProviderSessionKey::SessionId,
                id: "sess-omo-abc".to_string(),
                transcript_path: None,
            },
        };
        let cmd = resolve_startup_command(None, Some(&startup))
            .expect("resolve omo startup command builder");
        let _ = cmd;
    }

    #[test]
    fn test_resolve_startup_command_pure_fallback_to_shell() {
        let plan =
            resolve_startup_command_pure(None, None, TargetPlatform::MacOS, |_| false, |_| None)
                .expect("shell startup fallback");
        assert_eq!(plan.program, "/bin/zsh");
        assert_eq!(plan.args, vec!["-l".to_string()]);
    }

    #[test]
    fn agent_launch_runs_the_resolved_binary_with_its_args_and_returns_to_a_shell() {
        let dir = tempfile::tempdir().expect("tempdir");
        let name = if cfg!(windows) {
            "ferryx-fake-agent.exe"
        } else {
            "ferryx-fake-agent"
        };
        let binary = dir.path().join(name);
        std::fs::write(&binary, b"").expect("write fake agent");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755))
                .expect("chmod fake agent");
        }
        let startup = TerminalStartup::AgentLaunch {
            command: "ferryx-fake-agent".to_string(),
            args: vec!["--model".to_string(), "it's x".to_string()],
            account_id: None,
        };
        let shell = if cfg!(windows) {
            "powershell.exe"
        } else {
            "/bin/sh"
        };
        let search = vec![dir.path().to_path_buf()];
        let command = with_path_discovery(std::sync::Arc::new(move || search.clone()), || {
            resolve_startup_command(Some(shell), Some(&startup))
        })
        .expect("resolve agent launch");
        let binary = binary.to_string_lossy().to_string();
        let expected: Vec<String> = if cfg!(windows) {
            vec![
                "powershell.exe".to_string(),
                "-NoLogo".to_string(),
                "-NoExit".to_string(),
                "-Command".to_string(),
                format!("& '{binary}' '--model' 'it''s x'"),
            ]
        } else {
            vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                POSIX_RETURN_SHELL_SCRIPT.to_string(),
                "ferryx-agent".to_string(),
                "/bin/sh".to_string(),
                String::new(),
                binary,
                "--model".to_string(),
                "it's x".to_string(),
            ]
        };
        let expected: Vec<std::ffi::OsString> = expected.into_iter().map(Into::into).collect();
        assert_eq!(command.get_argv(), &expected);
        assert!(matches!(
            resolve_startup_command_pure(
                None,
                Some(&TerminalStartup::AgentLaunch {
                    command: " ".to_string(),
                    args: Vec::new(),
                    account_id: None
                }),
                TargetPlatform::CURRENT,
                |_| true,
                |_| None,
            ),
            Err(AgentResumeError::EmptyLaunchCommand)
        ));
    }

    fn plan(program: &str, args: &[&str]) -> ShellCommandPlan {
        ShellCommandPlan {
            program: program.to_string(),
            args: args.iter().map(|arg| arg.to_string()).collect(),
        }
    }

    #[test]
    fn resumed_agent_on_unix_returns_to_a_login_shell_with_argv_passed_verbatim() {
        let wrapped = wrap_agent_with_return_shell(
            plan(
                "/usr/local/bin/claude",
                &["--resume", "id with 'quote' $HOME"],
            ),
            plan("/bin/zsh", &["-l"]),
            TargetPlatform::MacOS,
            |_| true,
        );
        assert_eq!(wrapped.program, "/bin/sh");
        assert_eq!(
            wrapped.args,
            vec![
                "-c".to_string(),
                POSIX_RETURN_SHELL_SCRIPT.to_string(),
                "ferryx-agent".to_string(),
                "/bin/zsh".to_string(),
                "1".to_string(),
                "/usr/local/bin/claude".to_string(),
                "--resume".to_string(),
                "id with 'quote' $HOME".to_string(),
            ]
        );
    }

    #[test]
    fn resumed_agent_without_posix_sh_keeps_the_direct_launch() {
        let agent = plan("claude", &["--resume", "x"]);
        let wrapped = wrap_agent_with_return_shell(
            agent.clone(),
            plan("/bin/bash", &["-l"]),
            TargetPlatform::Linux,
            |_| false,
        );
        assert_eq!(wrapped, agent);
    }

    #[test]
    fn resumed_agent_on_windows_powershell_stays_in_the_shell_after_exit() {
        let wrapped = wrap_agent_with_return_shell(
            plan("C:\\Tools\\codex.cmd", &["resume", "it's"]),
            plan("pwsh.exe", &[]),
            TargetPlatform::Windows,
            |_| true,
        );
        assert_eq!(wrapped.program, "pwsh.exe");
        assert_eq!(
            wrapped.args,
            vec![
                "-NoLogo".to_string(),
                "-NoExit".to_string(),
                "-Command".to_string(),
                "& 'C:\\Tools\\codex.cmd' 'resume' 'it''s'".to_string(),
            ]
        );
    }

    #[test]
    fn resumed_agent_on_windows_cmd_or_with_double_quotes_keeps_the_direct_launch() {
        let agent = plan("codex", &["resume", "x"]);
        assert_eq!(
            wrap_agent_with_return_shell(
                agent.clone(),
                plan("cmd.exe", &[]),
                TargetPlatform::Windows,
                |_| true
            ),
            agent
        );
        let quoted = plan("codex", &["resume", "a\"b"]);
        assert_eq!(
            wrap_agent_with_return_shell(
                quoted.clone(),
                plan("pwsh.exe", &[]),
                TargetPlatform::Windows,
                |_| true
            ),
            quoted
        );
    }

    fn decode_powershell(encoded: &str) -> String {
        use base64::{engine::general_purpose::STANDARD, Engine as _};
        let bytes = STANDARD.decode(encoded).expect("base64 script");
        let units: Vec<u16> = bytes
            .chunks(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        String::from_utf16(&units).expect("utf-16 script")
    }

    /// The pane's script, the setup child's launch line, and the setup command inside the child.
    fn decode_setup(plan: &ShellCommandPlan) -> (String, String, String) {
        use base64::{engine::general_purpose::STANDARD, Engine as _};
        let at = plan
            .args
            .iter()
            .position(|arg| arg == "-EncodedCommand")
            .expect("-EncodedCommand");
        let script = decode_powershell(&plan.args[at + 1]);
        let child_line = script
            .lines()
            .find(|line| line.contains(" -NoProfile -NoLogo -EncodedCommand "))
            .expect("setup child launch")
            .to_string();
        let child = decode_powershell(child_line.rsplit(' ').next().unwrap());
        let start = child.find("FromBase64String('").expect("embedded command")
            + "FromBase64String('".len();
        let end = start + child[start..].find('\'').expect("end of embedded command");
        let command = String::from_utf8(STANDARD.decode(&child[start..end]).unwrap()).unwrap();
        (script, child_line, command)
    }

    const SETUP: &str = r#"bun install && bun run build && echo "it's ready""#;

    #[test]
    fn windows_setup_runs_in_a_pwsh_child_and_the_pane_stays_in_pwsh() {
        let shell = resolve_shell_command_pure(
            None,
            TargetPlatform::Windows,
            |exe| exe == "pwsh.exe",
            |_| None,
        );
        let plan = setup_command_plan(SETUP, shell, TargetPlatform::Windows, |exe| {
            exe == "pwsh.exe"
        });
        assert_eq!(plan.program, "pwsh.exe");
        assert_eq!(plan.args[..3], ["-NoLogo", "-NoExit", "-EncodedCommand"]);
        assert_eq!(plan.args.len(), 4);
        // Nothing the Windows command-line builder would re-escape reaches the argv.
        assert!(plan
            .args
            .iter()
            .all(|arg| !arg.contains('"') && !arg.contains(' ')));
        let (script, child, command) = decode_setup(&plan);
        assert_eq!(command, SETUP);
        // The setup is its own process: `exit`, cwd and env changes end with it.
        assert_eq!(script, child);
        assert!(
            child.starts_with("& 'pwsh.exe' -NoProfile -NoLogo -EncodedCommand "),
            "{child}"
        );
    }

    #[test]
    fn windows_setup_falls_back_to_windows_powershell_without_pwsh() {
        let shell = resolve_shell_command_pure(None, TargetPlatform::Windows, |_| false, |_| None);
        let plan = setup_command_plan(SETUP, shell, TargetPlatform::Windows, |_| false);
        assert_eq!(plan.program, "powershell.exe");
        assert_eq!(plan.args[..3], ["-NoLogo", "-NoExit", "-EncodedCommand"]);
        let (_, child, command) = decode_setup(&plan);
        assert_eq!(command, SETUP);
        assert!(
            child.starts_with("& 'powershell.exe' -NoProfile"),
            "{child}"
        );
    }

    #[test]
    fn windows_setup_uses_the_users_exact_powershell_even_off_path() {
        for (program, args) in [
            (r"D:\portable\PowerShell\pwsh.exe", vec!["-NoProfile"]),
            (r"C:\Program Files\PowerShell\7\PWSH", vec![]),
            ("powershell.exe", vec![]),
        ] {
            // pwsh.exe on PATH must not replace the user's own choice.
            let wrapped = setup_command_plan(
                SETUP,
                plan(program, &args),
                TargetPlatform::Windows,
                |exe| exe == "pwsh.exe",
            );
            assert_eq!(wrapped.program, program);
            let mut expected: Vec<&str> = args.clone();
            expected.extend(["-NoLogo", "-NoExit", "-EncodedCommand"]);
            assert_eq!(wrapped.args[..expected.len()], expected[..]);
            let (_, child, command) = decode_setup(&wrapped);
            assert_eq!(command, SETUP);
            assert!(
                child.starts_with(&format!(
                    "& '{program}' -NoProfile -NoLogo -EncodedCommand "
                )),
                "{child}"
            );
        }
    }

    #[test]
    fn windows_setup_returns_to_cmd_or_another_shell_after_the_command() {
        for (shell, installed, launcher, program, arguments) in [
            (plan("cmd.exe", &[]), true, "pwsh.exe", "'cmd.exe'", "''"),
            (
                plan("cmd.exe", &[]),
                false,
                "powershell.exe",
                "'cmd.exe'",
                "''",
            ),
            (
                plan("wsl.exe", &["-d", "Ubuntu 24"]),
                true,
                "pwsh.exe",
                "'wsl.exe'",
                "'-d \"Ubuntu 24\"'",
            ),
            (
                plan(r"C:\it's\my shell.exe", &["/k", "‘x’"]),
                true,
                "pwsh.exe",
                "'C:\\it''s\\my shell.exe'",
                "'/k ‘‘x’’'",
            ),
        ] {
            let wrapped = setup_command_plan(SETUP, shell, TargetPlatform::Windows, |exe| {
                installed && exe == "pwsh.exe"
            });
            assert_eq!(wrapped.program, launcher);
            assert_eq!(
                wrapped.args[..4],
                ["-NoProfile", "-NoLogo", "-NoExit", "-EncodedCommand"]
            );
            let (script, child, command) = decode_setup(&wrapped);
            assert_eq!(command, SETUP);
            assert!(
                child.starts_with(&format!(
                    "& '{launcher}' -NoProfile -NoLogo -EncodedCommand "
                )),
                "{child}"
            );
            let lines: Vec<&str> = script.lines().collect();
            assert_eq!(lines.len(), 5, "{script}");
            assert_eq!(lines[0], "$global:ferryxShellStarted = $false");
            assert_eq!(
                lines[1],
                format!("function global:ferryxStartShell {{ $global:ferryxShellStarted = $true; $info = [Diagnostics.ProcessStartInfo]::new({program}, {arguments}); $info.UseShellExecute = $false; $shell = [Diagnostics.Process]::Start($info); $shell.WaitForExit(); [Environment]::Exit($shell.ExitCode) }}")
            );
            // A stopped script (Ctrl+C) lands at the prompt, which starts the user's shell once.
            assert_eq!(
                lines[2],
                "function global:prompt { if (-not $global:ferryxShellStarted) { ferryxStartShell }; [Environment]::Exit(0) }"
            );
            assert_eq!(lines[3], child);
            assert_eq!(lines[4], "ferryxStartShell");
        }
    }

    #[test]
    fn windows_quote_arg_follows_command_line_to_argv_rules() {
        assert_eq!(windows_quote_arg("plain"), "plain");
        assert_eq!(windows_quote_arg(""), "\"\"");
        assert_eq!(windows_quote_arg("a b"), "\"a b\"");
        assert_eq!(windows_quote_arg(r#"say "hi""#), r#""say \"hi\"""#);
        assert_eq!(
            windows_quote_arg(r"C:\dir with space\"),
            r#""C:\dir with space\\""#
        );
        assert_eq!(windows_quote_arg(r"C:\no\space"), r"C:\no\space");
    }

    #[test]
    fn unix_setup_is_sh_c_wrapped_like_an_agent_launch() {
        for platform in [TargetPlatform::MacOS, TargetPlatform::Linux] {
            let wrapped = setup_command_plan(SETUP, plan("/bin/zsh", &["-l"]), platform, |_| true);
            assert_eq!(
                wrapped,
                wrap_agent_with_return_shell(
                    plan("/bin/sh", &["-c", SETUP]),
                    plan("/bin/zsh", &["-l"]),
                    platform,
                    |_| true
                )
            );
        }
    }

    #[test]
    fn setup_startup_resolves_through_the_users_shell_preference_and_is_revalidated() {
        let startup = TerminalStartup::SetupCommand {
            command: SETUP.to_string(),
        };
        let resolved = resolve_startup_command_pure(
            Some("cmd"),
            Some(&startup),
            TargetPlatform::Windows,
            |exe| exe == "pwsh.exe",
            |_| None,
        )
        .unwrap();
        assert_eq!(resolved.program, "pwsh.exe");
        assert!(decode_setup(&resolved).0.contains("::new('cmd.exe', '')"));
        let resolved = resolve_startup_command_pure(
            None,
            Some(&startup),
            TargetPlatform::Linux,
            |_| true,
            |_| Some("/bin/bash".into()),
        )
        .unwrap();
        assert_eq!(resolved.program, "/bin/sh");
        assert!(resolved.args.contains(&SETUP.to_string()));
        for invalid in [
            "  ".to_string(),
            "a\nb".into(),
            "a\rb".into(),
            "a\0b".into(),
            "x".repeat(1025),
        ] {
            for platform in [TargetPlatform::Windows, TargetPlatform::Linux] {
                assert!(matches!(
                    resolve_startup_command_pure(
                        None,
                        Some(&TerminalStartup::SetupCommand {
                            command: invalid.clone()
                        }),
                        platform,
                        |_| true,
                        |_| None
                    ),
                    Err(AgentResumeError::InvalidSetupCommand(_))
                ));
            }
        }
        assert!(resolve_startup_command_pure(
            None,
            Some(&TerminalStartup::SetupCommand {
                command: "x".repeat(1024)
            }),
            TargetPlatform::Windows,
            |_| true,
            |_| None
        )
        .is_ok());
        let wire = serde_json::to_value(&startup).unwrap();
        assert_eq!(
            wire,
            serde_json::json!({ "kind": "setupCommand", "command": SETUP })
        );
    }

    #[cfg(windows)]
    fn installed_powershell() -> &'static str {
        if is_on_path("pwsh.exe") || is_on_path("pwsh") {
            "pwsh.exe"
        } else {
            "powershell.exe"
        }
    }

    /// Runs a plan with piped stdio in `cwd`, feeding `stdin`; returns stdout+stderr.
    #[cfg(windows)]
    fn run_setup(plan: &ShellCommandPlan, cwd: &std::path::Path, stdin: &str) -> String {
        use std::io::Write as _;
        let mut child = std::process::Command::new(&plan.program)
            .args(&plan.args)
            .current_dir(cwd)
            .env_remove("FX_LEAK")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("run PowerShell");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    }

    const LEAKY_EXIT: &str = r#"Write-Output "setup ""quoted"" ran"; Set-Location C:\Windows; $env:FX_LEAK = 'leaked'; exit 3"#;

    /// Real PowerShell, user shell cmd.exe: quotes and `&&` work, and `exit N`, a parse error or a
    /// killed setup all still start the user's shell, in the spawn directory without the setup's env.
    #[cfg(windows)]
    #[test]
    fn windows_setup_child_exit_kill_and_parse_error_still_start_cmd_without_leaks() {
        let dir = tempfile::tempdir().unwrap();
        let cmd = plan(
            "cmd.exe",
            &["/c", "echo returned-to-shell cwd=%CD% leak=%FX_LEAK%"],
        );
        let and = if installed_powershell() == "pwsh.exe" {
            "&&"
        } else {
            ";"
        };
        for (command, setup_marker) in [
            (
                format!(r#"Write-Output "setup ""quoted"" ok" {and} Write-Output 'it''s'"#),
                "setup \"quoted\" ok",
            ),
            (LEAKY_EXIT.to_string(), "setup \"quoted\" ran"),
            (
                "Write-Output before-kill; Stop-Process -Id $PID -Force".to_string(),
                "before-kill",
            ),
            ("Write-Output (".to_string(), "Create"),
        ] {
            let wrapped =
                setup_command_plan(&command, cmd.clone(), TargetPlatform::Windows, is_on_path);
            assert_eq!(wrapped.program, installed_powershell());
            let output = run_setup(&wrapped, dir.path(), "");
            assert!(output.contains(setup_marker), "{command}: {output}");
            assert!(output.contains("returned-to-shell"), "{command}: {output}");
            assert!(
                output.contains("leak=%FX_LEAK%"),
                "env leaked for {command}: {output}"
            );
            assert!(
                !output.to_ascii_lowercase().contains("cwd=c:\\windows"),
                "cwd leaked for {command}: {output}"
            );
        }
    }

    /// Real PowerShell, user shell PowerShell: `exit N` ends only the setup child, the pane's own
    /// PowerShell keeps reading commands, in the spawn directory and without the setup's env.
    #[cfg(windows)]
    #[test]
    fn windows_setup_exit_leaves_the_users_powershell_running_without_leaks() {
        let dir = tempfile::tempdir().unwrap();
        let wrapped = setup_command_plan(
            LEAKY_EXIT,
            plan(installed_powershell(), &["-NoProfile"]),
            TargetPlatform::Windows,
            is_on_path,
        );
        let output = run_setup(
            &wrapped,
            dir.path(),
            "Write-Output (\"still-in-shell cwd=\" + (Get-Location).Path + \" leak=[\" + $env:FX_LEAK + \"]\")\nexit\n",
        );
        assert!(output.contains("setup \"quoted\" ran"), "{output}");
        assert!(output.contains("still-in-shell cwd="), "{output}");
        assert!(output.contains("leak=[]"), "{output}");
        assert!(
            !output.to_ascii_lowercase().contains("cwd=c:\\windows"),
            "{output}"
        );
    }

    /// Strips VT escape sequences from ConPTY output so markers can be matched as plain text.
    #[cfg(windows)]
    fn strip_vt(raw: &str) -> String {
        let mut out = String::with_capacity(raw.len());
        let mut chars = raw.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch != '\x1b' {
                out.push(ch);
                continue;
            }
            match chars.next() {
                Some('[') => {
                    while let Some(c) = chars.next() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    while let Some(c) = chars.next() {
                        if c == '\x07' || (c == '\x1b' && chars.next_if_eq(&'\\').is_some()) {
                            break;
                        }
                    }
                }
                _ => {}
            }
        }
        out
    }

    /// Real ConPTY, as the daemon spawns panes: Ctrl+C during the setup still starts the user's
    /// cmd.exe, Ctrl+C inside cmd.exe keeps it, and leaving cmd.exe ends the pane.
    #[cfg(windows)]
    #[test]
    fn windows_setup_interrupted_by_ctrl_c_still_starts_the_users_shell() {
        use portable_pty::{native_pty_system, PtySize};
        use std::io::{Read as _, Write as _};
        use std::time::{Duration, Instant};
        // A process started under sshd or a service inherits "ignore Ctrl+C"; clear it so the
        // ConPTY children see Ctrl+C the way a desktop-launched daemon's panes do.
        extern "system" {
            fn SetConsoleCtrlHandler(
                handler: Option<unsafe extern "system" fn(u32) -> i32>,
                add: i32,
            ) -> i32;
        }
        assert_ne!(unsafe { SetConsoleCtrlHandler(None, 0) }, 0);
        let dir = tempfile::tempdir().unwrap();
        let wrapped = setup_command_plan(
            "Write-Output fx-setup-started; Start-Sleep -Seconds 120; Write-Output fx-setup-finished",
            plan("cmd.exe", &[]),
            TargetPlatform::Windows,
            is_on_path,
        );
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 40,
                cols: 200,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("open ConPTY");
        let mut command = CommandBuilder::new(&wrapped.program);
        command.args(&wrapped.args);
        command.cwd(dir.path());
        let mut child = pair.slave.spawn_command(command).expect("spawn in ConPTY");
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().unwrap();
        let mut writer = pair.master.take_writer().unwrap();
        let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        let mut raw = String::new();
        let mut answered_dsr = 0;
        let mut wait_for = |needle: &str, writer: &mut Box<dyn std::io::Write + Send>| -> String {
            let deadline = Instant::now() + Duration::from_secs(60);
            loop {
                let dsr = raw.matches("\x1b[6n").count();
                while answered_dsr < dsr {
                    writer.write_all(b"\x1b[1;1R").unwrap();
                    answered_dsr += 1;
                }
                let text = strip_vt(&raw);
                if text.contains(needle) {
                    return text;
                }
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for {needle:?}; saw:\n{text}"
                );
                if let Ok(chunk) = rx.recv_timeout(Duration::from_millis(200)) {
                    raw.push_str(&String::from_utf8_lossy(&chunk));
                }
            }
        };
        wait_for("fx-setup-started", &mut writer);
        std::thread::sleep(Duration::from_millis(500));
        writer.write_all(b"\x03").unwrap();
        wait_for("Microsoft Windows", &mut writer);
        std::thread::sleep(Duration::from_millis(500));
        writer.write_all(b"echo fx-after-%OS%\r").unwrap();
        let text = wait_for("fx-after-Windows_NT", &mut writer);
        assert!(!text.contains("fx-setup-finished"), "{text}");
        // Ctrl+C at cmd's own prompt keeps the pane in cmd.
        writer.write_all(b"\x03").unwrap();
        std::thread::sleep(Duration::from_millis(500));
        writer.write_all(b"echo fx-still-%OS%\r").unwrap();
        wait_for("fx-still-Windows_NT", &mut writer);
        writer.write_all(b"exit\r").unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if child.try_wait().unwrap().is_some() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the pane did not end after cmd.exe exited"
            );
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    #[cfg(unix)]
    #[test]
    fn posix_wrapper_runs_the_agent_then_execs_the_return_shell() {
        let wrapped = wrap_agent_with_return_shell(
            plan("/bin/echo", &["agent-ran", "it's $HOME"]),
            plan("/bin/echo", &[]),
            TargetPlatform::Linux,
            |_| true,
        );
        let output = std::process::Command::new(&wrapped.program)
            .args(&wrapped.args)
            .output()
            .expect("run wrapper");
        assert!(output.status.success());
        // The agent saw its argument unexpanded, then the wrapper exec'd the return "shell".
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "agent-ran it's $HOME\n\n"
        );
    }
}
