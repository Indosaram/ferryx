//! MCP tool `ferryx_agent_accounts_quota` for inspecting remaining Claude/Codex account quotas.
//!
//! All projections pass through `ferryx_agent_accounts::project_accounts_quota`, guaranteeing
//! camelCase `QuotaStatus` serialization and zero leakage of credentials, OAuth tokens, cookies,
//! or local home paths.

#![allow(clippy::result_large_err)]

use ferryx_agent_accounts::{
    accounts_view, project_accounts_quota, redact_quota_text, AccountProvider, AgentAccountStore,
    AgentAccountsQuotaView, AgentAccountsView,
};
use serde_json::{json, Value};

use crate::protocol::{McpToolCallResult, McpToolDefinition};
use crate::tools::McpToolError;

pub const TOOL_AGENT_ACCOUNTS_QUOTA: &str = "ferryx_agent_accounts_quota";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuotaToolArgs {
    pub host: Option<String>,
    pub provider: Option<AccountProvider>,
}

pub fn tool_definition() -> McpToolDefinition {
    McpToolDefinition {
        name: TOOL_AGENT_ACCOUNTS_QUOTA.to_string(),
        description: "Inspect remaining Claude and Codex agent account quotas (fiveHourRemainingPct, weeklyRemainingPct, resetsAtMs, and QuotaStatus) on this host or a paired remote host. Never returns credentials, tokens, cookies, or local home paths.".to_string(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "host": {
                    "type": "string",
                    "description": "Optional paired host id, label, or machine id. Omit to inspect the local host."
                },
                "provider": {
                    "type": "string",
                    "enum": ["claude", "codex"],
                    "description": "Optional provider filter."
                }
            },
            "additionalProperties": false
        }),
    }
}

pub fn validate_args(args: &Value) -> Result<QuotaToolArgs, McpToolError> {
    let host = match args.get("host").filter(|v| !v.is_null()) {
        None => None,
        Some(raw) => {
            let s = raw.as_str().ok_or_else(|| {
                McpToolError::invalid_params(
                    "INVALID_PARAMS",
                    "optional argument `host` must be a string",
                )
            })?;
            let trimmed = s.trim();
            if trimmed.is_empty()
                || trimmed.len() > 256
                || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f)
            {
                return Err(McpToolError::invalid_params(
                    "INVALID_PARAMS",
                    "optional argument `host` must be a non-empty string without control characters",
                ));
            }
            Some(trimmed.to_owned())
        }
    };

    let provider = match args.get("provider").filter(|v| !v.is_null()) {
        None => None,
        Some(raw) => {
            let s = raw.as_str().ok_or_else(|| {
                McpToolError::invalid_params(
                    "INVALID_PARAMS",
                    "optional argument `provider` must be `claude` or `codex`",
                )
            })?;
            match s.trim().to_ascii_lowercase().as_str() {
                "claude" => Some(AccountProvider::Claude),
                "codex" => Some(AccountProvider::Codex),
                _ => {
                    return Err(McpToolError::invalid_params(
                        "INVALID_PARAMS",
                        "optional argument `provider` must be `claude` or `codex`",
                    ));
                }
            }
        }
    };

    Ok(QuotaToolArgs { host, provider })
}

pub fn read_quota_from_store(
    store: &AgentAccountStore,
    provider: Option<AccountProvider>,
    now_ms: u64,
) -> Result<AgentAccountsQuotaView, McpToolError> {
    let file = store.load().map_err(|error| {
        McpToolError::internal(error.code(), redact_quota_text(&error.to_string()))
    })?;
    let view = accounts_view(file, now_ms);
    Ok(project_accounts_quota(view, "local", provider, now_ms))
}

pub fn project_remote_quota(
    raw_view: Value,
    host_id: &str,
    provider: Option<AccountProvider>,
    now_ms: u64,
) -> Result<AgentAccountsQuotaView, McpToolError> {
    let view: AgentAccountsView = serde_json::from_value(raw_view).map_err(|_| {
        McpToolError::internal(
            "INVALID_REMOTE_RESPONSE",
            "remote host returned an invalid agent-accounts payload",
        )
    })?;
    Ok(project_accounts_quota(view, host_id, provider, now_ms))
}

