//! CLI for daemon-owned browser sync:
//! `ferryx-cli browser sync <status|enable|recover|now|disable>`.
//!
//! Security invariant: the recovery secret is NEVER printed to stdout or stderr unless
//! `enable --show-secret` is explicitly passed.

use serde_json::{json, Value};

use crate::daemon::client::DaemonClient;
use crate::daemon::protocol::BrowserSyncOp;

pub const BROWSER_SYNC_CLI_USAGE: &str =
    "usage: ferryx-cli browser sync <status|enable [--device-name <name>] [--show-secret] [--replace-account]|recover <secret>|now|disable [--delete-server-data]> [--json]";

/// Route sentinel returned by `parse_browser_cli` when `browser sync` is invoked directly.
pub(crate) const BROWSER_SYNC_ROUTE: &str = "`browser sync` is handled by parse_browser_sync_cli";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrowserSyncCliCommand {
    Status {
        json: bool,
    },
    Enable {
        device_name: Option<String>,
        show_secret: bool,
        replace_account: bool,
        json: bool,
    },
    Recover {
        secret: String,
        json: bool,
    },
    Now {
        json: bool,
    },
    Disable {
        delete_server_data: bool,
        json: bool,
    },
}

/// Parses `ferryx-cli browser sync <status|enable|recover|now|disable> ...`; returns `None` for
/// any other `browser` subcommand.
pub fn parse_browser_sync_cli<I, T>(args: I) -> Option<Result<BrowserSyncCliCommand, String>>
where
    I: IntoIterator<Item = T>,
    T: AsRef<str>,
{
    let args: Vec<String> = args
        .into_iter()
        .map(|arg| arg.as_ref().to_string())
        .collect();
    if args.get(1).is_none_or(|arg| arg != "browser") || args.get(2).is_none_or(|arg| arg != "sync")
    {
        return None;
    }
    Some(parse_browser_sync_subcommand(&args[3..]))
}

fn parse_browser_sync_subcommand(args: &[String]) -> Result<BrowserSyncCliCommand, String> {
    let sub = args
        .first()
        .map(String::as_str)
        .ok_or_else(|| BROWSER_SYNC_CLI_USAGE.to_string())?;
    let rest = &args[1..];
    match sub {
        "status" => {
            let mut json_out = false;
            for arg in rest {
                match arg.as_str() {
                    "--json" => json_out = true,
                    other => {
                        return Err(format!("unknown option {other}; {BROWSER_SYNC_CLI_USAGE}"))
                    }
                }
            }
            Ok(BrowserSyncCliCommand::Status { json: json_out })
        }
        "enable" => {
            let mut device_name = None;
            let mut show_secret = false;
            let mut replace_account = false;
            let mut json_out = false;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--show-secret" => {
                        show_secret = true;
                        i += 1;
                    }
                    "--replace-account" => {
                        replace_account = true;
                        i += 1;
                    }
                    "--json" => {
                        json_out = true;
                        i += 1;
                    }
                    "--device-name" | "--name" => {
                        let value = rest
                            .get(i + 1)
                            .filter(|v| !v.starts_with("--"))
                            .ok_or_else(|| format!("missing value for {}", rest[i]))?;
                        device_name = Some(value.clone());
                        i += 2;
                    }
                    other => {
                        return Err(format!("unknown option {other}; {BROWSER_SYNC_CLI_USAGE}"))
                    }
                }
            }
            Ok(BrowserSyncCliCommand::Enable {
                device_name,
                show_secret,
                replace_account,
                json: json_out,
            })
        }
        "recover" => {
            let mut secret = None;
            let mut json_out = false;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--json" => {
                        json_out = true;
                        i += 1;
                    }
                    "--secret" => {
                        let value = rest
                            .get(i + 1)
                            .filter(|v| !v.starts_with("--"))
                            .ok_or_else(|| "missing value for --secret".to_string())?;
                        secret = Some(value.clone());
                        i += 2;
                    }
                    other if other.starts_with("--") => {
                        return Err(format!("unknown option {other}; {BROWSER_SYNC_CLI_USAGE}"));
                    }
                    positional => {
                        if secret.is_some() {
                            return Err(format!(
                                "unexpected extra argument {positional}; {BROWSER_SYNC_CLI_USAGE}"
                            ));
                        }
                        secret = Some(positional.to_string());
                        i += 1;
                    }
                }
            }
            let secret = secret
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| format!("missing recovery secret; {BROWSER_SYNC_CLI_USAGE}"))?;
            Ok(BrowserSyncCliCommand::Recover {
                secret,
                json: json_out,
            })
        }
        "now" => {
            let mut json_out = false;
            for arg in rest {
                match arg.as_str() {
                    "--json" => json_out = true,
                    other => {
                        return Err(format!("unknown option {other}; {BROWSER_SYNC_CLI_USAGE}"))
                    }
                }
            }
            Ok(BrowserSyncCliCommand::Now { json: json_out })
        }
        "disable" => {
            let mut delete_server_data = false;
            let mut json_out = false;
            for arg in rest {
                match arg.as_str() {
                    "--delete-server-data" => delete_server_data = true,
                    "--json" => json_out = true,
                    other => {
                        return Err(format!("unknown option {other}; {BROWSER_SYNC_CLI_USAGE}"))
                    }
                }
            }
            Ok(BrowserSyncCliCommand::Disable {
                delete_server_data,
                json: json_out,
            })
        }
        _ => Err(BROWSER_SYNC_CLI_USAGE.to_string()),
    }
}

