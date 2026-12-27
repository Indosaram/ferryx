//! Agent account profile commands and the fleet toggle fan-out.
//!
//! Commands name accounts by opaque id only; the daemon derives every path. Each command runs
//! its disk and process work through [`crate::ipc::run_blocking`].

#[cfg(feature = "desktop")]
use crate::agent_accounts::{AccountProvider, AgentAccountProfile};
#[cfg(feature = "desktop")]
use crate::ipc::error::IpcError;

pub use ferryx_agent_accounts::{
    accounts_view, toggle_fleet_account, AgentAccountsView, FleetToggleReport,
};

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
