//! `ferryx-cli vault` subcommand family and `ferryx-cli vault mcp` stdio server.
//!
//! Reuses `keyferryx::cli` and `keyferryx::mcp` directly as library dependencies while routing
//! agent requests to Ferryx's broker agent socket (`KEYFERRYX_SOCKET` or runtime `vault-agent.*`)
//! and owner requests to the Ferryx daemon's `VaultOwnerV1` IPC (presence enforced in daemon).
//! Management subcommands under `vault mcp` (`list`, `install`, `uninstall`) delegate directly to
//! `crate::vault::mcp_register`.

mod mcp_cmd;
pub mod transport;

#[cfg(test)]
mod tests;

use std::ffi::OsString;
use std::io::{self, Write as _};
use std::process::ExitCode;
use std::sync::Arc;

use keyferryx::cli::{ClientTransport as _, Error as CliError, Surface};
use serde_json::{json, Value};

pub use transport::{FerryxAgentClient, FerryxVaultTransport, VaultEndpoints};

use crate::vault::mcp_register::SystemCliRunner;

const VAULT_HELP: &str = "\
Ferryx Vault CLI (powered by keyferryx)

Usage: ferryx-cli vault [--json] <subcommand> [args...]

MCP server & agent registration:
  mcp                       Run the stdio JSON-RPC MCP server (pure JSON on stdout)
  mcp list [--json]         List MCP registration state for supported agents
  mcp install <agent>       Register ferryx-vault MCP server for an agent (claude|codex|opencode|mhc)
  mcp uninstall <agent>     Remove Ferryx-owned MCP registration for an agent
  mcp uninstall --all       Remove Ferryx-owned MCP registrations across all supported agents

Agent commands (agent socket):
  list [--agent]            List item metadata summaries (never returns secrets)
  whoami                    Print the bound agent principal
  status                    Show vault broker readiness and writer epoch
  request                   Request a scoped lease
  exec                      Run a lease-pinned program with secret injection
  http                      Send a broker-mediated HTTP request
  leases [lease_id]         Inspect active leases for this principal

Owner commands (presence-gated via Ferryx daemon):
  init                      Check daemon broker status and device id
  add <kind> ...            Add an encrypted item (secret via --stdin or no-echo TTY)
  edit <id> ...             Update an item's metadata or secret
  rm <id>                   Delete an item
  reveal <id>               Reveal a secret after OS user-presence confirmation
  approvals [--watch]       List or watch pending approval requests
  approve <id>              Approve a pending request after OS presence
  reject <id>               Reject a pending request
  revoke ...                Revoke leases by --lease, --principal, --item, or --all
  policy <show|apply|check> Inspect or apply signed vault policy
  audit <tail|verify|stats> Inspect or verify the signed audit chain
  import <kdbx|bitwarden>   Import external vault exports after OS presence
  devices                   List enrolled devices
";

const MCP_HELP: &str = "\
Ferryx Vault MCP server & agent registration

Usage:
  ferryx-cli vault mcp                           Run stdio JSON-RPC MCP server
  ferryx-cli vault mcp list [--json]             List registration state per agent
  ferryx-cli vault mcp install <agent> [--json]  Register ferryx-vault (claude|codex|opencode|mhc)
  ferryx-cli vault mcp uninstall <agent> [--json]
  ferryx-cli vault mcp uninstall --all [--json]
";

/// Help text printed by `ferryx-cli vault --help`.
#[must_use]
pub const fn vault_help_text() -> &'static str {
    VAULT_HELP
}

/// Help text printed by `ferryx-cli vault mcp --help`.
#[must_use]
pub const fn mcp_help_text() -> &'static str {
    MCP_HELP
}

/// Entry point called by `src/bin/cli.rs` when `args[1] == "vault"`.
pub fn run_vault_cli(args: &[String]) -> ExitCode {
    let rest = args.get(2..).unwrap_or(&[]);
    if rest.is_empty() {
        eprintln!("{VAULT_HELP}");
        return ExitCode::from(2);
    }
    if matches!(rest[0].as_str(), "--help" | "-h" | "help") {
        println!("{VAULT_HELP}");
        return ExitCode::SUCCESS;
    }

    // Handle `vault [--json] mcp ...` before forwarding to `keyferryx::cli`.
    if let Some(mcp_args) = extract_mcp_args(rest) {
        return run_mcp_dispatch(&mcp_args);
    }

    // Handle `vault [--json] status [--json]`, which is not a standalone `keyferryx::cli` verb.
    if let Some(json_flag) = parse_status_args(rest) {
        return run_status(json_flag);
    }

    // Ferryx hosts the broker inside `ferryx-cli --daemon`; refuse accidental standalone daemon.
    if rest.first().map(String::as_str) == Some("daemon") {
        eprintln!("ferryx-cli vault: Ferryx hosts the vault broker inside `ferryx-cli --daemon`");
        return ExitCode::from(2);
    }

    let runtime = match build_runtime() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("ferryx-cli vault: runtime init failed: {error}");
            return ExitCode::from(4);
        }
    };
    let os_args: Vec<OsString> = rest.iter().map(OsString::from).collect();
    let transport = FerryxVaultTransport::from_env();
    runtime.block_on(keyferryx::cli::run(&os_args, &transport))
}

