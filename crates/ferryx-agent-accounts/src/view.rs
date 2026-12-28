//! Pure account views and fleet toggle fan-out shared by desktop IPC and remote routes.
use std::collections::BTreeMap;
use std::future::Future;
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::{AccountProvider, AgentAccountProfile, AgentAccountsFile, QuotaStatus};

/// Every profile (with its quota reading as of now) and the owner chains.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentAccountsView {
    pub profiles: Vec<AgentAccountProfile>,
    pub fallback_chains: BTreeMap<AccountProvider, Vec<String>>,
}

/// Redacted, CLI/MCP-safe quota projection for one named account profile.
/// Never carries local filesystem paths (`homeDirName`), credentials, OAuth tokens, or cookies.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountQuotaEntry {
    pub id: String,
    pub provider: AccountProvider,
    pub label: String,
    pub enabled: bool,
    pub quota_blocked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_blocked_until_ms: Option<u64>,
    pub five_hour_remaining_pct: Option<f64>,
    pub weekly_remaining_pct: Option<f64>,
    pub resets_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weekly_resets_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampled_at_ms: Option<u64>,
    pub status: QuotaStatus,
}

/// Redacted, CLI/MCP-safe quota view for a host's agent accounts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentAccountsQuotaView {
    pub host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_filter: Option<AccountProvider>,
    pub accounts: Vec<AccountQuotaEntry>,
    pub fallback_chains: BTreeMap<AccountProvider, Vec<String>>,
}

fn is_safe_probe_code(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

fn secret_and_path_patterns() -> &'static [Regex] {
    static PATTERNS: OnceLock<Vec<Regex>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        [
            // Bearer / Authorization / Cookie headers
            r"(?i)\b(?:authorization\s*:\s*)?bearer\s+[A-Za-z0-9._~+/=-]{6,}",
            r"(?i)\b(?:set-)?cookie\s*:\s*[^\r\n;]+(?:;[^\r\n]+)*",
            // Key-value secrets / OAuth tokens / cookies
            r#"(?i)\b(?:access_token|refresh_token|id_token|oauth_token|api_key|apikey|sessionkey|session_key|session_token|client_secret|password|passwd|secret|token)\s*[:=]\s*[^\s,;\"']+"#,
            // Well-known token prefixes & JWTs
            r"\bsk-ant-[A-Za-z0-9_-]{8,}",
            r"\bsk-[A-Za-z0-9_-]{12,}",
            r"\b(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{12,}",
            r"\bxox[baprs]-[A-Za-z0-9-]{10,}",
            r"\bAIza[0-9A-Za-z_-]{16,}",
            r"\bya29\.[0-9A-Za-z._-]{12,}",
            r"\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}",
            // Windows absolute / UNC home paths
            r#"(?i)[A-Z]:[\\/][^\s\"'<>|]+"#,
            r#"\\\\[^\s\"'<>|]+"#,
            r#"(?i)%(?:USERPROFILE|APPDATA|LOCALAPPDATA|HOMEPATH|HOMEDRIVE)%(?:[\\/][^\s\"'<>|]*)?"#,
            // Unix home / private / temp / account-homes paths
            r#"/(?:Users|home|root|var/folders|private|tmp|opt|etc)/[^\s\"'<>|]+"#,
            r#"~[\\/][^\s\"'<>|]+"#,
            r#"(?i)\baccount-homes[\\/][^\s\"'<>|]+"#,
        ]
        .into_iter()
        .map(|pat| Regex::new(pat).expect("valid redaction regex"))
        .collect()
    })
}

/// Redacts raw credentials, OAuth tokens, cookies, and local filesystem/home paths from text.
pub fn redact_quota_text(raw: &str) -> String {
    let mut cleaned = raw.replace(['\r', '\n', '\0'], " ");
    for pattern in secret_and_path_patterns() {
        cleaned = pattern.replace_all(&cleaned, "[REDACTED]").into_owned();
    }
    let trimmed = cleaned.trim();
    if trimmed.chars().count() > 160 {
        let mut out: String = trimmed.chars().take(157).collect();
        out.push_str("...");
        out
    } else {
        trimmed.to_owned()
    }
}

