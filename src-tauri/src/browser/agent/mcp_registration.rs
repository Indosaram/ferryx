//! `ferryx browser mcp register|unregister|status`: opt-in registration of the browser MCP
//! server (`ferryx-cli browser mcp`, key `ferryx-browser`) with coding agents.
//!
//! It reuses the vault registrar ([`crate::vault::mcp_register`]) and its format-preserving
//! writers with the browser's [`McpServerSpec`], so the same rules hold: explicit user action
//! only, backups before every write, sibling entries untouched, and a user-edited
//! `ferryx-browser` entry neither overwritten nor removed.
//!
//! Registering grants nothing: the registered server runs as whichever controller
//! `ferryx browser controllers pair` selected, and with none it answers every call with
//! `BROWSER_CONTROLLER_PAIRING_REQUIRED`. Pairing stays an explicit, approved step.

use std::io::Write;
use std::path::Path;

use serde::Serialize;

#[cfg(feature = "desktop")]
use crate::ipc::error::{IpcError, IpcErrorCode};
use crate::vault::mcp_register::{
    self, AgentRegistrationStatus, CliRunner, InstallMethod, McpAgent, McpRegisterError,
    McpServerSpec, RegistrationState,
};

/// The browser MCP server as registered in agent configs.
pub const BROWSER_SERVER: McpServerSpec = McpServerSpec {
    name: "ferryx-browser",
    args: &["browser", "mcp"],
};

/// `ferryx browser mcp <status|register|unregister>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpAdminCommand {
    Status {
        json: bool,
    },
    /// `None` is `--all`: every agent Ferryx can register for.
    Register {
        agent: Option<McpAgent>,
        json: bool,
    },
    Unregister {
        agent: Option<McpAgent>,
        json: bool,
    },
}

pub const MCP_ADMIN_USAGE: &str = "usage: ferryx browser mcp [--controller <uuid>]\n       ferryx browser mcp status [--json]\n       ferryx browser mcp register <claude|codex|opencode|mhc|--all> [--json]\n       ferryx browser mcp unregister <claude|codex|opencode|mhc|--all> [--json]";

/// Parses the words after `browser mcp`; `None` when they are not an admin command (the stdio
/// server itself takes no words).
pub fn parse_admin(words: &[String]) -> Option<Result<McpAdminCommand, String>> {
    let verb = words.first()?.as_str();
    if !matches!(verb, "status" | "register" | "unregister") {
        return None;
    }
    let mut json = false;
    let mut all = false;
    let mut agents = Vec::new();
    for word in &words[1..] {
        match word.as_str() {
            "--json" => json = true,
            "--all" => all = true,
            flag if flag.starts_with('-') => {
                return Some(Err(format!("unknown flag `{flag}`\n{MCP_ADMIN_USAGE}")))
            }
            agent => agents.push(agent),
        }
    }
    let target = |agents: &[&str], all: bool| -> Result<Option<McpAgent>, String> {
        match (agents, all) {
            ([], true) => Ok(None),
            ([agent], false) => McpAgent::parse(agent)
                .map(Some)
                .map_err(|error| format!("{}: {error}", error.code())),
            _ => Err(MCP_ADMIN_USAGE.to_string()),
        }
    };
    Some(match verb {
        "status" if agents.is_empty() && !all => Ok(McpAdminCommand::Status { json }),
        "status" => Err(MCP_ADMIN_USAGE.to_string()),
        "register" => target(&agents, all).map(|agent| McpAdminCommand::Register { agent, json }),
        _ => target(&agents, all).map(|agent| McpAdminCommand::Unregister { agent, json }),
    })
}

/// One agent's registration after a change, as the CLI `--json` and the app see it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserMcpChange {
    pub agent: McpAgent,
    pub enabled: bool,
    pub state: RegistrationState,
    pub config_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backup_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub method: Option<InstallMethod>,
}

fn path_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Registers (`enabled`) or removes the browser server for one agent.
pub fn set_registration(
    agent: McpAgent,
    enabled: bool,
    home_override: Option<&Path>,
    runner: &dyn CliRunner,
) -> Result<BrowserMcpChange, McpRegisterError> {
    if enabled {
        let outcome = mcp_register::install_server(BROWSER_SERVER, agent, home_override, runner)?;
        Ok(BrowserMcpChange {
            agent,
            enabled: true,
            state: RegistrationState::Enabled,
            config_path: path_string(&outcome.config_path),
            backup_path: outcome.backup_path.as_deref().map(path_string),
            method: Some(outcome.method),
        })
    } else {
        let outcome = mcp_register::uninstall_server(BROWSER_SERVER, agent, home_override)?;
        Ok(BrowserMcpChange {
            agent,
            enabled: false,
            state: if outcome.preserved_user_entry {
                RegistrationState::UserModified
            } else {
                RegistrationState::Disabled
            },
            config_path: path_string(&outcome.config_path),
            backup_path: outcome.backup_path.as_deref().map(path_string),
            method: None,
        })
    }
}

