//! `ferryx-cli agent-accounts quota [--host <id>] [--provider claude|codex] [--json]`
//!
//! Exposes remaining Claude/Codex account quotas for local and paired remote hosts.
//! Local reads load `ferryx-agent-accounts` via blocking I/O and project through
//! `ferryx_agent_accounts::view::accounts_view`; remote reads call `GET /api/v1/agent-accounts`
//! through the daemon's paired-host operation with Todo 2's 30s restart resilience.
//! All outputs are strictly redacted: credentials, OAuth tokens, cookies, and local home paths
//! never appear in CLI payloads.

use std::io::Write;
use std::time::Duration;

use ferryx_agent_accounts::{
    project_accounts_quota, redact_quota_text, view::accounts_view, AccountProvider,
    AgentAccountStore, AgentAccountsQuotaView, AgentAccountsView, QuotaStatus,
};
use serde_json::{json, Value};

use crate::paired_host::client::{Operation, OperationRequest, OperationResult};
use crate::paired_host::inventory::AuthStatus;

pub const EXIT_OK: i32 = 0;
pub const EXIT_FAILURE: i32 = 1;
pub const EXIT_INVALID: i32 = 2;
pub const EXIT_NOT_FOUND: i32 = 3;
pub const EXIT_REFUSED: i32 = 4;

pub const AGENT_ACCOUNTS_USAGE: &str = "\
usage:
  ferryx-cli agent-accounts quota [--host <id>] [--provider claude|codex] [--json]
  ferryx-cli <host> agent-accounts quota [--provider claude|codex] [--json]";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentAccountsQuotaCommand {
    pub host: Option<String>,
    pub provider: Option<AccountProvider>,
    pub json: bool,
    pub daemon_wait: Duration,
}

fn parse_provider(raw: &str) -> Result<AccountProvider, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "claude" => Ok(AccountProvider::Claude),
        "codex" => Ok(AccountProvider::Codex),
        other => Err(format!(
            "unsupported --provider `{other}` (expected `claude` or `codex`)"
        )),
    }
}

pub fn parse_agent_accounts_cli(args: &[String]) -> Result<AgentAccountsQuotaCommand, String> {
    let (stripped, daemon_wait) = crate::cli::extract_daemon_wait_args(args.iter().cloned())?;
    let mut i = 2;
    let mut subcommand: Option<&str> = None;
    let mut host: Option<String> = None;
    let mut provider: Option<AccountProvider> = None;
    let mut json = false;

    while i < stripped.len() {
        let arg = stripped[i].as_str();
        match arg {
            "--help" | "-h" => return Err(AGENT_ACCOUNTS_USAGE.to_owned()),
            "--json" => {
                json = true;
                i += 1;
            }
            "--host" => {
                let value = stripped
                    .get(i + 1)
                    .map(|v| v.trim())
                    .filter(|v| !v.is_empty())
                    .ok_or_else(|| "--host requires a non-empty host id".to_owned())?;
                host = Some(value.to_owned());
                i += 2;
            }
            "--provider" => {
                let value = stripped
                    .get(i + 1)
                    .ok_or_else(|| "--provider requires `claude` or `codex`".to_owned())?;
                provider = Some(parse_provider(value)?);
                i += 2;
            }
            other if other.starts_with("--host=") => {
                let value = other.trim_start_matches("--host=").trim();
                if value.is_empty() {
                    return Err("--host requires a non-empty host id".to_owned());
                }
                host = Some(value.to_owned());
                i += 1;
            }
            other if other.starts_with("--provider=") => {
                let value = other.trim_start_matches("--provider=");
                provider = Some(parse_provider(value)?);
                i += 1;
            }
            other if other.starts_with('-') => {
                return Err(format!(
                    "unknown flag `{other}`\n{AGENT_ACCOUNTS_USAGE}"
                ));
            }
            other => {
                if subcommand.is_none() {
                    subcommand = Some(other);
                    i += 1;
                } else {
                    return Err(format!(
                        "unexpected argument `{other}`\n{AGENT_ACCOUNTS_USAGE}"
                    ));
                }
            }
        }
    }

    match subcommand {
        Some("quota") => Ok(AgentAccountsQuotaCommand {
            host,
            provider,
            json,
            daemon_wait,
        }),
        Some(other) => Err(format!(
            "unknown subcommand `{other}` (expected `quota`)\n{AGENT_ACCOUNTS_USAGE}"
        )),
        None => Err(AGENT_ACCOUNTS_USAGE.to_owned()),
    }
}