/// Executes a parsed `browser sync` command against `client` and returns formatted stdout output.
pub async fn execute_browser_sync_cli(
    client: &DaemonClient,
    command: BrowserSyncCliCommand,
) -> Result<String, String> {
    let value = match &command {
        BrowserSyncCliCommand::Status { .. } => client
            .browser_sync_call(BrowserSyncOp::Status)
            .await
            .map_err(|e| format!("{}: {}", e.code, e.message))?,
        BrowserSyncCliCommand::Enable {
            device_name,
            show_secret,
            replace_account,
            ..
        } => {
            let mut reply = client
                .browser_sync_call(BrowserSyncOp::Enable {
                    device_name: device_name.clone().unwrap_or_default(),
                    show_secret: *show_secret,
                    adopt_different_account: *replace_account,
                })
                .await
                .map_err(|e| format!("{}: {}", e.code, e.message))?;
            if *show_secret
                && reply.get("outcome").and_then(Value::as_str) == Some("joined")
                && reply.get("recoverySecret").is_none()
            {
                if let Ok(Value::String(secret)) = client
                    .browser_sync_call(BrowserSyncOp::RecoverySecret)
                    .await
                {
                    if let Some(obj) = reply.as_object_mut() {
                        obj.insert("recoverySecret".into(), Value::String(secret));
                    }
                }
            }
            reply
        }
        BrowserSyncCliCommand::Recover { secret, .. } => {
            client
                .browser_sync_call(BrowserSyncOp::Recover {
                    secret: secret.clone(),
                })
                .await
                .map_err(|e| format!("{}: {}", e.code, e.message))?;
            json!({ "recovered": true })
        }
        BrowserSyncCliCommand::Now { .. } => client
            .browser_sync_call(BrowserSyncOp::Now)
            .await
            .map_err(|e| format!("{}: {}", e.code, e.message))?,
        BrowserSyncCliCommand::Disable {
            delete_server_data, ..
        } => {
            client
                .browser_sync_call(BrowserSyncOp::Disable {
                    delete_server_data: *delete_server_data,
                })
                .await
                .map_err(|e| format!("{}: {}", e.code, e.message))?;
            json!({ "disabled": true, "deleteServerData": delete_server_data })
        }
    };
    format_browser_sync_output(&command, &value)
}

