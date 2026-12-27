//! `ferryx-cli vault` subcommand family and `ferryx-cli vault mcp` stdio server.
//!
//! Reuses `keyferryx::cli` and `keyferryx::mcp` directly as library dependencies while routing
//! agent requests to Ferryx's broker agent socket (`KEYFERRYX_SOCKET` or runtime `vault-agent.*`)
//! and owner requests to the Ferryx daemon's `VaultOwnerV1` IPC (presence enforced in daemon).
//! Management subcommands under `vault mcp` (`list`, `install`, `uninstall`) delegate directly to
//! `crate::mcp_register`.

mod mcp_cmd;
pub mod transport;

#[cfg(test)]
mod tests;

use std::ffi::OsString;
use std::io;
use std::process::ExitCode;
use std::sync::Arc;

use keyferryx::cli::{ClientTransport as _, Error as CliError, Surface};
use serde_json::{json, Value};

pub use transport::{FerryxAgentClient, FerryxVaultTransport, VaultEndpoints};

use crate::mcp_register::SystemCliRunner;

const VAULT_HELP: &str = "\
Ferryx Vault CLI (powered by keyferryx)

Usage: ferryx-cli vault [--json] <subcommand> [args...]

MCP server & agent registration:
  mcp                       Run the stdio JSON-RPC MCP server (pure JSON on stdout)
  mcp list [--json]         List MCP registration state for supported agents
  mcp install <agent>       Register ferryx-vault MCP server for an agent (claude|codex|opencode|mhc)
  mcp uninstall <agent>     Remove Ferryx-owned MCP registration for an agent
  mcp uninstall --all       Remove Ferryx-owned MCP registrations across all supported agents

Agent commands (one request authorizes and uses the item; no command prints a value):
  list --agent              List item names and ids
  http --item <i> ...       Send one HTTP request with the item's header to its allowed hosts
  exec --item <i> ...       Run a program with the value in one environment variable
  fill --item <i> --tab <t> Fill a browser tab's login form
  need <title> ...          Ask the owner to register a missing secret and print its item id
  whoami                    Print the bound agent principal
  status                    Show vault broker readiness and writer epoch
  request                   Request a scoped lease
  leases [lease_id]         Inspect active leases for this principal

Owner commands (presence-gated via Ferryx daemon):
  init                      Check daemon broker status and device id
  add <kind> ...            Add an encrypted item (secret via --stdin or no-echo TTY)
  edit <id> ...             Update an item's metadata or secret
  rm <id>                   Delete an item
  set <id> ...              Set allowed hosts and header, or link a 1Password or Bitwarden item
  provider <list|connect|disconnect|unlock|lock>  Connect 1Password or Bitwarden
  grant <list|create|revoke>  Approve a bounded number of uses ahead of time
  reveal <id>               Reveal a secret after OS user-presence confirmation
  approvals [--watch]       List or watch pending approval requests
  approve <id>              Approve a pending request after OS presence
  reject <id>               Reject a pending request
  revoke ...                Revoke leases by --lease, --principal, --item, or --all
  policy <show|apply|check> Inspect or apply signed vault policy
  audit <tail|verify|stats> Inspect or verify the signed audit chain
  import <kdbx|bitwarden>   Import external vault exports after OS presence
  import-env [<file>]       Move cloud provider keys from the plaintext env file into the vault
  devices                   List enrolled devices
  holder [show|use <host>|local]  Choose which paired machine's vault this machine uses
  approver [list|requests|accept <id>|dismiss <id>|remove <id>]  Phones that may approve
  join begin|confirm|status|cancel  Enroll this device with a vault host
  polkit-policy             Print the polkit action a Linux server needs before it can approve
";

