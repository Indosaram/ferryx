//! `ferryx browser mcp register|unregister|status` and `ferryx-cli mcp register|unregister|status`:
//! opt-in registration of Ferryx's stdio MCP servers (`ferryx-browser` and `ferryx-vault`) with
//! coding agents.
//!
//! Both entry points reuse the vault registrar ([`crate::vault::mcp_register`]) and its
//! format-preserving writers with each server's [`McpServerSpec`], so the same rules hold:
//! explicit user action only, backups before every write, sibling entries untouched, and any
//! user-edited Ferryx entry neither overwritten nor removed.
//!
//! Registering grants nothing: `ferryx-browser` runs as whichever controller
//! `ferryx-cli browser controllers pair` selected (and with none answers every call with
//! `BROWSER_CONTROLLER_PAIRING_REQUIRED`), and `ferryx-vault` still gates secrets on policy and
//! owner presence. Pairing and approvals stay explicit steps.

use std::io::Write;
use std::path::Path;

use serde::Serialize;

use crate::vault::mcp_register::{
    self, AgentRegistrationStatus, CliRunner, InstallMethod, McpAgent, McpRegisterError,
    McpServerSpec, RegistrationState,
};

/// The browser MCP server as registered in agent configs.
pub const BROWSER_SERVER: McpServerSpec = McpServerSpec {
    name: "ferryx-browser",
    args: &["browser", "mcp"],
};

/// The remote desktop MCP server as registered in agent configs.
pub const RD_SERVER: McpServerSpec = McpServerSpec {
    name: "ferryx-rd",
    args: &["rd", "mcp"],
};

/// All Ferryx stdio MCP servers registered together by `ferryx-cli mcp register|unregister|status`.
pub const UNIFIED_SERVERS: [McpServerSpec; 3] = [
    BROWSER_SERVER,
    mcp_register::VAULT_SERVER,
    RD_SERVER,
];

/// `ferryx browser mcp <status|register|unregister>` and `ferryx-cli mcp <status|register|unregister>`.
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

pub const RD_MCP_ADMIN_USAGE: &str = "usage: ferryx-cli rd mcp [--host <id>]\n       ferryx-cli rd mcp status [--json]\n       ferryx-cli rd mcp register <claude|codex|opencode|mhc|--all> [--json]\n       ferryx-cli rd mcp unregister <claude|codex|opencode|mhc|--all> [--json]";

pub const UNIFIED_MCP_ADMIN_USAGE: &str = "usage: ferryx-cli mcp [--bot <id>]\n       ferryx-cli mcp status [--json]\n       ferryx-cli mcp register <claude|codex|opencode|mhc|--all> [--json]\n       ferryx-cli mcp unregister <claude|codex|opencode|mhc|--all> [--json]";

/// Parses the words after `browser mcp`; `None` when they are not an admin command (the stdio
/// server itself takes no words).
pub fn parse_admin(words: &[String]) -> Option<Result<McpAdminCommand, String>> {
    parse_admin_with_usage(words, MCP_ADMIN_USAGE)
}

/// Parses the words after `rd mcp`; `None` when they are not an admin command.
pub fn parse_rd_admin(words: &[String]) -> Option<Result<McpAdminCommand, String>> {
    parse_admin_with_usage(words, RD_MCP_ADMIN_USAGE)
}

/// Parses the words after `ferryx-cli mcp`; `None` when they are not a registration admin command
/// (the hub/app stdio server takes no words or `--bot <id>`).
pub fn parse_unified_admin(words: &[String]) -> Option<Result<McpAdminCommand, String>> {
    parse_admin_with_usage(words, UNIFIED_MCP_ADMIN_USAGE)
}

/// True when `words` after `ferryx-cli mcp` explicitly asks for usage help (`--help`, `-h`,
/// `help`, or `<status|register|unregister> ... --help|-h`).
pub fn is_unified_help(words: &[String]) -> bool {
    match words.first().map(String::as_str) {
        Some("--help" | "-h" | "help") => true,
        Some("status" | "register" | "unregister") => words[1..]
            .iter()
            .any(|word| matches!(word.as_str(), "--help" | "-h")),
        _ => false,
    }
}

