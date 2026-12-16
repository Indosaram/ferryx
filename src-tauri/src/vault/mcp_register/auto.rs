//! Automatic `ferryx-vault` registration once the vault broker is ready, with a persisted
//! per-agent opt-out.
//!
//! The opt-out set lives in `<vault home>/mcp-auto.json` (`{"optedOut":["codex"]}`). Turning an
//! agent off through the settings surface adds it there; turning it back on removes it. Automatic
//! registration never touches an opted-out agent, an agent that is not installed, an agent that is
//! already registered, or an agent whose `ferryx-vault` entry the user edited.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::formats::{inspect_text, EntryStatus};
use super::fs::{config_path_for, read_existing_utf8, resolve_home, write_atomic};
use super::{
    install, CliRunner, InstallMethod, McpAgent, McpRegisterError, SystemCliRunner, VAULT_SERVER,
};

/// Opt-out file name inside the vault home.
pub const OPT_OUT_FILE: &str = "mcp-auto.json";

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OptOutFile {
    #[serde(default)]
    opted_out: Vec<String>,
}

/// Where the opt-out set is persisted: `<vault home>/mcp-auto.json`, or
/// `<home_override>/.ferryx-vault/mcp-auto.json` when a test isolates the agent home, so an
/// isolated run never reads or writes the real vault home.
#[must_use]
pub fn opt_out_path(home_override: Option<&Path>) -> PathBuf {
    match home_override {
        Some(home) => home.join(".ferryx-vault").join(OPT_OUT_FILE),
        None => crate::vault::vault_home().join(OPT_OUT_FILE),
    }
}

/// Agents the user turned off. A missing file is an empty set; an unreadable or corrupt file is
/// logged and also read as empty, so a damaged file can never block the broker or the settings
/// surface. Unknown agent names are ignored.
#[must_use]
pub fn load_opted_out(path: &Path) -> BTreeSet<McpAgent> {
    let raw = match read_existing_utf8(path) {
        Ok(Some(raw)) => raw,
        Ok(None) => return BTreeSet::new(),
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "vault MCP opt-out file is unreadable; treating it as empty");
            return BTreeSet::new();
        }
    };
    match serde_json::from_str::<OptOutFile>(&raw) {
        Ok(file) => file
            .opted_out
            .iter()
            .filter_map(|name| McpAgent::parse(name).ok())
            .collect(),
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "vault MCP opt-out file is corrupt; treating it as empty");
            BTreeSet::new()
        }
    }
}

/// Adds (`opted_out = true`) or removes `agent` from the opt-out set, writing atomically. A no-op
/// change leaves the file untouched.
pub fn set_opted_out(
    path: &Path,
    agent: McpAgent,
    opted_out: bool,
) -> Result<(), McpRegisterError> {
    let mut set = load_opted_out(path);
    let changed = if opted_out {
        set.insert(agent)
    } else {
        set.remove(&agent)
    };
    if !changed {
        return Ok(());
    }
    let file = OptOutFile {
        opted_out: set.iter().map(|agent| agent.as_str().to_owned()).collect(),
    };
    let mut text = serde_json::to_string_pretty(&file).map_err(|error| McpRegisterError::Io {
        path: path.to_path_buf(),
        source: std::io::Error::other(error),
    })?;
    text.push('\n');
    write_atomic(path, &text)
}

/// What [`auto_register`] did for one agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoRegisterAction {
    /// The user turned this agent off; nothing was read or written.
    OptedOut,
    /// No config, config directory, or CLI for the agent was found.
    NotDetected,
    /// A Ferryx-owned `ferryx-vault` entry is already present.
    AlreadyEnabled,
    /// The user edited the `ferryx-vault` entry; it is left exactly as is.
    UserModified,
    /// The entry was registered.
    Installed {
        method: InstallMethod,
        config_path: PathBuf,
    },
    /// Inspection or installation failed; nothing was overwritten.
    Failed { code: &'static str, error: String },
}

/// Per-agent outcome of [`auto_register`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoRegisterOutcome {
    pub agent: McpAgent,
    pub action: AutoRegisterAction,
}

