//! Opt-in, reversible MCP server registration for supported coding agents.
//!
//! Never runs by default: callers invoke [`install`], [`uninstall`], or [`uninstall_all`] only
//! after an explicit user action. Existing config files are always backed up to
//! `<file>.ferryx-backup-<ts>` before any write, sibling entries (such as `mahord`) are never
//! modified, and any `ferryx-vault` entry edited by the user is neither overwritten (`NAME_TAKEN`)
//! nor removed on uninstall.

mod cli_runner;
mod formats;
mod fs;
#[cfg(test)]
mod tests;
mod types;

use std::path::{Path, PathBuf};

pub use cli_runner::{CliOutput, CliRunner, NoCliRunner, SystemCliRunner};
pub use fs::{stable_ferryx_cli_path, FERRYX_CLI_PATH_ENV};
pub use types::{
    AgentRegistrationStatus, InstallMethod, InstallOptions, InstallResult, McpAgent,
    McpRegisterError, RegistrationState, UninstallResult, MCP_ARGS, MCP_SERVER_NAME,
};

use formats::{inspect_text, merge_text, remove_text, EntryStatus};
use fs::{config_path_for, create_backup, read_existing_utf8, resolve_home, write_atomic};

/// Registers `ferryx-vault` for `agent` using the resolved stable `ferryx-cli` path.
pub fn install(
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
    install_with_options(&opts, cli_runner)
}

/// Registers `ferryx-vault` using an explicit `ferryx-cli` path.
pub fn install_with_options(
    opts: &InstallOptions<'_>,
    cli_runner: &dyn CliRunner,
) -> Result<InstallResult, McpRegisterError> {
    let home = resolve_home(opts.home_override)?;
    let config_path = config_path_for(opts.agent, &home, opts.home_override.is_some());
    let cli_path_str = opts.cli_path.to_string_lossy().into_owned();
    let existing_raw = read_existing_utf8(&config_path)?;
    let existing_status = match existing_raw.as_deref() {
        Some(raw) => inspect_text(opts.agent.format(), raw).map_err(|detail| {
            McpRegisterError::ConfigUnparsable { path: config_path.clone(), detail }
        })?,
        None => EntryStatus::Absent,
    };

    match &existing_status {
        EntryStatus::UserModified => {
            return Err(McpRegisterError::NameTaken { agent: opts.agent, path: config_path });
        }
        EntryStatus::FerryxOwned { cli_path } if cli_path == &cli_path_str => {
            return Ok(InstallResult {
                agent: opts.agent,
                method: InstallMethod::AlreadyInstalled,
                config_path,
                backup_path: None,
            });
        }
        EntryStatus::FerryxOwned { .. } | EntryStatus::Absent => {}
    }

    let mut backup_path: Option<PathBuf> = None;
    if matches!(existing_status, EntryStatus::Absent) {
        if let Some((program, args)) = opts.agent.cli_add_spec(&cli_path_str) {
            if cli_runner.is_available(program) {
                if existing_raw.is_some() {
                    backup_path = Some(create_backup(&config_path)?);
                }
                match cli_runner.run(program, &args, opts.home_override) {
                    Ok(output) if output.success() => {
                        return Ok(InstallResult {
                            agent: opts.agent,
                            method: InstallMethod::Cli,
                            config_path,
                            backup_path,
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
                        return Err(McpRegisterError::Io { path: PathBuf::from(program), source });
                    }
                }
            }
        }
    }

    let merged = merge_text(opts.agent.format(), existing_raw.as_deref(), &cli_path_str).map_err(
        |detail| McpRegisterError::ConfigUnparsable { path: config_path.clone(), detail },
    )?;
    if existing_raw.is_some() && backup_path.is_none() {
        backup_path = Some(create_backup(&config_path)?);
    }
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
    let home = resolve_home(home_override)?;
    let config_path = config_path_for(agent, &home, home_override.is_some());
    let Some(raw) = read_existing_utf8(&config_path)? else {
        return Ok(UninstallResult {
            agent,
            removed: false,
            preserved_user_entry: false,
            config_path,
            backup_path: None,
        });
    };
    let status = inspect_text(agent.format(), &raw).map_err(|detail| {
        McpRegisterError::ConfigUnparsable { path: config_path.clone(), detail }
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
            let updated = remove_text(agent.format(), &raw).map_err(|detail| {
                McpRegisterError::ConfigUnparsable { path: config_path.clone(), detail }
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

/// Removes Ferryx-owned `ferryx-vault` registrations across every supported agent.
/// Continues past any single agent's unparsable file so healthy configs are still cleaned up,
/// then returns the first error encountered.
pub fn uninstall_all(home_override: Option<&Path>) -> Result<Vec<UninstallResult>, McpRegisterError> {
    let mut results = Vec::with_capacity(McpAgent::ALL.len());
    let mut first_error: Option<McpRegisterError> = None;
    for agent in McpAgent::ALL {
        match uninstall(agent, home_override) {
            Ok(outcome) => results.push(outcome),
            Err(error) => {
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(results),
    }
}

/// Lists registration state (`enabled`, `disabled`, or `user-modified`) for every supported agent.
pub fn list_registrations(
    home_override: Option<&Path>,
) -> Result<Vec<AgentRegistrationStatus>, McpRegisterError> {
    let home = resolve_home(home_override)?;
    let isolated = home_override.is_some();
    let mut out = Vec::with_capacity(McpAgent::ALL.len());
    for agent in McpAgent::ALL {
        let config_path = config_path_for(agent, &home, isolated);
        out.push(inspect_agent_status(agent, config_path));
    }
    Ok(out)
}

fn inspect_agent_status(agent: McpAgent, config_path: PathBuf) -> AgentRegistrationStatus {
    match read_existing_utf8(&config_path) {
        Ok(None) => AgentRegistrationStatus {
            agent,
            enabled: false,
            supported: true,
            state: RegistrationState::Disabled,
            config_path,
            config_exists: false,
            error_code: None,
            error_message: None,
        },
        Ok(Some(raw)) => match inspect_text(agent.format(), &raw) {
            Ok(EntryStatus::Absent) => status_ok(agent, config_path, RegistrationState::Disabled),
            Ok(EntryStatus::FerryxOwned { .. }) => {
                status_ok(agent, config_path, RegistrationState::Enabled)
            }
            Ok(EntryStatus::UserModified) => {
                status_ok(agent, config_path, RegistrationState::UserModified)
            }
            Err(detail) => AgentRegistrationStatus {
                agent,
                enabled: false,
                supported: true,
                state: RegistrationState::Disabled,
                config_path,
                config_exists: true,
                error_code: Some("CONFIG_UNPARSABLE".to_owned()),
                error_message: Some(detail),
            },
        },
        Err(error) => AgentRegistrationStatus {
            agent,
            enabled: false,
            supported: true,
            state: RegistrationState::Disabled,
            config_path,
            config_exists: true,
            error_code: Some(error.code().to_owned()),
            error_message: Some(error.to_string()),
        },
    }
}

fn status_ok(
    agent: McpAgent,
    config_path: PathBuf,
    state: RegistrationState,
) -> AgentRegistrationStatus {
    AgentRegistrationStatus {
        agent,
        enabled: state == RegistrationState::Enabled,
        supported: true,
        state,
        config_path,
        config_exists: true,
        error_code: None,
        error_message: None,
    }
}