pub async fn execute_local_quota(args: &QuotaToolArgs) -> Result<McpToolCallResult, McpToolError> {
    let provider = args.provider;
    let now_ms = ferryx_agent_accounts::now_ms();
    let quota = ferryx_foundation::blocking::run_blocking(move || {
        let store = AgentAccountStore::from_env()?;
        let file = store.load()?;
        let view = accounts_view(file, now_ms);
        Ok(project_accounts_quota(view, "local", provider, now_ms))
    })
    .await
    .map_err(|error| {
        McpToolError::internal("ACCOUNT_QUOTA_ERROR", redact_quota_text(&error.message))
    })?;
    let value = serde_json::to_value(&quota).map_err(|error| {
        McpToolError::internal("SERIALIZE_ERROR", redact_quota_text(&error.to_string()))
    })?;
    Ok(McpToolCallResult::ok_json(&value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{
        dispatch_tool_call, tool_definitions, McpBackend, McpToolFuture, UnavailableMcpBackend,
    };
    use ferryx_agent_accounts::{QuotaSnapshot, QuotaStatus, UpsertAccountRequest};

    #[tokio::test]
    async fn accounts_quota_mcp_tool_schema_and_validation() {
        let def = tool_definitions()
            .into_iter()
            .find(|tool| tool.name == TOOL_AGENT_ACCOUNTS_QUOTA)
            .expect("ferryx_agent_accounts_quota registered");
        assert_eq!(
            def.input_schema["properties"]["provider"]["enum"],
            json!(["claude", "codex"])
        );

        for bad in [
            json!({ "provider": "openai" }),
            json!({ "provider": 42 }),
            json!({ "host": "" }),
            json!({ "host": "bad\nhost" }),
        ] {
            let err = dispatch_tool_call(&UnavailableMcpBackend, TOOL_AGENT_ACCOUNTS_QUOTA, bad)
                .await
                .unwrap_err();
            assert_eq!(err.error_code, "INVALID_PARAMS");
        }

        // Valid args reach backend.
        let err = dispatch_tool_call(
            &UnavailableMcpBackend,
            TOOL_AGENT_ACCOUNTS_QUOTA,
            json!({ "provider": "codex" }),
        )
        .await
        .unwrap_err();
        assert_eq!(err.error_code, "BACKEND_UNAVAILABLE");
    }

    #[tokio::test]
    async fn accounts_quota_mcp_local_and_remote_projection_with_strict_redaction() {
        let dir = tempfile::tempdir().unwrap();
        let store = AgentAccountStore::new(dir.path());
        store
            .upsert(
                UpsertAccountRequest {
                    id: "codex-1".into(),
                    provider: AccountProvider::Codex,
                    label: Some("Codex One".into()),
                    enabled: Some(true),
                    claude_usage_probe_opt_in: None,
                },
                100,
            )
            .unwrap();
        store
            .record_quota(
                "codex-1",
                QuotaSnapshot {
                    five_hour_remaining_pct: Some(67.5),
                    weekly_remaining_pct: Some(52.0),
                    resets_at_ms: Some(1_750_000_000),
                    weekly_resets_at_ms: Some(1_750_500_000),
                    sampled_at_ms: 5_000,
                    status: QuotaStatus::Fresh,
                },
            )
            .unwrap();
        store
            .upsert(
                UpsertAccountRequest {
                    id: "claude-1".into(),
                    provider: AccountProvider::Claude,
                    label: Some("Claude /Users/bob/.claude".into()),
                    enabled: Some(true),
                    claude_usage_probe_opt_in: Some(true),
                },
                100,
            )
            .unwrap();
        store
            .record_quota(
                "claude-1",
                QuotaSnapshot {
                    five_hour_remaining_pct: None,
                    weekly_remaining_pct: None,
                    resets_at_ms: None,
                    weekly_resets_at_ms: None,
                    sampled_at_ms: 5_000,
                    status: QuotaStatus::ProbeBlocked {
                        reason: "Bearer sk-ant-secret00001111 Cookie: sessionKey=abc123456 at /home/bob/account-homes/claude-1".into(),
                    },
                },
            )
            .unwrap();

        struct MockQuotaBackend {
            store_dir: std::path::PathBuf,
        }
        impl McpBackend for MockQuotaBackend {
            fn execute_tool<'a>(&'a self, name: &'a str, args: Value) -> McpToolFuture<'a> {
                let store_dir = self.store_dir.clone();
                let name = name.to_string();
                Box::pin(async move {
                    assert_eq!(name, TOOL_AGENT_ACCOUNTS_QUOTA);
                    let parsed = validate_args(&args)?;
                    let quota = if let Some(host) = parsed.host {
                        project_remote_quota(
                            json!({
                                "profiles": [{
                                    "id": "remote-1",
                                    "provider": "claude",
                                    "label": "Remote",
                                    "enabled": true,
                                    "claudeUsageProbeOptIn": true,
                                    "homeDirName": "remote-1",
                                    "createdAtMs": 100,
                                    "lastQuota": {
                                        "fiveHourRemainingPct": 44.0,
                                        "weeklyRemainingPct": 80.0,
                                        "resetsAtMs": 1_760_000_000,
                                        "weeklyResetsAtMs": null,
                                        "sampledAtMs": 10_000,
                                        "status": {
                                            "state": "probeError",
                                            "code": "access_token=ya29.secret99999 C:\\Users\\dev\\.claude"
                                        }
                                    }
                                }],
                                "fallbackChains": {}
                            }),
                            &host,
                            parsed.provider,
                            12_000,
                        )?
                    } else {
                        let store = AgentAccountStore::new(store_dir);
                        read_quota_from_store(&store, parsed.provider, 10_000)?
                    };
                    Ok(McpToolCallResult::ok_json(
                        &serde_json::to_value(&quota).unwrap(),
                    ))
                })
            }
        }

        let backend = MockQuotaBackend {
            store_dir: dir.path().to_path_buf(),
        };
        let local_res = dispatch_tool_call(&backend, TOOL_AGENT_ACCOUNTS_QUOTA, json!({}))
            .await
            .unwrap();
        assert!(!local_res.is_error);
        let local_text = &local_res.content[0].text;
        let local_val: Value = serde_json::from_str(local_text).unwrap();
        let codex = local_val["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["id"] == "codex-1")
            .unwrap();
        assert_eq!(codex["fiveHourRemainingPct"], 67.5);
        assert_eq!(codex["weeklyRemainingPct"], 52.0);
        assert_eq!(codex["resetsAtMs"], 1_750_000_000);
        assert_eq!(codex["status"], json!({ "state": "fresh" }));

        for forbidden in [
            "sk-ant-",
            "sessionKey=",
            "/Users/bob",
            "/home/bob",
            "account-homes",
            "homeDirName",
        ] {
            assert!(
                !local_text.contains(forbidden),
                "local MCP leaked `{forbidden}`: {local_text}"
            );
        }

        let remote_res = dispatch_tool_call(
            &backend,
            TOOL_AGENT_ACCOUNTS_QUOTA,
            json!({ "host": "omarchy", "provider": "claude" }),
        )
        .await
        .unwrap();
        let remote_text = &remote_res.content[0].text;
        let remote_val: Value = serde_json::from_str(remote_text).unwrap();
        assert_eq!(remote_val["host"], "omarchy");
        assert_eq!(remote_val["accounts"][0]["status"]["state"], "probeError");
        for forbidden in [
            "ya29.",
            "access_token=",
            "C:\\\\Users\\\\dev",
            "homeDirName",
        ] {
            assert!(
                !remote_text.contains(forbidden),
                "remote MCP leaked `{forbidden}`: {remote_text}"
            );
        }
    }
}