pub fn status(
    home_override: Option<&Path>,
) -> Result<Vec<AgentRegistrationStatus>, McpRegisterError> {
    mcp_register::list_server_registrations(BROWSER_SERVER, home_override)
}

fn describe(error: &McpRegisterError) -> String {
    format!("{}: {error}", error.code())
}

fn state_label(state: RegistrationState) -> &'static str {
    match state {
        RegistrationState::Enabled => "registered",
        RegistrationState::Disabled => "not registered",
        RegistrationState::UserModified => "user-modified (left alone)",
    }
}

/// Runs an admin command, writing its report to `out`. Every agent of an `--all` change is
/// attempted; the first failure is returned after the others are reported.
pub fn run_admin(
    command: McpAdminCommand,
    home_override: Option<&Path>,
    runner: &dyn CliRunner,
    out: &mut dyn Write,
) -> Result<(), String> {
    let io = |error: std::io::Error| error.to_string();
    match command {
        McpAdminCommand::Status { json } => {
            let rows = status(home_override).map_err(|error| describe(&error))?;
            if json {
                writeln!(
                    out,
                    "{}",
                    serde_json::to_string(&rows).map_err(|error| error.to_string())?
                )
                .map_err(io)?;
                return Ok(());
            }
            for row in rows.iter().filter(|row| row.supported) {
                let detail = row
                    .error_code
                    .as_deref()
                    .map(|code| format!(" ({code})"))
                    .unwrap_or_default();
                writeln!(
                    out,
                    "{}\t{}\t{}{detail}",
                    row.agent,
                    state_label(row.state),
                    row.config_path.display()
                )
                .map_err(io)?;
            }
            writeln!(out, "The server answers as the paired controller; pair one with `ferryx browser controllers pair --name <label>`.")
                .map_err(io)?;
            Ok(())
        }
        McpAdminCommand::Register { agent, json } | McpAdminCommand::Unregister { agent, json } => {
            let enabled = matches!(command, McpAdminCommand::Register { .. });
            let agents: Vec<McpAgent> =
                agent.map_or_else(|| McpAgent::ALL.to_vec(), |agent| vec![agent]);
            let mut changes = Vec::new();
            let mut first_error = None;
            for agent in agents {
                match set_registration(agent, enabled, home_override, runner) {
                    Ok(change) => changes.push(change),
                    Err(error) => {
                        if !json {
                            writeln!(out, "{agent}\tfailed\t{}", describe(&error)).map_err(io)?;
                        }
                        first_error.get_or_insert_with(|| describe(&error));
                    }
                }
            }
            if json {
                writeln!(
                    out,
                    "{}",
                    serde_json::to_string(&changes).map_err(|error| error.to_string())?
                )
                .map_err(io)?;
            } else {
                for change in &changes {
                    writeln!(
                        out,
                        "{}\t{}\t{}",
                        change.agent,
                        state_label(change.state),
                        change.config_path
                    )
                    .map_err(io)?;
                }
                if enabled && !changes.is_empty() {
                    writeln!(out, "Pair a controller before the agent can use the browser: `ferryx browser controllers pair --name <label>`.")
                        .map_err(io)?;
                }
            }
            first_error.map_or(Ok(()), Err)
        }
    }
}

#[cfg(feature = "desktop")]
fn to_ipc(error: McpRegisterError) -> IpcError {
    IpcError::new(
        IpcErrorCode::Custom(error.code().to_owned()),
        error.to_string(),
    )
    .with_details(error.details())
}

/// Settings > Browser > Agent access: the browser MCP registration of every agent.
#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_browser_mcp_list<R: tauri::Runtime>(
    webview: tauri::Webview<R>,
) -> Result<Vec<AgentRegistrationStatus>, IpcError> {
    super::Principal::for_app_webview(webview.label()).map_err(IpcError::from)?;
    crate::ipc::run_blocking(|| status(None).map_err(to_ipc)).await
}