fn write_error<WOut: Write, WErr: Write>(
    json_mode: bool,
    code: &str,
    message: &str,
    exit_code: i32,
    out: &mut WOut,
    err: &mut WErr,
) -> i32 {
    let safe_message = redact_quota_text(message);
    if json_mode {
        let _ = writeln!(
            out,
            "{}",
            json!({
                "ok": false,
                "code": code,
                "message": safe_message,
            })
        );
    } else {
        let _ = writeln!(err, "{code}: {safe_message}");
    }
    exit_code
}

fn format_status_label(status: &QuotaStatus) -> String {
    match status {
        QuotaStatus::Fresh => "fresh".to_owned(),
        QuotaStatus::Stale => "stale".to_owned(),
        QuotaStatus::Unknown => "unknown".to_owned(),
        QuotaStatus::ProbeDisabled => "probeDisabled".to_owned(),
        QuotaStatus::ProbeBlocked { reason } => format!("probeBlocked({reason})"),
        QuotaStatus::ProbeError { code } => format!("probeError({code})"),
    }
}

fn format_pct(value: Option<f64>) -> String {
    match value {
        Some(pct) => format!("{pct:.1}%"),
        None => "-".to_owned(),
    }
}

fn write_quota_output<WOut: Write>(
    quota: &AgentAccountsQuotaView,
    json_mode: bool,
    out: &mut WOut,
) -> i32 {
    if json_mode {
        match serde_json::to_string_pretty(quota) {
            Ok(rendered) => {
                let _ = writeln!(out, "{rendered}");
                EXIT_OK
            }
            Err(error) => {
                let _ = writeln!(
                    out,
                    "{}",
                    json!({
                        "ok": false,
                        "code": "SERIALIZE_ERROR",
                        "message": redact_quota_text(&error.to_string()),
                    })
                );
                EXIT_FAILURE
            }
        }
    } else {
        if quota.accounts.is_empty() {
            let _ = writeln!(out, "No agent accounts configured on host `{}`.", quota.host);
            return EXIT_OK;
        }
        let _ = writeln!(
            out,
            "Agent account quotas (host: {}):",
            quota.host
        );
        for account in &quota.accounts {
            let enabled = if account.enabled { "enabled" } else { "disabled" };
            let blocked = if account.quota_blocked {
                " [quota-blocked]"
            } else {
                ""
            };
            let _ = writeln!(
                out,
                "  {} ({}) [{}]{}: 5h={} weekly={} status={}",
                account.id,
                account.provider.as_str(),
                enabled,
                blocked,
                format_pct(account.five_hour_remaining_pct),
                format_pct(account.weekly_remaining_pct),
                format_status_label(&account.status),
            );
        }
        EXIT_OK
    }
}

/// Pure local quota read from a given `AgentAccountStore` and timestamp (testable without env).
pub fn read_local_quota_from_store(
    store: &AgentAccountStore,
    provider: Option<AccountProvider>,
    now_ms: u64,
) -> Result<AgentAccountsQuotaView, ferryx_agent_accounts::AccountError> {
    let file = store.load()?;
    let view = accounts_view(file, now_ms);
    Ok(project_accounts_quota(view, "local", provider, now_ms))
}

