//! Agent account profile commands and the fleet toggle fan-out.
//!
//! Commands name accounts by opaque id only; the daemon derives every path. Each command runs
//! its disk and process work through [`crate::ipc::run_blocking`].
use std::future::Future;

use serde::Serialize;

use crate::agent_accounts::{AccountError, AccountProvider, AgentAccountProfile};
use crate::ipc::error::{IpcError, IpcErrorCode};

/// Every profile (with its quota reading as of now) and the owner chains.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentAccountsView {
    pub profiles: Vec<AgentAccountProfile>,
    pub fallback_chains: std::collections::BTreeMap<AccountProvider, Vec<String>>,
}

/// One host's answer to a fleet toggle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FleetToggleReport {
    pub host_id: String,
    pub ok: bool,
    pub code: Option<String>,
}

impl From<AccountError> for IpcError {
    fn from(error: AccountError) -> Self {
        let code = match error {
            AccountError::InvalidAccountId
            | AccountError::InvalidLabel
            | AccountError::ProviderMismatch
            | AccountError::AlreadyExists => IpcErrorCode::InvalidArgument,
            AccountError::NotFound => IpcErrorCode::NotFound,
            AccountError::HomeRejected => IpcErrorCode::PermissionDenied,
            AccountError::NoDataDir | AccountError::StoreCorrupt | AccountError::Io(_) => {
                IpcErrorCode::InternalError
            }
        };
        IpcError::new(code, error.to_string())
            .with_details(serde_json::json!({ "code": error.code() }))
    }
}

/// The store view the UI lists: quota readings past three cadences read as `Stale`.
pub fn accounts_view(
    file: crate::agent_accounts::AgentAccountsFile,
    now_ms: u64,
) -> AgentAccountsView {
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
    if let Err(error) = crate::agent_accounts::store::validate_account_id(account_id) {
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

#[cfg(feature = "desktop")]
fn store() -> Result<crate::agent_accounts::AgentAccountStore, IpcError> {
    crate::agent_accounts::AgentAccountStore::from_env().map_err(IpcError::from)
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_agent_accounts_list() -> Result<AgentAccountsView, IpcError> {
    crate::ipc::run_blocking(|| {
        Ok(accounts_view(
            store()?.load()?,
            crate::agent_accounts::now_ms(),
        ))
    })
    .await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_agent_accounts_upsert(
    request: crate::agent_accounts::UpsertAccountRequest,
) -> Result<AgentAccountProfile, IpcError> {
    crate::ipc::run_blocking(move || Ok(store()?.upsert(request, crate::agent_accounts::now_ms())?))
        .await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_agent_accounts_delete(account_id: String) -> Result<bool, IpcError> {
    crate::ipc::run_blocking(move || Ok(store()?.delete(&account_id)?)).await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_agent_accounts_set_chain(
    provider: AccountProvider,
    account_ids: Vec<String>,
) -> Result<Vec<String>, IpcError> {
    crate::ipc::run_blocking(move || Ok(store()?.set_chain(provider, &account_ids)?)).await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_agent_accounts_probe_now(
    account_id: String,
) -> Result<crate::agent_accounts::QuotaSnapshot, IpcError> {
    crate::ipc::run_blocking(move || {
        Ok(crate::agent_accounts::probe_profile_blocking(
            &store()?,
            &account_id,
            crate::agent_accounts::now_ms(),
        )?)
    })
    .await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_agent_accounts_toggle(
    account_id: String,
    enabled: bool,
) -> Result<AgentAccountProfile, IpcError> {
    crate::ipc::run_blocking(move || Ok(store()?.set_enabled(&account_id, enabled)?)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_accounts::{QuotaSnapshot, QuotaStatus};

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
        let store = crate::agent_accounts::AgentAccountStore::new(dir.path());
        store
            .upsert(
                crate::agent_accounts::UpsertAccountRequest {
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
}
