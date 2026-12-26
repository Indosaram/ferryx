//! Reversible MCP server registration for supported coding agents.
//!
//! The functions without a server argument register `ferryx-vault` ([`VAULT_SERVER`]); the
//! `*_server` variants take any [`McpServerSpec`] (the browser registers `ferryx-browser`).
//!
//! Every write follows an explicit user action: [`install`], [`uninstall`], [`uninstall_all`], or
//! [`auto_register`], which registers `ferryx-vault` for every installed agent the user has not
//! turned off. Existing config files are always backed up to `<file>.ferryx-backup-<ts>` before any
//! write, sibling entries (such as `mahord`) are never modified, and any `ferryx-vault` entry
//! edited by the user is neither overwritten (`NAME_TAKEN`) nor removed on uninstall.

mod auto;
mod cli_runner;
mod formats;
mod fs;
#[cfg(test)]
mod tests;
mod types;

use std::path::{Path, PathBuf};

pub use auto::{
    auto_register, load_opted_out, opt_out_path, set_opted_out, AutoRegisterAction,
    AutoRegisterOutcome, OPT_OUT_FILE,
};
pub use cli_runner::{CliOutput, CliRunner, NoCliRunner, SystemCliRunner};
pub use fs::{stable_ferryx_cli_path, FERRYX_CLI_PATH_ENV};
pub use types::{
    AgentRegistrationStatus, InstallMethod, InstallOptions, InstallResult, McpAgent,
    McpRegisterError, McpServerSpec, RegistrationState, UninstallResult, MCP_ARGS, MCP_SERVER_NAME,
    UNSUPPORTED_AGENTS, VAULT_SERVER,
};

use formats::{inspect_text, lacks_tool_timeout, merge_text, remove_text, EntryStatus};
use fs::{
    config_path_for, create_backup, legacy_config_path_for, read_existing_utf8, resolve_home,
    write_atomic,
};

/// Registers `ferryx-vault` for `agent` using the resolved stable `ferryx-cli` path.
pub fn install(
    agent: McpAgent,
    home_override: Option<&Path>,
    cli_runner: &dyn CliRunner,
) -> Result<InstallResult, McpRegisterError> {
    install_server(VAULT_SERVER, agent, home_override, cli_runner)
}

/// Registers `server` for `agent` using the resolved stable `ferryx-cli` path.
pub fn install_server(
    server: McpServerSpec,
    agent: McpAgent,
    home_override: Option<&Path>,
    cli_runner: &dyn CliRunner,
) -> Result<InstallResult, McpRegisterError> {
    let home = resolve_home(home_override)?;
    let cli_path = stable_ferryx_cli_path(Some(&home));
    let opts = InstallOptions {
        agent,
        home_override,
        cli_path: &cli_path,
    };
    install_server_with_options(server, &opts, cli_runner)
}

/// Registers `ferryx-vault` using an explicit `ferryx-cli` path.
pub fn install_with_options(
    opts: &InstallOptions<'_>,
    cli_runner: &dyn CliRunner,
) -> Result<InstallResult, McpRegisterError> {
    install_server_with_options(VAULT_SERVER, opts, cli_runner)
}