fn parse_admin_with_usage(
    words: &[String],
    usage: &str,
) -> Option<Result<McpAdminCommand, String>> {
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
                return Some(Err(format!("unknown flag `{flag}`\n{usage}")))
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
            _ => Err(usage.to_string()),
        }
    };
    Some(match verb {
        "status" if agents.is_empty() && !all => Ok(McpAdminCommand::Status { json }),
        "status" => Err(usage.to_string()),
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

/// One server's registration after a unified change (`ferryx-cli mcp register|unregister`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UnifiedMcpChange {
    pub server: &'static str,
    pub agent: McpAgent,
    pub enabled: bool,
    pub state: RegistrationState,
    pub config_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backup_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub method: Option<InstallMethod>,
}

/// One `(server, agent)` status row returned by `ferryx-cli mcp status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UnifiedMcpStatusRow {
    pub server: &'static str,
    #[serde(flatten)]
    pub status: AgentRegistrationStatus,
}

/// Registers (`enabled`) or removes one [`McpServerSpec`] for `agent` through
/// [`crate::vault::mcp_register`]. For [`mcp_register::VAULT_SERVER`], keeps the vault
/// auto-registration opt-out file in sync (clearing opt-out on register, setting it on unregister).
pub fn set_server_registration(
    server: McpServerSpec,
    agent: McpAgent,
    enabled: bool,
    home_override: Option<&Path>,
    runner: &dyn CliRunner,
) -> Result<UnifiedMcpChange, McpRegisterError> {
    if enabled {
        let outcome = mcp_register::install_server(server, agent, home_override, runner)?;
        if server == mcp_register::VAULT_SERVER {
            mcp_register::set_opted_out(&mcp_register::opt_out_path(home_override), agent, false)?;
        }
        Ok(UnifiedMcpChange {
            server: server.name,
            agent,
            enabled: true,
            state: RegistrationState::Enabled,
            config_path: path_string(&outcome.config_path),
            backup_path: outcome.backup_path.as_deref().map(path_string),
            method: Some(outcome.method),
        })
    } else {
        let outcome = mcp_register::uninstall_server(server, agent, home_override)?;
        if server == mcp_register::VAULT_SERVER {
            mcp_register::set_opted_out(&mcp_register::opt_out_path(home_override), agent, true)?;
        }
        Ok(UnifiedMcpChange {
            server: server.name,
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

/// Lists registration state of both `ferryx-browser` and `ferryx-vault` for every agent.
pub fn unified_status(
    home_override: Option<&Path>,
) -> Result<Vec<UnifiedMcpStatusRow>, McpRegisterError> {
    let mut rows = Vec::new();
    for row in mcp_register::list_server_registrations(BROWSER_SERVER, home_override)? {
        rows.push(UnifiedMcpStatusRow {
            server: BROWSER_SERVER.name,
            status: row,
        });
    }
    for row in mcp_register::list_registrations(home_override)? {
        rows.push(UnifiedMcpStatusRow {
            server: mcp_register::VAULT_SERVER.name,
            status: row,
        });
    }
    for row in mcp_register::list_server_registrations(RD_SERVER, home_override)? {
        rows.push(UnifiedMcpStatusRow {
            server: RD_SERVER.name,
            status: row,
        });
    }
    Ok(rows)
}

/// Runs `ferryx-cli rd mcp <status|register|unregister>`.
pub fn run_rd_admin(
    command: McpAdminCommand,
    home_override: Option<&Path>,
    runner: &dyn CliRunner,
    out: &mut dyn Write,
) -> Result<(), String> {
    let io = |error: std::io::Error| error.to_string();
    match command {
        McpAdminCommand::Status { json } => {
            let rows = mcp_register::list_server_registrations(RD_SERVER, home_override)
                .map_err(|error| describe(&error))?;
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
                writeln!(
                    out,
                    "{}\t{}\t{}\t{}",
                    RD_SERVER.name,
                    row.agent,
                    state_label(row.state),
                    row.config_path.display()
                )
                .map_err(io)?;
            }
            Ok(())
        }
        McpAdminCommand::Register { agent, json } | McpAdminCommand::Unregister { agent, json } => {
            let enabled = matches!(command, McpAdminCommand::Register { .. });
            let agents: Vec<McpAgent> =
                agent.map_or_else(|| McpAgent::ALL.to_vec(), |agent| vec![agent]);
            let mut changes = Vec::new();
            let mut first_error = None;
            for agent in agents {
                match set_server_registration(RD_SERVER, agent, enabled, home_override, runner) {
                    Ok(change) => changes.push(change),
                    Err(error) => {
                        if !json {
                            writeln!(
                                out,
                                "{}\t{agent}\tfailed\t{}",
                                RD_SERVER.name,
                                describe(&error)
                            )
                            .map_err(io)?;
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
                        "{}\t{}\t{}\t{}",
                        change.server,
                        change.agent,
                        state_label(change.state),
                        change.config_path
                    )
                    .map_err(io)?;
                }
            }
            match first_error {
                Some(error) => Err(error),
                None => Ok(()),
            }
        }
    }
}

/// Runs a unified `ferryx-cli mcp <status|register|unregister>` command covering BOTH
/// `ferryx-browser` and `ferryx-vault` through [`crate::vault::mcp_register`].
pub fn run_unified_admin(
    command: McpAdminCommand,
    home_override: Option<&Path>,
    runner: &dyn CliRunner,
    out: &mut dyn Write,
) -> Result<(), String> {
    let io = |error: std::io::Error| error.to_string();
    match command {
        McpAdminCommand::Status { json } => {
            let rows = unified_status(home_override).map_err(|error| describe(&error))?;
            if json {
                writeln!(
                    out,
                    "{}",
                    serde_json::to_string(&rows).map_err(|error| error.to_string())?
                )
                .map_err(io)?;
                return Ok(());
            }
            for row in rows.iter().filter(|row| row.status.supported) {
                let detail = row
                    .status
                    .error_code
                    .as_deref()
                    .map(|code| format!(" ({code})"))
                    .unwrap_or_default();
                writeln!(
                    out,
                    "{}\t{}\t{}\t{}{detail}",
                    row.server,
                    row.status.agent,
                    state_label(row.status.state),
                    row.status.config_path.display()
                )
                .map_err(io)?;
            }
            writeln!(
                out,
                "Browser access still needs a paired controller: `ferryx-cli browser controllers pair --name <label>`."
            )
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
                for server in UNIFIED_SERVERS {
                    match set_server_registration(server, agent, enabled, home_override, runner) {
                        Ok(change) => changes.push(change),
                        Err(error) => {
                            if !json {
                                writeln!(
                                    out,
                                    "{}\t{agent}\tfailed\t{}",
                                    server.name,
                                    describe(&error)
                                )
                                .map_err(io)?;
                            }
                            first_error.get_or_insert_with(|| describe(&error));
                        }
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
                        "{}\t{}\t{}\t{}",
                        change.server,
                        change.agent,
                        state_label(change.state),
                        change.config_path
                    )
                    .map_err(io)?;
                }
                if enabled && !changes.is_empty() {
                    writeln!(
                        out,
                        "Pair a browser controller before the agent can use the browser: `ferryx-cli browser controllers pair --name <label>`."
                    )
                    .map_err(io)?;
                }
            }
            first_error.map_or(Ok(()), Err)
        }
    }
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

    fn run_unified(command: McpAdminCommand, home: &Path) -> (Result<(), String>, String) {
        let mut out = Vec::new();
        let result = run_unified_admin(command, Some(home), &NoCliRunner, &mut out);
        (result, String::from_utf8(out).expect("utf-8"))
    }

    #[test]
    fn unified_parse_and_help_cover_status_register_unregister_and_ignore_server_args() {
        assert_eq!(parse_unified_admin(&words(&[])), None);
        assert_eq!(parse_unified_admin(&words(&["--bot", "work"])), None);
        assert!(is_unified_help(&words(&["--help"])));
        assert!(is_unified_help(&words(&["-h"])));
        assert!(is_unified_help(&words(&["help"])));
        assert!(is_unified_help(&words(&["register", "--help"])));
        assert!(is_unified_help(&words(&["status", "-h"])));
        assert!(!is_unified_help(&words(&["--bot", "work"])));
        assert!(!is_unified_help(&words(&["register", "claude"])));
        assert_eq!(
            parse_unified_admin(&words(&["status", "--json"])),
            Some(Ok(McpAdminCommand::Status { json: true }))
        );
        assert_eq!(
            parse_unified_admin(&words(&["register", "--all"])),
            Some(Ok(McpAdminCommand::Register {
                agent: None,
                json: false,
            }))
        );
        assert_eq!(
            parse_unified_admin(&words(&["unregister", "codex", "--json"])),
            Some(Ok(McpAdminCommand::Unregister {
                agent: Some(McpAgent::Codex),
                json: true,
            }))
        );
    }

    #[test]
    fn unified_register_writes_both_browser_and_vault_idempotently_and_unregister_removes_both() {
        let home = tempfile::tempdir().expect("tempdir");
        let claude_path = home.path().join(".claude.json");
        std::fs::write(
            &claude_path,
            "{\n  \"mcpServers\": {\n    \"sibling\": {\n      \"command\": \"/usr/bin/sibling\",\n      \"args\": []\n    }\n  }\n}\n",
        )
        .unwrap();

        // First unified register writes BOTH `ferryx-browser` and `ferryx-vault` beside sibling.
        let (result, output) = run_unified(
            McpAdminCommand::Register {
                agent: Some(McpAgent::Claude),
                json: true,
            },
            home.path(),
        );
        result.unwrap();
        let changes: Vec<serde_json::Value> = serde_json::from_str(output.trim()).unwrap();
        assert_eq!(changes.len(), 3);
        assert_eq!(changes[0]["server"], "ferryx-browser");
        assert_eq!(changes[1]["server"], "ferryx-vault");
        assert_eq!(changes[2]["server"], "ferryx-rd");

        let written_first = std::fs::read_to_string(&claude_path).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&written_first).unwrap();
        assert_eq!(
            parsed["mcpServers"]["ferryx-browser"]["args"],
            serde_json::json!(["browser", "mcp"])
        );
        assert_eq!(
            parsed["mcpServers"]["ferryx-vault"]["args"],
            serde_json::json!(["vault", "mcp"])
        );
        assert_eq!(
            parsed["mcpServers"]["ferryx-rd"]["args"],
            serde_json::json!(["rd", "mcp"])
        );
        assert_eq!(
            parsed["mcpServers"]["sibling"]["command"],
            "/usr/bin/sibling"
        );

        // Second unified register is idempotent: AlreadyInstalled and zero byte changes.
        let (result, second_output) = run_unified(
            McpAdminCommand::Register {
                agent: Some(McpAgent::Claude),
                json: true,
            },
            home.path(),
        );
        result.unwrap();
        let second_changes: Vec<serde_json::Value> =
            serde_json::from_str(second_output.trim()).unwrap();
        assert_eq!(second_changes.len(), 3);
        assert_eq!(second_changes[0]["method"], "already-installed");
        assert_eq!(second_changes[1]["method"], "already-installed");
        assert_eq!(second_changes[2]["method"], "already-installed");
        assert_eq!(
            std::fs::read_to_string(&claude_path).unwrap(),
            written_first
        );

        // Unified status reports all three servers enabled for claude.
        let (result, status_out) = run_unified(McpAdminCommand::Status { json: true }, home.path());
        result.unwrap();
        let rows: Vec<serde_json::Value> = serde_json::from_str(status_out.trim()).unwrap();
        assert!(rows.iter().any(|row| row["server"] == "ferryx-browser"
            && row["agent"] == "claude"
            && row["enabled"] == true));
        assert!(rows.iter().any(|row| row["server"] == "ferryx-vault"
            && row["agent"] == "claude"
            && row["enabled"] == true));
        assert!(rows.iter().any(|row| row["server"] == "ferryx-rd"
            && row["agent"] == "claude"
            && row["enabled"] == true));

        // Unified unregister removes all Ferryx entries while keeping sibling untouched.
        let (result, _) = run_unified(
            McpAdminCommand::Unregister {
                agent: Some(McpAgent::Claude),
                json: false,
            },
            home.path(),
        );
        result.unwrap();
        let after: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&claude_path).unwrap()).unwrap();
        assert!(after["mcpServers"].get("ferryx-browser").is_none());
        assert!(after["mcpServers"].get("ferryx-vault").is_none());
        assert!(after["mcpServers"].get("ferryx-rd").is_none());
        assert_eq!(
            after["mcpServers"]["sibling"]["command"],
            "/usr/bin/sibling"
        );
        // Vault opt-out reflects unregister, and re-registering clears it again.
        assert!(
            mcp_register::load_opted_out(&mcp_register::opt_out_path(Some(home.path())))
                .contains(&McpAgent::Claude)
        );
        let (result, _) = run_unified(
            McpAdminCommand::Register {
                agent: Some(McpAgent::Claude),
                json: false,
            },
            home.path(),
        );
        result.unwrap();
        assert!(
            !mcp_register::load_opted_out(&mcp_register::opt_out_path(Some(home.path())))
                .contains(&McpAgent::Claude)
        );
    }

    #[test]
    fn unified_register_all_writes_both_servers_across_all_supported_agents_and_respects_user_entries(
    ) {
        let home = tempfile::tempdir().expect("tempdir");
        let (result, output) = run_unified(
            McpAdminCommand::Register {
                agent: None,
                json: true,
            },
            home.path(),
        );
        result.unwrap();
        let changes: Vec<serde_json::Value> = serde_json::from_str(output.trim()).unwrap();
        assert_eq!(changes.len(), McpAgent::ALL.len() * UNIFIED_SERVERS.len());

        let codex =
            std::fs::read_to_string(home.path().join(".codex").join("config.toml")).unwrap();
        assert!(codex.contains("[mcp_servers.ferryx-browser]"), "{codex}");
        assert!(codex.contains("[mcp_servers.ferryx-vault]"), "{codex}");
        assert!(codex.contains("[mcp_servers.ferryx-rd]"), "{codex}");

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
        assert_eq!(opencode["mcp"]["ferryx-vault"]["command"][1], "vault");
        assert_eq!(opencode["mcp"]["ferryx-rd"]["command"][1], "rd");

        // A user-edited vault entry refuses with NAME_TAKEN without touching the user's entry,
        // while still installing `ferryx-browser` cleanly beside it.
        let claude_path = home.path().join(".claude.json");
        std::fs::write(
            &claude_path,
            "{\"mcpServers\":{\"ferryx-vault\":{\"command\":\"/custom/vault\",\"args\":[]}}}",
        )
        .unwrap();
        let (result, _) = run_unified(
            McpAdminCommand::Register {
                agent: Some(McpAgent::Claude),
                json: false,
            },
            home.path(),
        );
        assert!(result.unwrap_err().starts_with("NAME_TAKEN"));
        let after: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&claude_path).unwrap()).unwrap();
        assert_eq!(
            after["mcpServers"]["ferryx-browser"]["args"],
            serde_json::json!(["browser", "mcp"])
        );
        assert_eq!(
            after["mcpServers"]["ferryx-vault"]["command"],
            "/custom/vault"
        );
    }
}
