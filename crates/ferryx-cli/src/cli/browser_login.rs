//! CLI for one-shot single-site login handoff between paired machines (plan todo 15):
//! `ferryx-cli browser login send --browser-id <id> --to <host> [--json]`.
//!
//! Sends `DaemonRequest::BrowserLoginSend` to the local daemon, which runs local OS presence,
//! exports cookies + `localStorage` for ONLY the tab's registrable domain in memory, seals to
//! the target machine's vault X25519 key, signs with this machine's vault Ed25519 key, and
//! delivers directly over the paired-host channel. Never logs cookies, storage, or secrets.

use crate::browser::login_handoff::{LoginHandoffOutcome, LoginHandoffResult};
use crate::daemon::client::DaemonClient;
use crate::daemon::protocol::{DaemonRequest, DaemonResponse};

pub const BROWSER_LOGIN_CLI_USAGE: &str =
    "usage: ferryx-cli browser login send --browser-id <id> --to <host> [--json]";

/// Route sentinel returned by `parse_browser_cli` when `browser login` is invoked directly.
pub(crate) const BROWSER_LOGIN_ROUTE: &str =
    "`browser login` is handled by parse_browser_login_cli";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrowserLoginCliCommand {
    Send {
        browser_id: String,
        target_host: String,
        json: bool,
    },
}

/// Parses `ferryx-cli browser login send --browser-id <id> --to <host> [--json]`; returns `None`
/// for any other `browser` subcommand.
pub fn parse_browser_login_cli<I, T>(args: I) -> Option<Result<BrowserLoginCliCommand, String>>
where
    I: IntoIterator<Item = T>,
    T: AsRef<str>,
{
    let args: Vec<String> = args
        .into_iter()
        .map(|arg| arg.as_ref().to_string())
        .collect();
    if args.get(1).is_none_or(|arg| arg != "browser")
        || args.get(2).is_none_or(|arg| arg != "login")
    {
        return None;
    }
    Some(parse_browser_login_subcommand(&args[3..]))
}

fn parse_browser_login_subcommand(args: &[String]) -> Result<BrowserLoginCliCommand, String> {
    let sub = args
        .first()
        .map(String::as_str)
        .ok_or_else(|| BROWSER_LOGIN_CLI_USAGE.to_string())?;
    if sub != "send" {
        return Err(BROWSER_LOGIN_CLI_USAGE.to_string());
    }
    let rest = &args[1..];
    let mut browser_id: Option<String> = None;
    let mut target_host: Option<String> = None;
    let mut json_out = false;
    let mut i = 0;
    while i < rest.len() {
        let arg = rest[i].as_str();
        if arg == "--json" {
            json_out = true;
            i += 1;
        } else if arg == "--browser-id" {
            let value = rest
                .get(i + 1)
                .filter(|v| !v.starts_with("--") && !v.trim().is_empty())
                .ok_or_else(|| {
                    format!("missing value for --browser-id; {BROWSER_LOGIN_CLI_USAGE}")
                })?;
            browser_id = Some(value.trim().to_owned());
            i += 2;
        } else if let Some(value) = arg.strip_prefix("--browser-id=") {
            if value.trim().is_empty() {
                return Err(format!(
                    "missing value for --browser-id; {BROWSER_LOGIN_CLI_USAGE}"
                ));
            }
            browser_id = Some(value.trim().to_owned());
            i += 1;
        } else if arg == "--to" {
            let value = rest
                .get(i + 1)
                .filter(|v| !v.starts_with("--") && !v.trim().is_empty())
                .ok_or_else(|| format!("missing value for --to; {BROWSER_LOGIN_CLI_USAGE}"))?;
            target_host = Some(value.trim().to_owned());
            i += 2;
        } else if let Some(value) = arg.strip_prefix("--to=") {
            if value.trim().is_empty() {
                return Err(format!("missing value for --to; {BROWSER_LOGIN_CLI_USAGE}"));
            }
            target_host = Some(value.trim().to_owned());
            i += 1;
        } else {
            return Err(format!("unknown argument {arg}; {BROWSER_LOGIN_CLI_USAGE}"));
        }
    }

    let browser_id = browser_id
        .ok_or_else(|| format!("missing required --browser-id; {BROWSER_LOGIN_CLI_USAGE}"))?;
    let target_host =
        target_host.ok_or_else(|| format!("missing required --to; {BROWSER_LOGIN_CLI_USAGE}"))?;

    Ok(BrowserLoginCliCommand::Send {
        browser_id,
        target_host,
        json: json_out,
    })
}

/// Executes a parsed `browser login send` command against `client` and returns formatted stdout.
pub async fn execute_browser_login_cli(
    client: &DaemonClient,
    command: BrowserLoginCliCommand,
) -> Result<String, String> {
    let BrowserLoginCliCommand::Send {
        browser_id,
        target_host,
        json,
    } = command;
    let reply = client
        .send_request_one_shot(DaemonRequest::BrowserLoginSend {
            browser_id,
            target_host: target_host.clone(),
        })
        .await
        .map_err(|e| format!("{}: {}", e.code, e.message))?;
    match reply {
        DaemonResponse::BrowserLoginSendOk { result } => {
            let parsed: LoginHandoffResult = serde_json::from_value(result)
                .map_err(|e| format!("invalid login handoff result: {e}"))?;
            format_browser_login_output(&parsed, &target_host, json)
        }
        DaemonResponse::Error {
            message,
            code,
            details: _,
        } => {
            let code = code.unwrap_or_else(|| "LOGIN_HANDOFF_FAILED".to_owned());
            Err(format!("{code}: {message}"))
        }
        other => Err(format!("unexpected daemon response: {other:?}")),
    }
}

/// Formats a [`LoginHandoffResult`] for CLI output (text or JSON). Never prints cookies or secrets.
pub fn format_browser_login_output(
    result: &LoginHandoffResult,
    target_host: &str,
    json: bool,
) -> Result<String, String> {
    if json {
        return serde_json::to_string_pretty(result).map_err(|e| e.to_string());
    }
    let summary = match result.outcome {
        LoginHandoffOutcome::Works => format!(
            "Login for {} sent to {} (profile {}) and active.",
            result.registrable_domain, target_host, result.profile_id
        ),
        LoginHandoffOutcome::Refused => format!(
            "{} could not reuse login for {} (profile {}): {}. Try View live on {} or Sign in with Vault.",
            target_host, result.registrable_domain, result.profile_id, result.message, target_host
        ),
        LoginHandoffOutcome::Unknown => format!(
            "Login for {} sent to {} (profile {}); status unknown.",
            result.registrable_domain, target_host, result.profile_id
        ),
    };
    Ok(summary)
}

/// Entry point invoked by `cli::dispatch::run_browser`.
pub fn run_browser_login_cli(command: BrowserLoginCliCommand) -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let client = DaemonClient::new();
    let output = runtime.block_on(execute_browser_login_cli(&client, command))?;
    println!("{output}");
    Ok(())
}