/// Settings > Browser > Agent access: registers or removes the browser MCP server for one agent.
#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_browser_mcp_set<R: tauri::Runtime>(
    webview: tauri::Webview<R>,
    agent: String,
    enabled: bool,
) -> Result<BrowserMcpChange, IpcError> {
    super::Principal::for_app_webview(webview.label()).map_err(IpcError::from)?;
    crate::ipc::run_blocking(move || {
        let agent = McpAgent::parse(&agent).map_err(to_ipc)?;
        set_registration(
            agent,
            enabled,
            None,
            &mcp_register::SystemCliRunner::default(),
        )
        .map_err(to_ipc)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vault::mcp_register::NoCliRunner;

    fn words(raw: &[&str]) -> Vec<String> {
        raw.iter().map(|word| (*word).to_string()).collect()
    }

    fn run(command: McpAdminCommand, home: &Path) -> (Result<(), String>, String) {
        let mut out = Vec::new();
        let result = run_admin(command, Some(home), &NoCliRunner, &mut out);
        (result, String::from_utf8(out).expect("utf-8"))
    }

    #[test]
    fn admin_words_parse_and_the_server_itself_is_not_an_admin_command() {
        assert_eq!(parse_admin(&words(&[])), None);
        assert_eq!(parse_admin(&words(&["--controller", "x"])), None);
        assert_eq!(
            parse_admin(&words(&["status"])),
            Some(Ok(McpAdminCommand::Status { json: false }))
        );
        assert_eq!(
            parse_admin(&words(&["register", "claude", "--json"])),
            Some(Ok(McpAdminCommand::Register {
                agent: Some(McpAgent::Claude),
                json: true
            }))
        );
        assert_eq!(
            parse_admin(&words(&["unregister", "--all"])),
            Some(Ok(McpAdminCommand::Unregister {
                agent: None,
                json: false
            }))
        );
        for bad in [
            &["register"][..],
            &["register", "claude", "codex"],
            &["register", "claude", "--all"],
            &["status", "x"],
            &["register", "--force"],
        ] {
            assert!(matches!(parse_admin(&words(bad)), Some(Err(_))), "{bad:?}");
        }
        let unknown = parse_admin(&words(&["register", "cursor"]))
            .unwrap()
            .unwrap_err();
        assert!(unknown.starts_with("AGENT_UNSUPPORTED"), "{unknown}");
    }

    #[test]
    fn register_writes_the_browser_entry_beside_the_vault_and_unregister_removes_only_it() {
        let home = tempfile::tempdir().expect("tempdir");
        let config = home.path().join(".claude.json");
        std::fs::write(
            &config,
            "{\n  \"mcpServers\": {\n    \"ferryx-vault\": {\n      \"command\": \"/bin/ferryx-cli\",\n      \"args\": [\"vault\", \"mcp\"]\n    }\n  }\n}\n",
        )
        .unwrap();
        let (result, output) = run(
            McpAdminCommand::Register {
                agent: Some(McpAgent::Claude),
                json: false,
            },
            home.path(),
        );
        result.unwrap();
        assert!(output.contains("claude\tregistered"), "{output}");
        assert!(
            output.contains("controllers pair"),
            "pairing stays explicit: {output}"
        );
        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
        assert_eq!(
            written["mcpServers"]["ferryx-browser"]["args"],
            serde_json::json!(["browser", "mcp"])
        );
        assert!(written["mcpServers"]["ferryx-browser"]["command"]
            .as_str()
            .unwrap()
            .contains("ferryx-cli"));
        assert_eq!(
            written["mcpServers"]["ferryx-vault"]["args"],
            serde_json::json!(["vault", "mcp"])
        );

        let rows = status(Some(home.path())).unwrap();
        let claude = rows.iter().find(|row| row.agent == "claude").unwrap();
        assert_eq!(claude.state, RegistrationState::Enabled);
        // The vault registrar still sees its own entry, not the browser's.
        let vault = mcp_register::list_registrations(Some(home.path())).unwrap();
        assert_eq!(
            vault
                .iter()
                .find(|row| row.agent == "claude")
                .unwrap()
                .state,
            RegistrationState::Enabled
        );

        let (result, _) = run(
            McpAdminCommand::Unregister {
                agent: Some(McpAgent::Claude),
                json: false,
            },
            home.path(),
        );
        result.unwrap();
        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
        assert!(written["mcpServers"].get("ferryx-browser").is_none());
        assert_eq!(
            written["mcpServers"]["ferryx-vault"]["args"],
            serde_json::json!(["vault", "mcp"])
        );
    }

    #[test]
    fn codex_and_opencode_get_their_own_formats_and_a_user_entry_is_left_alone() {
        let home = tempfile::tempdir().expect("tempdir");
        let (result, output) = run(
            McpAdminCommand::Register {
                agent: None,
                json: true,
            },
            home.path(),
        );
        result.unwrap();
        let changes: Vec<serde_json::Value> = serde_json::from_str(output.trim()).unwrap();
        assert_eq!(changes.len(), McpAgent::ALL.len());
        let codex =
            std::fs::read_to_string(home.path().join(".codex").join("config.toml")).unwrap();
        assert!(codex.contains("[mcp_servers.ferryx-browser]"), "{codex}");
        assert!(codex.contains("args = [\"browser\", \"mcp\"]"), "{codex}");
        let opencode: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(
                home.path()
                    .join(".config")
                    .join("opencode")
                    .join("opencode.json"),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(opencode["mcp"]["ferryx-browser"]["command"][1], "browser");

        // A user-edited entry: register refuses (NAME_TAKEN), unregister keeps it.
        let claude = home.path().join(".claude.json");
        std::fs::write(
            &claude,
            "{\"mcpServers\":{\"ferryx-browser\":{\"command\":\"my-browser\",\"args\":[]}}}",
        )
        .unwrap();
        let (result, _) = run(
            McpAdminCommand::Register {
                agent: Some(McpAgent::Claude),
                json: false,
            },
            home.path(),
        );
        assert!(result.unwrap_err().starts_with("NAME_TAKEN"));
        let change =
            set_registration(McpAgent::Claude, false, Some(home.path()), &NoCliRunner).unwrap();
        assert_eq!(change.state, RegistrationState::UserModified);
        assert!(std::fs::read_to_string(&claude)
            .unwrap()
            .contains("my-browser"));
    }
}