fn redact_probe_field(raw: &str, fallback: &str) -> String {
    if is_safe_probe_code(raw) {
        return raw.to_owned();
    }
    let redacted = redact_quota_text(raw);
    if redacted.is_empty() || redacted == "[REDACTED]" {
        fallback.to_owned()
    } else {
        redacted
    }
}

/// Ensures `QuotaStatus` payloads never leak secrets, tokens, cookies, or local home paths
/// inside `ProbeBlocked.reason` or `ProbeError.code`.
pub fn sanitize_quota_status(status: QuotaStatus) -> QuotaStatus {
    match status {
        QuotaStatus::ProbeBlocked { reason } => QuotaStatus::ProbeBlocked {
            reason: redact_probe_field(&reason, "PROBE_BLOCKED_REDACTED"),
        },
        QuotaStatus::ProbeError { code } => QuotaStatus::ProbeError {
            code: redact_probe_field(&code, "PROBE_ERROR_REDACTED"),
        },
        other => other,
    }
}

/// Projects an [`AgentAccountsView`] into a redacted, CLI/MCP-safe [`AgentAccountsQuotaView`].
pub fn project_accounts_quota(
    view: AgentAccountsView,
    host: impl Into<String>,
    provider_filter: Option<AccountProvider>,
    now_ms: u64,
) -> AgentAccountsQuotaView {
    let accounts = view
        .profiles
        .into_iter()
        .filter(|profile| provider_filter.is_none_or(|p| profile.provider == p))
        .map(|profile| {
            let quota_blocked = profile.is_quota_blocked(now_ms);
            let quota_blocked_until_ms = profile.quota_blocked_until_ms.filter(|&u| now_ms < u);
            let effective = profile
                .last_quota
                .as_ref()
                .map(|quota| quota.effective(now_ms, profile.provider.probe_cadence_ms()));
            let (
                five_hour_remaining_pct,
                weekly_remaining_pct,
                resets_at_ms,
                weekly_resets_at_ms,
                sampled_at_ms,
                status,
            ) = match effective {
                Some(snapshot) => (
                    snapshot.five_hour_remaining_pct,
                    snapshot.weekly_remaining_pct,
                    snapshot.resets_at_ms,
                    snapshot.weekly_resets_at_ms,
                    Some(snapshot.sampled_at_ms),
                    sanitize_quota_status(snapshot.status),
                ),
                None => {
                    let default_status = if profile.provider == AccountProvider::Claude
                        && !profile.claude_usage_probe_opt_in
                    {
                        QuotaStatus::ProbeDisabled
                    } else {
                        QuotaStatus::Unknown
                    };
                    (None, None, None, None, None, default_status)
                }
            };
            AccountQuotaEntry {
                id: profile.id,
                provider: profile.provider,
                label: redact_quota_text(&profile.label),
                enabled: profile.enabled,
                quota_blocked,
                quota_blocked_until_ms,
                five_hour_remaining_pct,
                weekly_remaining_pct,
                resets_at_ms,
                weekly_resets_at_ms,
                sampled_at_ms,
                status,
            }
        })
        .collect();

    let fallback_chains = view
        .fallback_chains
        .into_iter()
        .filter(|(provider, _)| provider_filter.is_none_or(|p| *provider == p))
        .collect();

    AgentAccountsQuotaView {
        host: host.into(),
        provider_filter,
        accounts,
        fallback_chains,
    }
}

/// One host's answer to a fleet toggle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FleetToggleReport {
    pub host_id: String,
    pub ok: bool,
    pub code: Option<String>,
}

/// The store view the UI lists: quota readings past three cadences read as `Stale`.
pub fn accounts_view(file: AgentAccountsFile, now_ms: u64) -> AgentAccountsView {
    let profiles = file
        .profiles
        .into_iter()
        .map(|profile| AgentAccountProfile {
            last_quota: profile
                .last_quota
                .as_ref()
                .map(|quota| quota.effective(now_ms, profile.provider.probe_cadence_ms())),
            ..profile
        })
        .collect();
    AgentAccountsView {
        profiles,
        fallback_chains: file.fallback_chains,
    }
}