/// Formats a daemon response for `ferryx-cli browser sync`.
///
/// Guarantees that the recovery secret is NEVER included unless `Enable { show_secret: true, .. }`.
pub fn format_browser_sync_output(
    command: &BrowserSyncCliCommand,
    value: &Value,
) -> Result<String, String> {
    match command {
        BrowserSyncCliCommand::Status { json: true } => {
            serde_json::to_string_pretty(value).map_err(|e| e.to_string())
        }
        BrowserSyncCliCommand::Status { json: false } => {
            let state = value
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let signed_in = value
                .get("signedIn")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let enabled = value
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let has_key = value
                .get("hasKey")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let opted_out = value
                .get("optedOut")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let account_id = value.get("accountId").and_then(Value::as_str).unwrap_or("");
            let device_id = value.get("deviceId").and_then(Value::as_str).unwrap_or("");
            let daemon_cursor = value
                .get("daemonCursor")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let state_cursor = value
                .get("stateCursor")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let mut lines = vec![
                format!("state: {state}"),
                format!("signedIn: {signed_in}"),
                format!("enabled: {enabled}"),
                format!("hasKey: {has_key}"),
                format!("optedOut: {opted_out}"),
            ];
            if !account_id.is_empty() {
                lines.push(format!("accountId: {account_id}"));
            }
            if !device_id.is_empty() {
                lines.push(format!("deviceId: {device_id}"));
            }
            lines.push(format!(
                "cursors: daemon={daemon_cursor} legacy={state_cursor}"
            ));
            if let Some(last_sync) = value.get("lastSyncAt").and_then(Value::as_i64) {
                lines.push(format!("lastSyncAt: {last_sync}"));
            }
            if let Some(err) = value.get("lastError").and_then(Value::as_object) {
                let code = err.get("code").and_then(Value::as_str).unwrap_or("ERROR");
                let msg = err.get("message").and_then(Value::as_str).unwrap_or("");
                lines.push(format!("lastError: {code}: {msg}"));
            }
            Ok(lines.join("\n"))
        }
        BrowserSyncCliCommand::Enable {
            show_secret,
            json: json_out,
            ..
        } => {
            let mut sanitized = value.clone();
            if !show_secret {
                if let Some(obj) = sanitized.as_object_mut() {
                    let removed = obj.remove("recoverySecret").is_some()
                        | obj.remove("recovery_secret").is_some();
                    if removed {
                        obj.insert("recoverySecretRedacted".into(), Value::Bool(true));
                    }
                }
            }
            if *json_out {
                return serde_json::to_string_pretty(&sanitized).map_err(|e| e.to_string());
            }
            let outcome = sanitized
                .get("outcome")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            match outcome {
                "created" => {
                    if *show_secret {
                        if let Some(secret) =
                            sanitized.get("recoverySecret").and_then(Value::as_str)
                        {
                            return Ok(format!(
                                "Browser sync enabled (created new account sync key).\nrecoverySecret: {secret}"
                            ));
                        }
                    }
                    Ok("Browser sync enabled (created new account sync key). Recovery secret hidden; pass --show-secret to display it.".to_string())
                }
                "joined" => {
                    if *show_secret {
                        if let Some(secret) =
                            sanitized.get("recoverySecret").and_then(Value::as_str)
                        {
                            return Ok(format!(
                                "Browser sync enabled (joined existing account sync key).\nrecoverySecret: {secret}"
                            ));
                        }
                    }
                    Ok("Browser sync enabled (joined existing account sync key).".to_string())
                }
                "needsKey" => Ok(
                    "Browser sync enabled, waiting for sync key (approve this vault device or run `ferryx-cli browser sync recover <secret>`)."
                        .to_string(),
                ),
                other => Ok(format!("Browser sync enable outcome: {other}")),
            }
        }
        BrowserSyncCliCommand::Recover { json: true, .. } => {
            serde_json::to_string_pretty(value).map_err(|e| e.to_string())
        }
        BrowserSyncCliCommand::Recover { json: false, .. } => {
            Ok("Browser sync key recovered; syncing now.".to_string())
        }
        BrowserSyncCliCommand::Now { json: true } => {
            serde_json::to_string_pretty(value).map_err(|e| e.to_string())
        }
        BrowserSyncCliCommand::Now { json: false } => {
            if value.is_null() {
                return Ok("Browser sync idle (nothing synced).".to_string());
            }
            let pulled = value.get("pulled").and_then(Value::as_u64).unwrap_or(0);
            let uploaded = value.get("uploaded").and_then(Value::as_u64).unwrap_or(0);
            let keys_shared = value.get("keysShared").and_then(Value::as_u64).unwrap_or(0);
            Ok(format!(
                "Browser sync complete: pulled={pulled} uploaded={uploaded} keysShared={keys_shared}"
            ))
        }
        BrowserSyncCliCommand::Disable { json: true, .. } => {
            serde_json::to_string_pretty(value).map_err(|e| e.to_string())
        }
        BrowserSyncCliCommand::Disable {
            delete_server_data,
            json: false,
        } => {
            if *delete_server_data {
                Ok("Browser sync disabled and server sync data deleted.".to_string())
            } else {
                Ok("Browser sync disabled on this device.".to_string())
            }
        }
    }
}