/// The action the broker asks polkit for. The .deb and .rpm packages install it; a machine that got
/// only `ferryx-cli` prints it with `vault polkit-policy`.
const POLKIT_POLICY: &str =
    include_str!("../../../src-tauri/packaging/linux/org.keyferryx.approve.policy");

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

    // `--json` and `--home` are global in the pinned keyferryx CLI. Skip them (including the
    // value that follows a bare `--home`) before finding the verb so a standalone broker cannot
    // be smuggled past the guard by flag placement.
    let subcommand = first_non_global_arg(rest);
    if subcommand == Some("daemon") {
        eprintln!("ferryx-cli vault: Ferryx hosts the vault broker inside `ferryx-cli --daemon`");
        return ExitCode::from(2);
    }

    // Handle `vault [--json] mcp ...` before forwarding to `keyferryx::cli`.
    if let Some((mcp_args, home_flag)) = extract_mcp_args(rest) {
        return run_mcp_dispatch(&mcp_args, home_flag.as_deref());
    }

    if let Some((join_args, home_flag)) = extract_join_args(rest) {
        if let Some(home) = home_flag {
            eprintln!(
                "ferryx-cli vault join: `--home {home}` is not accepted; join state lives under \
                 the vault home and `join confirm` must find it there"
            );
            return ExitCode::from(2);
        }
        return super::joiner_cli::run_join_cli(&join_args);
    }

    // Handle `vault [--json] status [--json]`, which is not a standalone `keyferryx::cli` verb.
    if let Some(json_flag) = parse_status_args(rest) {
        return run_status(json_flag);
    }

    // `vault import-env` is Ferryx's own owner verb (cloud provider migration); the pinned
    // keyferryx CLI has no opinion on it, so it is dispatched here before the passthrough.
    if let Some((import_args, home_flag)) = extract_import_env_args(rest) {
        return run_import_env(import_args, home_flag.as_deref());
    }

    if subcommand == Some("polkit-policy") {
        print!("{POLKIT_POLICY}");
        return ExitCode::SUCCESS;
    }

    if let Some(verb @ ("holder" | "approver")) = subcommand {
        return run_daemon_verb(verb, rest);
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

/// Finds the first non-global argument, skipping `--home`'s separate value argument too.
fn first_non_global_arg(rest: &[String]) -> Option<&str> {
    let mut index = 0;
    while index < rest.len() {
        let arg = rest[index].as_str();
        match arg {
            "--json" | "--help" | "-h" => index += 1,
            "--home" => index += 2,
            _ if arg.starts_with("--home=") => index += 1,
            _ => return Some(arg),
        }
    }
    None
}

/// Strips leading global flags before `mcp`, forwarding `--json` to the MCP dispatch.
///
/// The `--home` value is returned separately: keyferryx spells it as the broker home, while
/// registration subcommands edit agent configs under the user's home, so the dispatch refuses it
/// instead of quietly listing the wrong directory.
fn extract_mcp_args(rest: &[String]) -> Option<(Vec<String>, Option<String>)> {
    let mut json = false;
    let mut home: Option<String> = None;
    let mut index = 0;
    while index < rest.len() {
        match rest[index].as_str() {
            "--json" => {
                json = true;
                index += 1;
            }
            "--home" => {
                home = rest.get(index + 1).cloned();
                index += 2;
            }
            argument if argument.starts_with("--home=") => {
                home = Some(argument["--home=".len()..].to_owned());
                index += 1;
            }
            "mcp" => {
                let mut forwarded: Vec<String> = rest[index + 1..].to_vec();
                if json && !forwarded.iter().any(|arg| arg == "--json") {
                    forwarded.push("--json".to_owned());
                }
                return Some((forwarded, home));
            }
            _ => return None,
        }
    }
    None
}

fn run_mcp_dispatch(sub: &[String], home_flag: Option<&str>) -> ExitCode {
    if matches!(
        sub.first().map(String::as_str),
        Some("--help" | "-h" | "help")
    ) {
        println!("{MCP_HELP}");
        return ExitCode::SUCCESS;
    }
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
    if let Some(home) = home_flag {
        eprintln!(
            "ferryx-cli vault mcp: `--home {home}` selects the broker home and does not apply to \
             agent registration; set HOME instead"
        );
        return ExitCode::from(2);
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

/// Recognizes `status` after leading global flags, forwarding `--json` when present.
fn parse_status_args(rest: &[String]) -> Option<bool> {
    let mut json = false;
    let mut index = 0;
    while index < rest.len() {
        match rest[index].as_str() {
            "--json" => {
                json = true;
                index += 1;
            }
            "--home" => index += 2,
            argument if argument.starts_with("--home=") => index += 1,
            "status" => {
                return Some(json || rest[index + 1..].iter().any(|arg| arg == "--json"));
            }
            _ => return None,
        }
    }
    None
}

/// Recognizes `import-env` after leading global flags.
///
/// The verb is Ferryx's owner path for cloud provider migration, so `--home` is refused rather
/// than silently ignored: the daemon owns the vault home and reads the file there.
fn extract_import_env_args(rest: &[String]) -> Option<(Vec<String>, Option<String>)> {
    let mut index = 0;
    let mut home: Option<String> = None;
    while index < rest.len() {
        match rest[index].as_str() {
            "--json" => index += 1,
            "--home" => {
                home = rest.get(index + 1).cloned();
                index += 2;
            }
            argument if argument.starts_with("--home=") => {
                home = Some(argument["--home=".len()..].to_owned());
                index += 1;
            }
            "import-env" => return Some((rest[index + 1..].to_vec(), home)),
            _ => return None,
        }
    }
    None
}

/// Recognizes `join` after leading global flags, returning its own arguments and any `--home`.
fn extract_join_args(rest: &[String]) -> Option<(Vec<String>, Option<String>)> {
    let mut index = 0;
    let mut home: Option<String> = None;
    while index < rest.len() {
        match rest[index].as_str() {
            "--json" => index += 1,
            "--home" => {
                home = rest.get(index + 1).cloned();
                index += 2;
            }
            argument if argument.starts_with("--home=") => {
                home = Some(argument["--home=".len()..].to_owned());
                index += 1;
            }
            "join" => return Some((rest[index + 1..].to_vec(), home)),
            _ => return None,
        }
    }
    None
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
        Ok(mut value) => {
            // Best-effort enrichment with per-device sync route, lastSync, pendingCount, and
            // rotationPending from the daemon owner surface; silently skipped when only the agent
            // socket is running.
            if let Some(obj) = value.as_object_mut() {
                if let Ok(sync_status) = transport
                    .call(Surface::Owner, "sync.status", json!({}))
                    .await
                {
                    for key in [
                        "accountSyncEnabled",
                        "rotationPending",
                        "pendingRotationDeviceId",
                        "accountLastSync",
                        "accountPendingCount",
                        "devices",
                    ] {
                        if let Some(field) = sync_status.get(key) {
                            obj.insert(key.to_owned(), field.clone());
                        }
                    }
                }
            }
            Ok(value)
        }
        Err(CliError::BrokerUnavailable(_)) => transport.query_daemon_status().await,
        Err(error) => Err(error),
    }
}

/// Runs `ferryx-cli vault import-env [<file>] [--cleanup] [--json]`.
///
/// Only a path and two flags cross the daemon boundary; the values are read by the daemon from
/// the file the owner named, and the reply carries counts. The file is never removed.
fn run_import_env(args: Vec<String>, home_flag: Option<&str>) -> ExitCode {
    if let Some(home) = home_flag {
        eprintln!(
            "ferryx-cli vault import-env: `--home {home}` is not accepted; the daemon owns the \
             vault home and reads the env file there"
        );
        return ExitCode::from(2);
    }
    let mut path: Option<String> = None;
    let mut cleanup = false;
    let mut json_output = false;
    for arg in args {
        match arg.as_str() {
            "--cleanup" => cleanup = true,
            "--json" => json_output = true,
            flag if flag.starts_with('-') => {
                eprintln!("ferryx-cli vault import-env: unknown option `{flag}`");
                return ExitCode::from(2);
            }
            value if path.is_none() => path = Some(value.to_owned()),
            other => {
                eprintln!("ferryx-cli vault import-env: unexpected argument `{other}`");
                return ExitCode::from(2);
            }
        }
    }

    let mut params = json!({ "cleanup": cleanup });
    if let Some(path) = path {
        params["path"] = Value::String(path);
    }
    call_owner("cloud.migrate_secrets", params, json_output)
}

/// Runs `vault holder` and `vault approver`, which the daemon answers itself.
fn run_daemon_verb(verb: &str, rest: &[String]) -> ExitCode {
    let json_output = rest.iter().any(|arg| arg == "--json");
    let words: Vec<&str> = rest
        .iter()
        .map(String::as_str)
        .filter(|arg| *arg != "--json")
        .collect();
    match daemon_verb(&words) {
        Some((method, params)) => call_owner(method, params, json_output),
        None => {
            eprintln!("ferryx-cli vault {verb}: see `ferryx-cli vault --help`");
            ExitCode::from(2)
        }
    }
}

/// Maps the words after `vault` to an owner method.
fn daemon_verb(words: &[&str]) -> Option<(&'static str, Value)> {
    Some(match words {
        ["holder"] | ["holder", "show"] => ("holder.get", json!({})),
        ["holder", "use", host] => ("holder.set", json!({ "host_id": host })),
        ["holder", "local"] => ("holder.set", json!({ "host_id": null })),
        ["approver"] | ["approver", "list"] => ("approver.list", json!({})),
        ["approver", "requests"] => ("approver.requests", json!({})),
        ["approver", "accept", id] => ("approver.accept", json!({ "id": id })),
        ["approver", "dismiss", id] => ("approver.dismiss", json!({ "id": id })),
        ["approver", "remove", id] => ("approver.remove", json!({ "id": id })),
        _ => return None,
    })
}

fn call_owner(method: &str, params: Value, json_output: bool) -> ExitCode {
    let runtime = match build_runtime() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("ferryx-cli vault: runtime init failed: {error}");
            return ExitCode::from(4);
        }
    };
    let transport = FerryxVaultTransport::from_env();
    let result = runtime.block_on(transport.call(Surface::Owner, method, params));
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
fn write_value(out: &mut dyn io::Write, value: &Value, json_output: bool) -> io::Result<()> {
    if json_output {
        serde_json::to_writer(&mut *out, value).map_err(io::Error::other)?;
        return writeln!(out);
    }
    match value {
        Value::Object(map) => {
            for (key, field) in map {
                if key == "devices" {
                    if let Value::Array(devices) = field {
                        for device in devices {
                            let id = device
                                .get("deviceId")
                                .and_then(Value::as_str)
                                .unwrap_or("-");
                            let name = device.get("name").and_then(Value::as_str).unwrap_or("");
                            let route = device
                                .get("route")
                                .and_then(Value::as_str)
                                .unwrap_or("none");
                            let pending = device
                                .get("pendingCount")
                                .and_then(Value::as_u64)
                                .unwrap_or(0);
                            let last_sync = device
                                .get("lastSync")
                                .and_then(Value::as_u64)
                                .map_or_else(|| "never".to_owned(), |ts| ts.to_string());
                            writeln!(
                                out,
                                "device {id} ({name}): lastSync={last_sync} route={route} pending={pending}"
                            )?;
                        }
                        continue;
                    }
                }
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

#[cfg(all(test, unix))]
pub(super) fn test_run_vault_cli_with_endpoints(
    args: &[String],
    agent_socket: &std::path::Path,
    daemon_socket: &std::path::Path,
) -> ExitCode {
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = ENV_LOCK.lock().expect("vault CLI env lock");
    let previous_socket = std::env::var_os("KEYFERRYX_SOCKET");
    let previous_runtime = std::env::var_os("FERRYX_RUNTIME_DIR");
    // `get_socket_path()` always resolves to `FERRYX_RUNTIME_DIR/daemon.sock`, so every test that
    // injects a daemon endpoint must place it at that exact path under an isolated runtime dir.
    std::env::set_var("KEYFERRYX_SOCKET", agent_socket);
    std::env::set_var(
        "FERRYX_RUNTIME_DIR",
        daemon_socket
            .parent()
            .unwrap_or_else(|| std::path::Path::new("/")),
    );
    let code = run_vault_cli(args);
    match previous_socket {
        Some(value) => std::env::set_var("KEYFERRYX_SOCKET", value),
        None => std::env::remove_var("KEYFERRYX_SOCKET"),
    }
    match previous_runtime {
        Some(value) => std::env::set_var("FERRYX_RUNTIME_DIR", value),
        None => std::env::remove_var("FERRYX_RUNTIME_DIR"),
    }
    code
}