/// Registers `server` using an explicit `ferryx-cli` path.
pub fn install_server_with_options(
    server: McpServerSpec,
    opts: &InstallOptions<'_>,
    cli_runner: &dyn CliRunner,
) -> Result<InstallResult, McpRegisterError> {
    let home = resolve_home(opts.home_override)?;
    let config_path = config_path_for(opts.agent, &home, opts.home_override.is_some());
    let cli_path_str = opts.cli_path.to_string_lossy().into_owned();
    let existing_raw = read_existing_utf8(&config_path)?;
    let existing_status = match existing_raw.as_deref() {
        Some(raw) => inspect_text(opts.agent.format(), server, raw).map_err(|detail| {
            McpRegisterError::ConfigUnparsable {
                path: config_path.clone(),
                detail,
            }
        })?,
        None => EntryStatus::Absent,
    };

    match &existing_status {
        EntryStatus::UserModified => {
            return Err(McpRegisterError::NameTaken {
                agent: opts.agent,
                server: server.name,
                path: config_path,
            });
        }
        EntryStatus::FerryxOwned { cli_path }
            if cli_path == &cli_path_str
                && !existing_raw
                    .as_deref()
                    .is_some_and(|raw| lacks_tool_timeout(opts.agent.format(), server, raw)) =>
        {
            return Ok(InstallResult {
                agent: opts.agent,
                method: InstallMethod::AlreadyInstalled,
                config_path,
                backup_path: None,
            });
        }
        EntryStatus::FerryxOwned { .. } | EntryStatus::Absent => {}
    }

    // The agent's own CLI rewrites its config file wholesale, so it is only safe when the file does
    // not exist yet: a first registration by `claude mcp add` creates a canonical file with nothing
    // to preserve. Once the user has a config, Ferryx splices the entry in place instead, which is
    // the only way their comments, key order and layout stay byte-identical.
    if existing_raw.is_none() {
        if let Some((program, args)) = opts.agent.cli_add_spec(server, &cli_path_str) {
            if cli_runner.is_available(program) {
                match cli_runner.run(program, &args, opts.home_override) {
                    Ok(output) if output.success() => {
                        return Ok(InstallResult {
                            agent: opts.agent,
                            method: InstallMethod::Cli,
                            config_path,
                            backup_path: None,
                        });
                    }
                    Ok(output) => {
                        return Err(McpRegisterError::CliFailed {
                            program: program.to_owned(),
                            status: output.exit_code,
                            stderr: output.stderr,
                        });
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(source) => {
                        return Err(McpRegisterError::Io {
                            path: PathBuf::from(program),
                            source,
                        });
                    }
                }
            }
        }
    }

    let merged = merge_text(
        opts.agent.format(),
        server,
        existing_raw.as_deref(),
        &cli_path_str,
    )
    .map_err(|detail| McpRegisterError::ConfigUnparsable {
        path: config_path.clone(),
        detail,
    })?;
    let backup_path = if existing_raw.is_some() {
        Some(create_backup(&config_path)?)
    } else {
        None
    };
    write_atomic(&config_path, &merged)?;
    Ok(InstallResult {
        agent: opts.agent,
        method: InstallMethod::ConfigFile,
        config_path,
        backup_path,
    })
}

/// Removes `ferryx-vault` from `agent`'s config only when it has the exact Ferryx-owned shape.
pub fn uninstall(
    agent: McpAgent,
    home_override: Option<&Path>,
) -> Result<UninstallResult, McpRegisterError> {
    uninstall_server(VAULT_SERVER, agent, home_override)
}

/// Removes `server` from `agent`'s config only when it has the exact Ferryx-owned shape, and from
/// the config file an earlier Ferryx build registered it in. `removed` covers both files. Current
/// agents do not read that old file, so failing to clean it is logged and never fails the call.
pub fn uninstall_server(
    server: McpServerSpec,
    agent: McpAgent,
    home_override: Option<&Path>,
) -> Result<UninstallResult, McpRegisterError> {
    let home = resolve_home(home_override)?;
    let isolated = home_override.is_some();
    let current = uninstall_from(server, agent, config_path_for(agent, &home, isolated));
    let Some(legacy_path) = legacy_config_path_for(agent, &home, isolated) else {
        return current;
    };
    // Runs even when the current file failed, so one broken file never keeps the other registered.
    let legacy = uninstall_from(server, agent, legacy_path);
    let current = current?;
    match legacy {
        Ok(legacy) if legacy.removed && !current.removed => Ok(UninstallResult {
            preserved_user_entry: current.preserved_user_entry,
            ..legacy
        }),
        Ok(_) => Ok(current),
        Err(error) => {
            tracing::warn!(%error, "could not remove the MCP entry an older Ferryx registered");
            Ok(current)
        }
    }
}

fn uninstall_from(
    server: McpServerSpec,
    agent: McpAgent,
    config_path: PathBuf,
) -> Result<UninstallResult, McpRegisterError> {
    let Some(raw) = read_existing_utf8(&config_path)? else {
        return Ok(UninstallResult {
            agent,
            removed: false,
            preserved_user_entry: false,
            config_path,
            backup_path: None,
        });
    };
    let status = inspect_text(agent.format(), server, &raw).map_err(|detail| {
        McpRegisterError::ConfigUnparsable {
            path: config_path.clone(),
            detail,
        }
    })?;
    match status {
        EntryStatus::Absent => Ok(UninstallResult {
            agent,
            removed: false,
            preserved_user_entry: false,
            config_path,
            backup_path: None,
        }),
        EntryStatus::UserModified => Ok(UninstallResult {
            agent,
            removed: false,
            preserved_user_entry: true,
            config_path,
            backup_path: None,
        }),
        EntryStatus::FerryxOwned { .. } => {
            let updated = remove_text(agent.format(), server, &raw).map_err(|detail| {
                McpRegisterError::ConfigUnparsable {
                    path: config_path.clone(),
                    detail,
                }
            })?;
            let backup_path = Some(create_backup(&config_path)?);
            write_atomic(&config_path, &updated)?;
            Ok(UninstallResult {
                agent,
                removed: true,
                preserved_user_entry: false,
                config_path,
                backup_path,
            })
        }
    }
}

/// Every agent's [`uninstall`] outcome plus the first failure, if any.
///
/// One agent's unreadable config must not hide the registrations that were actually removed, so
/// [`uninstall_all`] reports both: callers print the cleanups and the failure together.
#[derive(Debug)]
pub struct UninstallAllOutcome {
    pub outcomes: Vec<UninstallResult>,
    pub error: Option<McpRegisterError>,
}

/// Removes Ferryx-owned `ferryx-vault` registrations across every supported agent.
/// Continues past any single agent's unparsable file so healthy configs are still cleaned up; the
/// first error is returned alongside the outcomes instead of replacing them.
pub fn uninstall_all(home_override: Option<&Path>) -> UninstallAllOutcome {
    uninstall_all_server(VAULT_SERVER, home_override)
}

/// Removes Ferryx-owned `server` registrations across every supported agent (see [`uninstall_all`]).
pub fn uninstall_all_server(
    server: McpServerSpec,
    home_override: Option<&Path>,
) -> UninstallAllOutcome {
    let mut outcomes = Vec::with_capacity(McpAgent::ALL.len());
    let mut first_error: Option<McpRegisterError> = None;
    for agent in McpAgent::ALL {
        match uninstall_server(server, agent, home_override) {
            Ok(outcome) => outcomes.push(outcome),
            Err(error) => {
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
    }
    UninstallAllOutcome {
        outcomes,
        error: first_error,
    }
}

/// Lists registration state (`enabled`, `disabled`, or `user-modified`) for every supported agent,
/// then one explicit `supported: false` row for every agent Ferryx knows but cannot register.
/// Each supported row also carries whether the user turned the agent off for [`auto_register`].
pub fn list_registrations(
    home_override: Option<&Path>,
) -> Result<Vec<AgentRegistrationStatus>, McpRegisterError> {
    let mut rows = list_server_registrations(VAULT_SERVER, home_override)?;
    let opted_out = load_opted_out(&opt_out_path(home_override));
    for row in &mut rows {
        row.auto_opted_out =
            McpAgent::parse(&row.agent).is_ok_and(|agent| opted_out.contains(&agent));
    }
    Ok(rows)
}

/// Registration state of `server` for every agent (see [`list_registrations`]).
pub fn list_server_registrations(
    server: McpServerSpec,
    home_override: Option<&Path>,
) -> Result<Vec<AgentRegistrationStatus>, McpRegisterError> {
    let home = resolve_home(home_override)?;
    let isolated = home_override.is_some();
    let mut out = Vec::with_capacity(McpAgent::ALL.len() + UNSUPPORTED_AGENTS.len());
    for agent in McpAgent::ALL {
        let config_path = config_path_for(agent, &home, isolated);
        let mut row = inspect_agent_status(server, agent, config_path);
        if !row.enabled {
            row.legacy_config_path = legacy_config_path_for(agent, &home, isolated)
                .filter(|path| has_owned_entry(server, agent, path));
        }
        out.push(row);
    }
    out.extend(
        UNSUPPORTED_AGENTS
            .iter()
            .map(|name| AgentRegistrationStatus::unsupported(name)),
    );
    Ok(out)
}

fn has_owned_entry(server: McpServerSpec, agent: McpAgent, path: &Path) -> bool {
    read_existing_utf8(path).ok().flatten().is_some_and(|raw| {
        matches!(
            inspect_text(agent.format(), server, &raw),
            Ok(EntryStatus::FerryxOwned { .. })
        )
    })
}

fn inspect_agent_status(
    server: McpServerSpec,
    agent: McpAgent,
    config_path: PathBuf,
) -> AgentRegistrationStatus {
    match read_existing_utf8(&config_path) {
        Ok(None) => AgentRegistrationStatus {
            agent: agent.as_str().to_owned(),
            enabled: false,
            supported: true,
            state: RegistrationState::Disabled,
            config_path,
            config_exists: false,
            error_code: None,
            error_message: None,
            auto_opted_out: false,
            legacy_config_path: None,
        },
        Ok(Some(raw)) => match inspect_text(agent.format(), server, &raw) {
            Ok(EntryStatus::Absent) => status_ok(agent, config_path, RegistrationState::Disabled),
            Ok(EntryStatus::FerryxOwned { .. }) => {
                status_ok(agent, config_path, RegistrationState::Enabled)
            }
            Ok(EntryStatus::UserModified) => {
                status_ok(agent, config_path, RegistrationState::UserModified)
            }
            Err(detail) => AgentRegistrationStatus {
                agent: agent.as_str().to_owned(),
                enabled: false,
                supported: true,
                state: RegistrationState::Disabled,
                config_path,
                config_exists: true,
                error_code: Some("CONFIG_UNPARSABLE".to_owned()),
                error_message: Some(detail),
                auto_opted_out: false,
                legacy_config_path: None,
            },
        },
        Err(error) => AgentRegistrationStatus {
            agent: agent.as_str().to_owned(),
            enabled: false,
            supported: true,
            state: RegistrationState::Disabled,
            config_path,
            config_exists: true,
            error_code: Some(error.code().to_owned()),
            error_message: Some(error.to_string()),
            auto_opted_out: false,
            legacy_config_path: None,
        },
    }
}

fn status_ok(
    agent: McpAgent,
    config_path: PathBuf,
    state: RegistrationState,
) -> AgentRegistrationStatus {
    AgentRegistrationStatus {
        agent: agent.as_str().to_owned(),
        enabled: state == RegistrationState::Enabled,
        supported: true,
        state,
        config_path,
        config_exists: true,
        error_code: None,
        error_message: None,
        auto_opted_out: false,
        legacy_config_path: None,
    }
}