/// Entry point invoked by `cli::dispatch::run_browser`.
pub fn run_browser_sync_cli(command: BrowserSyncCliCommand) -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let client = DaemonClient::new();
    let output = runtime.block_on(execute_browser_sync_cli(&client, command))?;
    println!("{output}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_browser_sync_subcommands_and_flags() {
        assert_eq!(
            parse_browser_sync_cli(["ferryx-cli", "browser", "sync", "status"]),
            Some(Ok(BrowserSyncCliCommand::Status { json: false }))
        );
        assert_eq!(
            parse_browser_sync_cli(["ferryx-cli", "browser", "sync", "status", "--json"]),
            Some(Ok(BrowserSyncCliCommand::Status { json: true }))
        );
        assert_eq!(
            parse_browser_sync_cli([
                "ferryx-cli",
                "browser",
                "sync",
                "enable",
                "--device-name",
                "Workstation",
                "--show-secret",
                "--replace-account",
            ]),
            Some(Ok(BrowserSyncCliCommand::Enable {
                device_name: Some("Workstation".into()),
                show_secret: true,
                replace_account: true,
                json: false,
            }))
        );
        assert_eq!(
            parse_browser_sync_cli(["ferryx-cli", "browser", "sync", "recover", "FXS1-AAAA-BBBB",]),
            Some(Ok(BrowserSyncCliCommand::Recover {
                secret: "FXS1-AAAA-BBBB".into(),
                json: false,
            }))
        );
        assert_eq!(
            parse_browser_sync_cli(["ferryx-cli", "browser", "sync", "now"]),
            Some(Ok(BrowserSyncCliCommand::Now { json: false }))
        );
        assert_eq!(
            parse_browser_sync_cli([
                "ferryx-cli",
                "browser",
                "sync",
                "disable",
                "--delete-server-data",
            ]),
            Some(Ok(BrowserSyncCliCommand::Disable {
                delete_server_data: true,
                json: false,
            }))
        );
        assert!(parse_browser_sync_cli(["ferryx-cli", "browser", "list"]).is_none());
        assert!(parse_browser_sync_cli(["ferryx-cli", "browser", "sync"])
            .unwrap()
            .is_err());
        assert!(
            parse_browser_sync_cli(["ferryx-cli", "browser", "sync", "recover"])
                .unwrap()
                .is_err()
        );
    }

    #[test]
    fn enable_formatter_hides_recovery_secret_unless_show_secret_flag_is_set() {
        let secret = "FXS1-SECRET-NEVER-LEAK-BY-DEFAULT";
        let payload = json!({
            "outcome": "created",
            "recoverySecret": secret,
        });

        let hidden_text = format_browser_sync_output(
            &BrowserSyncCliCommand::Enable {
                device_name: None,
                show_secret: false,
                replace_account: false,
                json: false,
            },
            &payload,
        )
        .unwrap();
        assert!(!hidden_text.contains(secret));
        assert!(!hidden_text.contains("FXS1-"));

        let hidden_json = format_browser_sync_output(
            &BrowserSyncCliCommand::Enable {
                device_name: None,
                show_secret: false,
                replace_account: false,
                json: true,
            },
            &payload,
        )
        .unwrap();
        assert!(!hidden_json.contains(secret));
        assert!(hidden_json.contains("recoverySecretRedacted"));

        let shown_text = format_browser_sync_output(
            &BrowserSyncCliCommand::Enable {
                device_name: None,
                show_secret: true,
                replace_account: false,
                json: false,
            },
            &payload,
        )
        .unwrap();
        assert!(shown_text.contains(secret));

        let shown_json = format_browser_sync_output(
            &BrowserSyncCliCommand::Enable {
                device_name: None,
                show_secret: true,
                replace_account: false,
                json: true,
            },
            &payload,
        )
        .unwrap();
        assert!(shown_json.contains(secret));
    }
}