fn extract_mcp_args(rest: &[String]) -> Option<Vec<String>> {
    match rest {
        [first, tail @ ..] if first == "mcp" => Some(tail.to_vec()),
        [flag, second, tail @ ..] if flag == "--json" && second == "mcp" => {
            let mut forwarded = Vec::with_capacity(tail.len() + 1);
            forwarded.extend(tail.iter().cloned());
            forwarded.push("--json".to_owned());
            Some(forwarded)
        }
        _ => None,
    }
}

fn run_mcp_dispatch(sub: &[String]) -> ExitCode {
    if sub.is_empty() {
        let runtime = match build_runtime() {
            Ok(runtime) => runtime,
            Err(error) => {
                eprintln!("ferryx-cli vault mcp: runtime init failed: {error}");
                return ExitCode::from(4);
            }
        };
        if let Err(error) = runtime.block_on(serve_mcp_stdio(VaultEndpoints::from_env())) {
            eprintln!("ferryx-cli vault mcp: {error}");
            return ExitCode::FAILURE;
        }
        return ExitCode::SUCCESS;
    }
    if matches!(sub[0].as_str(), "--help" | "-h" | "help") {
        println!("{MCP_HELP}");
        return ExitCode::SUCCESS;
    }
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    let runner = SystemCliRunner::default();
    let mut ctx = mcp_cmd::McpCmdContext {
        home_override: None,
        cli_runner: &runner,
        stdout: &mut stdout,
        stderr: &mut stderr,
    };
    let code = mcp_cmd::run_mcp_subcommand(sub, &mut ctx);
    exit_code_from_i32(code)
}

/// Runs the MCP server on stdin/stdout backed by Ferryx's agent socket.
///
/// Stdout carries strictly JSON-RPC frames; callers must write diagnostics to stderr only.
pub async fn serve_mcp_stdio(endpoints: VaultEndpoints) -> Result<(), String> {
    let client = Arc::new(FerryxAgentClient::new(endpoints));
    let transport = (tokio::io::stdin(), tokio::io::stdout());
    let service = keyferryx::mcp::serve_agent_client(client, transport).await?;
    service.waiting().await.map_err(|error| error.to_string())?;
    Ok(())
}

fn parse_status_args(rest: &[String]) -> Option<bool> {
    match rest {
        [cmd] if cmd == "status" => Some(false),
        [cmd, flag] if cmd == "status" && flag == "--json" => Some(true),
        [flag, cmd] if flag == "--json" && cmd == "status" => Some(true),
        _ => None,
    }
}

fn run_status(json_output: bool) -> ExitCode {
    let runtime = match build_runtime() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("ferryx-cli vault: runtime init failed: {error}");
            return ExitCode::from(4);
        }
    };
    let transport = FerryxVaultTransport::from_env();
    let result = runtime.block_on(query_status(&transport));
    match result {
        Ok(value) => {
            if let Err(error) = write_value(&mut io::stdout().lock(), &value, json_output) {
                eprintln!("ferryx-cli vault: {error}");
                return ExitCode::from(4);
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("ferryx-cli vault: {error}");
            error.exit_code()
        }
    }
}

async fn query_status(transport: &FerryxVaultTransport) -> Result<Value, CliError> {
    match transport.call(Surface::Agent, "status", json!({})).await {
        Ok(value) => Ok(value),
        Err(CliError::BrokerUnavailable(_)) => transport.query_daemon_status().await,
        Err(error) => Err(error),
    }
}

fn write_value(out: &mut dyn io::Write, value: &Value, json_output: bool) -> io::Result<()> {
    if json_output {
        serde_json::to_writer(&mut *out, value).map_err(io::Error::other)?;
        return writeln!(out);
    }
    match value {
        Value::Object(map) => {
            for (key, field) in map {
                match field {
                    Value::String(text) => writeln!(out, "{key}: {text}")?,
                    Value::Null => writeln!(out, "{key}:")?,
                    other => writeln!(out, "{key}: {other}")?,
                }
            }
            Ok(())
        }
        other => writeln!(out, "{other}"),
    }
}

fn build_runtime() -> io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
}

fn exit_code_from_i32(code: i32) -> ExitCode {
    u8::try_from(code).map_or(ExitCode::FAILURE, ExitCode::from)
}