/// Remote quota read through a `DaemonClient` using `Operation::AgentAccounts`
/// (`GET /api/v1/agent-accounts`) with Todo 2's 30s daemon restart resilience.
pub async fn fetch_remote_quota_via_daemon(
    client: &crate::daemon::DaemonClient,
    host_ref_name: &str,
    provider: Option<AccountProvider>,
    now_ms: u64,
) -> Result<AgentAccountsQuotaView, (&'static str, String, i32)> {
    let hosts = client.paired_host_list().await.map_err(|error| {
        let exit = if error.code == crate::daemon::DAEMON_ACCESS_DENIED {
            EXIT_REFUSED
        } else {
            EXIT_FAILURE
        };
        ("DAEMON_UNAVAILABLE", error.message, exit)
    })?;
    let host = crate::cli::host_ref::resolve_host(&hosts, host_ref_name)
        .map_err(|miss| (miss.code, miss.message.clone(), miss.exit_code()))?;
    if host.auth_status != AuthStatus::Paired {
        return Err((
            "UNAUTHORIZED",
            "machine authorization required for this paired host".to_owned(),
            EXIT_REFUSED,
        ));
    }
    let response = client
        .paired_host_operation(OperationRequest {
            host_id: host.host_id.clone(),
            generation: host.generation,
            operation: Operation::AgentAccounts,
        })
        .await
        .map_err(|error| {
            let code = if error.code == "UNAUTHORIZED" || error.code == "FORBIDDEN" {
                EXIT_REFUSED
            } else if error.code == "HOST_NOT_FOUND" || error.code == "NOT_FOUND" {
                EXIT_NOT_FOUND
            } else {
                EXIT_FAILURE
            };
            (
                "REMOTE_QUOTA_FAILED",
                format!("remote host `{}` returned {}", host.host_id, error.code),
                code,
            )
        })?;

    let raw_value: Value = match response.result {
        OperationResult::AgentAccounts(value) => value,
        other => {
            return Err((
                "INTERNAL",
                format!("unexpected paired-host result for agent-accounts: {other:?}"),
                EXIT_FAILURE,
            ));
        }
    };
    let view: AgentAccountsView = serde_json::from_value(raw_value).map_err(|_| {
        (
            "INVALID_REMOTE_RESPONSE",
            "remote host returned an invalid agent-accounts payload".to_owned(),
            EXIT_FAILURE,
        )
    })?;
    Ok(project_accounts_quota(view, host.host_id, provider, now_ms))
}

async fn execute_agent_accounts_cli<WOut: Write, WErr: Write>(
    cmd: &AgentAccountsQuotaCommand,
    out: &mut WOut,
    err: &mut WErr,
) -> i32 {
    let now_ms = ferryx_agent_accounts::now_ms();
    match &cmd.host {
        None => {
            let provider = cmd.provider;
            let loaded = ferryx_foundation::blocking::run_blocking(move || {
                let store = AgentAccountStore::from_env()?;
                Ok(read_local_quota_from_store(&store, provider, now_ms)?)
            })
            .await;
            match loaded {
                Ok(quota) => write_quota_output(&quota, cmd.json, out),
                Err(error) => write_error(
                    cmd.json,
                    "ACCOUNT_QUOTA_ERROR",
                    &error.message,
                    EXIT_FAILURE,
                    out,
                    err,
                ),
            }
        }
        Some(host_name) => {
            let client = crate::daemon::DaemonClient::existing_only(cmd.daemon_wait);
            match fetch_remote_quota_via_daemon(&client, host_name, cmd.provider, now_ms).await {
                Ok(quota) => write_quota_output(&quota, cmd.json, out),
                Err((code, message, exit_code)) => {
                    write_error(cmd.json, code, &message, exit_code, out, err)
                }
            }
        }
    }
}