/// Enables or disables one account on every host in `hosts`. A host that fails (offline,
/// refused, unknown account) is reported and the remaining hosts are still updated; the
/// invalid-id check runs once up front so a malformed id reaches no host at all.
pub async fn toggle_fleet_account<F, Fut>(
    hosts: &[String],
    provider: AccountProvider,
    account_id: &str,
    enabled: bool,
    toggle_on_host: F,
) -> Vec<FleetToggleReport>
where
    F: Fn(String, AccountProvider, String, bool) -> Fut,
    Fut: Future<Output = Result<(), String>>,
{
    if let Err(error) = crate::store::validate_account_id(account_id) {
        return hosts
            .iter()
            .map(|host_id| FleetToggleReport {
                host_id: host_id.clone(),
                ok: false,
                code: Some(error.code().into()),
            })
            .collect();
    }
    let mut reports = Vec::with_capacity(hosts.len());
    for host_id in hosts {
        let outcome =
            toggle_on_host(host_id.clone(), provider, account_id.to_owned(), enabled).await;
        reports.push(FleetToggleReport {
            host_id: host_id.clone(),
            ok: outcome.is_ok(),
            code: outcome.err(),
        });
    }
    reports
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AccountError, AgentAccountStore, QuotaSnapshot, QuotaStatus, UpsertAccountRequest,
    };
    use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};

    fn hosts(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|id| (*id).to_owned()).collect()
    }

    #[tokio::test]
    async fn one_offline_host_is_reported_and_the_others_are_updated() {
        let updated = std::sync::Mutex::new(Vec::new());
        let reports = toggle_fleet_account(
            &hosts(&["mac", "offline", "linux"]),
            AccountProvider::Codex,
            "x1",
            false,
            |host, provider, account, enabled| {
                let updated = &updated;
                async move {
                    if host == "offline" {
                        return Err("HOST_UNREACHABLE".to_owned());
                    }
                    assert_eq!(
                        (provider, account.as_str(), enabled),
                        (AccountProvider::Codex, "x1", false)
                    );
                    updated.lock().unwrap().push(host);
                    Ok(())
                }
            },
        )
        .await;
        assert_eq!(
            reports,
            vec![
                FleetToggleReport {
                    host_id: "mac".into(),
                    ok: true,
                    code: None
                },
                FleetToggleReport {
                    host_id: "offline".into(),
                    ok: false,
                    code: Some("HOST_UNREACHABLE".into())
                },
                FleetToggleReport {
                    host_id: "linux".into(),
                    ok: true,
                    code: None
                },
            ]
        );
        assert_eq!(*updated.lock().unwrap(), hosts(&["mac", "linux"]));
    }

    #[tokio::test]
    async fn an_invalid_account_id_reaches_no_host() {
        let contacted = std::cell::Cell::new(0);
        let reports = toggle_fleet_account(
            &hosts(&["mac"]),
            AccountProvider::Claude,
            "../escape",
            true,
            |_, _, _, _| {
                contacted.set(contacted.get() + 1);
                async { Ok::<(), String>(()) }
            },
        )
        .await;
        assert_eq!(
            reports,
            vec![FleetToggleReport {
                host_id: "mac".into(),
                ok: false,
                code: Some("INVALID_ACCOUNT_ID".into())
            }]
        );
        assert_eq!(contacted.get(), 0, "no host is contacted for an invalid id");
    }

    #[test]
    fn account_errors_map_to_typed_ipc_errors() {
        let error = IpcError::from(AccountError::InvalidAccountId);
        assert_eq!(error.code, IpcErrorCode::InvalidArgument);
        assert_eq!(
            error.details,
            Some(serde_json::json!({ "code": "INVALID_ACCOUNT_ID" }))
        );
        assert_eq!(
            IpcError::from(AccountError::NotFound).code,
            IpcErrorCode::NotFound
        );
        assert_eq!(
            IpcError::from(AccountError::HomeRejected).code,
            IpcErrorCode::PermissionDenied
        );
    }

    #[test]
    fn the_view_marks_old_readings_stale() {
        let dir = tempfile::tempdir().unwrap();
        let store = AgentAccountStore::new(dir.path());
        store
            .upsert(
                UpsertAccountRequest {
                    id: "x1".into(),
                    provider: AccountProvider::Codex,
                    label: None,
                    enabled: None,
                    claude_usage_probe_opt_in: None,
                },
                1,
            )
            .unwrap();
        store
            .record_quota(
                "x1",
                QuotaSnapshot {
                    five_hour_remaining_pct: Some(50.0),
                    weekly_remaining_pct: None,
                    resets_at_ms: None,
                    weekly_resets_at_ms: None,
                    sampled_at_ms: 0,
                    status: QuotaStatus::Fresh,
                },
            )
            .unwrap();
        let view = accounts_view(store.load().unwrap(), 3 * 300_000 + 1);
        let quota = view.profiles[0].last_quota.clone().unwrap();
        assert_eq!(quota.status, QuotaStatus::Stale);
        assert_eq!(quota.five_hour_remaining_pct, Some(50.0));
    }

    #[test]
    fn accounts_quota_projects_all_status_states_and_filters_by_provider() {
        let dir = tempfile::tempdir().unwrap();
        let store = AgentAccountStore::new(dir.path());
        store
            .upsert(
                UpsertAccountRequest {
                    id: "codex-fresh".into(),
                    provider: AccountProvider::Codex,
                    label: Some("Codex Primary".into()),
                    enabled: Some(true),
                    claude_usage_probe_opt_in: None,
                },
                100,
            )
            .unwrap();
        store
            .record_quota(
                "codex-fresh",
                QuotaSnapshot {
                    five_hour_remaining_pct: Some(72.5),
                    weekly_remaining_pct: Some(41.0),
                    resets_at_ms: Some(1_700_005_000),
                    weekly_resets_at_ms: Some(1_700_500_000),
                    sampled_at_ms: 1_000_000,
                    status: QuotaStatus::Fresh,
                },
            )
            .unwrap();
        store
            .upsert(
                UpsertAccountRequest {
                    id: "codex-stale".into(),
                    provider: AccountProvider::Codex,
                    label: Some("Codex Stale".into()),
                    enabled: Some(true),
                    claude_usage_probe_opt_in: None,
                },
                100,
            )
            .unwrap();
        store
            .record_quota(
                "codex-stale",
                QuotaSnapshot {
                    five_hour_remaining_pct: Some(20.0),
                    weekly_remaining_pct: Some(15.0),
                    resets_at_ms: None,
                    weekly_resets_at_ms: None,
                    sampled_at_ms: 1_000,
                    status: QuotaStatus::Fresh,
                },
            )
            .unwrap();
        store
            .upsert(
                UpsertAccountRequest {
                    id: "claude-disabled".into(),
                    provider: AccountProvider::Claude,
                    label: Some("Claude Off".into()),
                    enabled: Some(true),
                    claude_usage_probe_opt_in: Some(false),
                },
                100,
            )
            .unwrap();
        store
            .upsert(
                UpsertAccountRequest {
                    id: "claude-unknown".into(),
                    provider: AccountProvider::Claude,
                    label: Some("Claude Unknown".into()),
                    enabled: Some(true),
                    claude_usage_probe_opt_in: Some(true),
                },
                100,
            )
            .unwrap();

        let now = 1_000_000 + 5_000;
        let raw_view = accounts_view(store.load().unwrap(), now);
        let projected = project_accounts_quota(raw_view.clone(), "local", None, now);
        assert_eq!(projected.host, "local");
        assert_eq!(projected.accounts.len(), 4);

        let serialized = serde_json::to_value(&projected).unwrap();
        let accounts = serialized["accounts"].as_array().unwrap();
        let by_id = |id: &str| {
            accounts
                .iter()
                .find(|entry| entry["id"] == id)
                .unwrap()
                .clone()
        };

        let fresh = by_id("codex-fresh");
        assert_eq!(fresh["fiveHourRemainingPct"], 72.5);
        assert_eq!(fresh["weeklyRemainingPct"], 41.0);
        assert_eq!(fresh["resetsAtMs"], 1_700_005_000);
        assert_eq!(fresh["status"], serde_json::json!({ "state": "fresh" }));
        assert!(
            fresh.get("homeDirName").is_none(),
            "homeDirName must never appear in quota projection"
        );

        assert_eq!(
            by_id("codex-stale")["status"],
            serde_json::json!({ "state": "stale" })
        );
        assert_eq!(
            by_id("claude-disabled")["status"],
            serde_json::json!({ "state": "probeDisabled" })
        );
        assert_eq!(
            by_id("claude-unknown")["status"],
            serde_json::json!({ "state": "unknown" })
        );

        let claude_only =
            project_accounts_quota(raw_view, "omarchy", Some(AccountProvider::Claude), now);
        assert_eq!(claude_only.host, "omarchy");
        assert_eq!(claude_only.accounts.len(), 2);
        assert!(claude_only
            .accounts
            .iter()
            .all(|entry| entry.provider == AccountProvider::Claude));
    }

    #[test]
    fn accounts_quota_redacts_secrets_tokens_cookies_and_home_paths() {
        let dir = tempfile::tempdir().unwrap();
        let store = AgentAccountStore::new(dir.path());
        store
            .upsert(
                UpsertAccountRequest {
                    id: "claude-leak".into(),
                    provider: AccountProvider::Claude,
                    label: Some("User /Users/alice/.claude sk-ant-secret1234567890".into()),
                    enabled: Some(true),
                    claude_usage_probe_opt_in: Some(true),
                },
                100,
            )
            .unwrap();
        store
            .record_quota(
                "claude-leak",
                QuotaSnapshot {
                    five_hour_remaining_pct: None,
                    weekly_remaining_pct: None,
                    resets_at_ms: None,
                    weekly_resets_at_ms: None,
                    sampled_at_ms: 1_000,
                    status: QuotaStatus::ProbeBlocked {
                        reason: "auth failed Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.sig12345678 Cookie: sessionKey=sk-ant-sid01-verysecret at /home/bob/account-homes/claude-leak".into(),
                    },
                },
            )
            .unwrap();
        store
            .upsert(
                UpsertAccountRequest {
                    id: "codex-err".into(),
                    provider: AccountProvider::Codex,
                    label: Some("Win C:\\Users\\sook\\.codex".into()),
                    enabled: Some(true),
                    claude_usage_probe_opt_in: None,
                },
                100,
            )
            .unwrap();
        store
            .record_quota(
                "codex-err",
                QuotaSnapshot {
                    five_hour_remaining_pct: None,
                    weekly_remaining_pct: None,
                    resets_at_ms: None,
                    weekly_resets_at_ms: None,
                    sampled_at_ms: 1_000,
                    status: QuotaStatus::ProbeError {
                        code: "failed reading C:\\Users\\sook\\AppData\\Local\\ferryx\\account-homes\\codex-err access_token=ya29.supersecrettoken1234".into(),
                    },
                },
            )
            .unwrap();
        store
            .upsert(
                UpsertAccountRequest {
                    id: "codex-clean-code".into(),
                    provider: AccountProvider::Codex,
                    label: Some("Clean".into()),
                    enabled: Some(true),
                    claude_usage_probe_opt_in: None,
                },
                100,
            )
            .unwrap();
        store
            .record_quota(
                "codex-clean-code",
                QuotaSnapshot {
                    five_hour_remaining_pct: None,
                    weekly_remaining_pct: None,
                    resets_at_ms: None,
                    weekly_resets_at_ms: None,
                    sampled_at_ms: 1_000,
                    status: QuotaStatus::ProbeError {
                        code: "CODEX_NOT_FOUND".into(),
                    },
                },
            )
            .unwrap();

        let view = accounts_view(store.load().unwrap(), 2_000);
        let projected = project_accounts_quota(view, "local", None, 2_000);
        let json_str = serde_json::to_string(&projected).unwrap();

        for forbidden in [
            "sk-ant-",
            "eyJhbGci",
            "sessionKey=",
            "ya29.",
            "access_token=",
            "/Users/alice",
            "/home/bob",
            "C:\\\\Users\\\\sook",
            "account-homes",
            "homeDirName",
        ] {
            assert!(
                !json_str.contains(forbidden),
                "projected quota JSON leaked `{forbidden}`: {json_str}"
            );
        }

        let clean_entry = projected
            .accounts
            .iter()
            .find(|a| a.id == "codex-clean-code")
            .unwrap();
        assert_eq!(
            clean_entry.status,
            QuotaStatus::ProbeError {
                code: "CODEX_NOT_FOUND".into()
            }
        );
    }
}