/// Registers `ferryx-vault` for every supported agent that is installed, not opted out, and not
/// registered yet. Idempotent: a second run reports `AlreadyEnabled` and writes nothing.
///
/// An agent counts as installed when its MCP config file exists, its config directory exists
/// (`~/.claude` for claude, the config file's parent for the others), or its CLI is on `PATH`
/// according to `cli_runner`.
pub fn auto_register(
    home_override: Option<&Path>,
    cli_runner: &dyn CliRunner,
) -> Vec<AutoRegisterOutcome> {
    let opted_out = load_opted_out(&opt_out_path(home_override));
    let home = match resolve_home(home_override) {
        Ok(home) => home,
        Err(error) => {
            return McpAgent::ALL
                .iter()
                .map(|&agent| AutoRegisterOutcome {
                    agent,
                    action: failed(&error),
                })
                .collect();
        }
    };
    McpAgent::ALL
        .iter()
        .map(|&agent| AutoRegisterOutcome {
            agent,
            action: auto_register_agent(agent, &home, home_override, &opted_out, cli_runner),
        })
        .collect()
}

fn auto_register_agent(
    agent: McpAgent,
    home: &Path,
    home_override: Option<&Path>,
    opted_out: &BTreeSet<McpAgent>,
    cli_runner: &dyn CliRunner,
) -> AutoRegisterAction {
    if opted_out.contains(&agent) {
        return AutoRegisterAction::OptedOut;
    }
    let config_path = config_path_for(agent, home, home_override.is_some());
    if !is_detected(agent, home, &config_path, cli_runner) {
        return AutoRegisterAction::NotDetected;
    }
    let status = match read_existing_utf8(&config_path) {
        Ok(None) => EntryStatus::Absent,
        Ok(Some(raw)) => match inspect_text(agent.format(), VAULT_SERVER, &raw) {
            Ok(status) => status,
            Err(detail) => {
                return failed(&McpRegisterError::ConfigUnparsable {
                    path: config_path,
                    detail,
                });
            }
        },
        Err(error) => return failed(&error),
    };
    match status {
        EntryStatus::FerryxOwned { .. } => AutoRegisterAction::AlreadyEnabled,
        EntryStatus::UserModified => AutoRegisterAction::UserModified,
        EntryStatus::Absent => match install(agent, home_override, cli_runner) {
            Ok(result) => AutoRegisterAction::Installed {
                method: result.method,
                config_path: result.config_path,
            },
            Err(McpRegisterError::NameTaken { .. }) => AutoRegisterAction::UserModified,
            Err(error) => failed(&error),
        },
    }
}

fn is_detected(
    agent: McpAgent,
    home: &Path,
    config_path: &Path,
    cli_runner: &dyn CliRunner,
) -> bool {
    // `~/.claude.json` sits directly in the home directory, which always exists, so claude's own
    // directory stands in for it. Each supported agent's CLI binary carries its wire name.
    let config_dir = match agent {
        McpAgent::Claude => Some(home.join(".claude")),
        McpAgent::Codex | McpAgent::OpenCode | McpAgent::Mhc => {
            config_path.parent().map(Path::to_path_buf)
        }
    };
    config_path.is_file()
        || config_dir.is_some_and(|dir| dir.is_dir())
        || cli_runner.is_available(agent.as_str())
}

fn failed(error: &McpRegisterError) -> AutoRegisterAction {
    AutoRegisterAction::Failed {
        code: error.code(),
        error: error.to_string(),
    }
}

/// Runs [`auto_register`] for the real home on a blocking thread and logs each outcome. Called
/// from the vault broker's readiness hook; every ready publish re-runs it, which is safe because
/// it is idempotent.
pub async fn auto_register_on_ready() {
    // A test daemon starts the broker against an isolated vault home but the real `$HOME`; it must
    // never register into the developer's agent configs.
    if cfg!(test) {
        return;
    }
    let result =
        crate::ipc::run_blocking(|| Ok(auto_register(None, &SystemCliRunner::default()))).await;
    let outcomes = match result {
        Ok(outcomes) => outcomes,
        Err(error) => {
            tracing::warn!(?error, "vault MCP auto-registration did not run");
            return;
        }
    };
    for outcome in outcomes {
        let agent = outcome.agent.as_str();
        match outcome.action {
            AutoRegisterAction::Installed {
                method,
                config_path,
            } => {
                tracing::info!(agent, ?method, config = %config_path.display(), "registered ferryx-vault MCP server");
            }
            AutoRegisterAction::Failed { code, error } => {
                tracing::warn!(agent, code, %error, "ferryx-vault MCP auto-registration failed");
            }
            action => {
                tracing::debug!(agent, ?action, "ferryx-vault MCP auto-registration skipped");
            }
        }
    }
}