/// Entrypoint for `ferryx-cli agent-accounts ...`; returns the process exit code.
pub fn run_agent_accounts_cli(args: &[String]) -> i32 {
    let mut stdout = std::io::stdout();
    let mut stderr = std::io::stderr();
    let cmd = match parse_agent_accounts_cli(args) {
        Ok(cmd) => cmd,
        Err(message) => {
            let json_mode = args.iter().any(|arg| arg == "--json");
            return write_error(
                json_mode,
                "INVALID_USAGE",
                &message,
                EXIT_INVALID,
                &mut stdout,
                &mut stderr,
            );
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(error) => {
            return write_error(
                cmd.json,
                "RUNTIME_ERROR",
                &error.to_string(),
                EXIT_FAILURE,
                &mut stdout,
                &mut stderr,
            );
        }
    };
    runtime.block_on(execute_agent_accounts_cli(&cmd, &mut stdout, &mut stderr))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferryx_agent_accounts::{QuotaSnapshot, UpsertAccountRequest};

    fn argv(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn accounts_quota_cli_parses_local_remote_prefix_and_provider_flags() {
        let local = parse_agent_accounts_cli(&argv(&[
            "ferryx-cli",
            "agent-accounts",
            "quota",
            "--provider",
            "claude",
            "--json",
        ]))
        .unwrap();
        assert_eq!(local.host, None);
        assert_eq!(local.provider, Some(AccountProvider::Claude));
        assert!(local.json);

        // Host prefix rewriting (`ferryx-cli omarchy agent-accounts quota --json`)
        let prefixed = argv(&["ferryx-cli", "omarchy", "agent-accounts", "quota", "--json"]);
        let rewritten = crate::cli::host_ref::apply_host_prefix(&prefixed).unwrap();
        assert_eq!(
            rewritten,
            argv(&[
                "ferryx-cli",
                "agent-accounts",
                "--host",
                "omarchy",
                "quota",
                "--json"
            ])
        );
        let remote = parse_agent_accounts_cli(&rewritten).unwrap();
        assert_eq!(remote.host.as_deref(), Some("omarchy"));
        assert_eq!(remote.provider, None);
        assert!(remote.json);

        // Reject invalid provider
        assert!(parse_agent_accounts_cli(&argv(&[
            "ferryx-cli",
            "agent-accounts",
            "quota",
            "--provider",
            "gemini",
        ]))
        .is_err());
    }

    #[test]
    fn accounts_quota_cli_local_projection_and_redaction() {
        let dir = tempfile::tempdir().unwrap();
        let store = AgentAccountStore::new(dir.path());
        store
            .upsert(
                UpsertAccountRequest {
                    id: "codex-main".into(),
                    provider: AccountProvider::Codex,
                    label: Some("Main Codex".into()),
                    enabled: Some(true),
                    claude_usage_probe_opt_in: None,
                },
                100,
            )
            .unwrap();
        store
            .record_quota(
                "codex-main",
                QuotaSnapshot {
                    five_hour_remaining_pct: Some(88.0),
                    weekly_remaining_pct: Some(64.5),
                    resets_at_ms: Some(1_800_000_000),
                    weekly_resets_at_ms: Some(1_800_500_000),
                    sampled_at_ms: 10_000,
                    status: QuotaStatus::Fresh,
                },
            )
            .unwrap();
        store
            .upsert(
                UpsertAccountRequest {
                    id: "claude-blocked".into(),
                    provider: AccountProvider::Claude,
                    label: Some("Claude /Users/indo/.claude".into()),
                    enabled: Some(true),
                    claude_usage_probe_opt_in: Some(true),
                },
                100,
            )
            .unwrap();
        store
            .record_quota(
                "claude-blocked",
                QuotaSnapshot {
                    five_hour_remaining_pct: None,
                    weekly_remaining_pct: None,
                    resets_at_ms: None,
                    weekly_resets_at_ms: None,
                    sampled_at_ms: 10_000,
                    status: QuotaStatus::ProbeBlocked {
                        reason: "Cookie: sessionKey=sk-ant-secret9999999 at /Users/indo/account-homes/claude-blocked".into(),
                    },
                },
            )
            .unwrap();

        let quota = read_local_quota_from_store(&store, None, 15_000).unwrap();
        let mut out = Vec::new();
        assert_eq!(write_quota_output(&quota, true, &mut out), EXIT_OK);
        let raw_json = String::from_utf8(out).unwrap();
        let parsed: Value = serde_json::from_str(&raw_json).unwrap();

        let codex = parsed["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["id"] == "codex-main")
            .unwrap();
        assert_eq!(codex["fiveHourRemainingPct"], 88.0);
        assert_eq!(codex["weeklyRemainingPct"], 64.5);
        assert_eq!(codex["resetsAtMs"], 1_800_000_000);
        assert_eq!(codex["status"], json!({ "state": "fresh" }));

        for forbidden in [
            "sk-ant-",
            "sessionKey=",
            "/Users/indo",
            "account-homes",
            "homeDirName",
        ] {
            assert!(
                !raw_json.contains(forbidden),
                "CLI quota JSON leaked `{forbidden}`: {raw_json}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn accounts_quota_cli_remote_host_projection_with_restart_tolerance() {
        use crate::daemon::protocol::{DaemonRequest, DaemonResponse};
        use crate::paired_host::client::OperationResponse;
        use crate::paired_host::inventory::{GrantScope, HostView};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("daemon.sock");
        let server_socket = socket.clone();

        let server = tokio::spawn(async move {
            // Simulate brief daemon restart before socket binds (Todo 2 30s tolerance).
            tokio::time::sleep(Duration::from_millis(250)).await;
            let listener = tokio::net::UnixListener::bind(&server_socket).unwrap();
            for _ in 0..2 {
                let (stream, _) = listener.accept().await.unwrap();
                let (reader, mut writer) = stream.into_split();
                let mut lines = BufReader::new(reader).lines();
                let _hs = lines.next_line().await.unwrap().unwrap();
                let ok = json!({
                    "type": "handshakeOk",
                    "version": crate::daemon::protocol::DAEMON_PROTOCOL_VERSION,
                    "pid": std::process::id(),
                    "epoch": 7,
                    "capabilities": [
                        crate::daemon::protocol::HANDSHAKE_FULL_CAPABILITIES_V1,
                        "pairedHostInventoryV1",
                    ],
                });
                writer
                    .write_all(format!("{ok}\n").as_bytes())
                    .await
                    .unwrap();

                let req_line = lines.next_line().await.unwrap().unwrap();
                let req: DaemonRequest = serde_json::from_str(&req_line).unwrap();
                let resp = match req {
                    DaemonRequest::PairedHostList => DaemonResponse::PairedHostListOk {
                        hosts: vec![HostView {
                            host_id: "h-omarchy".into(),
                            relay_origin: "https://relay.test".into(),
                            machine_id: "m-omarchy".into(),
                            display_label: "omarchy".into(),
                            grant_scope: GrantScope::Machine,
                            generation: ferryx_foundation::scoped_contracts::Epoch(3),
                            auth_status: AuthStatus::Paired,
                            online: true,
                            ssh_host_id: None,
                            device_id: None,
                            unavailable_reason: None,
                            published_origins: Vec::new(),
                        }],
                    },
                    DaemonRequest::PairedHostOperation { request } => {
                        assert!(matches!(request.operation, Operation::AgentAccounts));
                        DaemonResponse::PairedHostOperationOk {
                            response: OperationResponse {
                                host_id: "h-omarchy".into(),
                                generation: ferryx_foundation::scoped_contracts::Epoch(3),
                                result: OperationResult::AgentAccounts(json!({
                                    "profiles": [
                                        {
                                            "id": "remote-codex",
                                            "provider": "codex",
                                            "label": "Remote Codex /home/dev/.codex",
                                            "enabled": true,
                                            "claudeUsageProbeOptIn": false,
                                            "homeDirName": "remote-codex",
                                            "createdAtMs": 100,
                                            "lastQuota": {
                                                "fiveHourRemainingPct": 55.0,
                                                "weeklyRemainingPct": 30.0,
                                                "resetsAtMs": 1_900_000_000,
                                                "weeklyResetsAtMs": 1_900_500_000,
                                                "sampledAtMs": 20_000,
                                                "status": { "state": "fresh" }
                                            }
                                        },
                                        {
                                            "id": "remote-claude-err",
                                            "provider": "claude",
                                            "label": "Remote Claude",
                                            "enabled": true,
                                            "claudeUsageProbeOptIn": true,
                                            "homeDirName": "remote-claude-err",
                                            "createdAtMs": 100,
                                            "lastQuota": {
                                                "fiveHourRemainingPct": null,
                                                "weeklyRemainingPct": null,
                                                "resetsAtMs": null,
                                                "weeklyResetsAtMs": null,
                                                "sampledAtMs": 20_000,
                                                "status": {
                                                    "state": "probeError",
                                                    "code": "Bearer sk-ant-remotetoken9999 at C:\\Users\\dev\\.claude"
                                                }
                                            }
                                        }
                                    ],
                                    "fallbackChains": {
                                        "codex": ["remote-codex"]
                                    }
                                })),
                            },
                        }
                    }
                    other => panic!("unexpected daemon request: {other:?}"),
                };
                writer
                    .write_all(format!("{}\n", serde_json::to_string(&resp).unwrap()).as_bytes())
                    .await
                    .unwrap();
                writer.flush().await.unwrap();
            }
        });

        let client = crate::daemon::DaemonClient::existing_only_at(
            socket,
            crate::daemon::DAEMON_RESTART_WAIT,
        );
        let quota = fetch_remote_quota_via_daemon(&client, "omarchy", None, 25_000)
            .await
            .expect("remote quota should recover after restart");
        server.await.unwrap();

        assert_eq!(quota.host, "h-omarchy");
        assert_eq!(quota.accounts.len(), 2);
        let serialized = serde_json::to_string(&quota).unwrap();
        assert!(serialized.contains("\"fiveHourRemainingPct\":55.0"));
        assert!(serialized.contains("\"state\":\"fresh\""));
        assert!(serialized.contains("\"state\":\"probeError\""));
        for forbidden in [
            "sk-ant-",
            "/home/dev",
            "C:\\\\Users\\\\dev",
            "homeDirName",
        ] {
            assert!(
                !serialized.contains(forbidden),
                "remote quota JSON leaked `{forbidden}`: {serialized}"
            );
        }
    }
}
