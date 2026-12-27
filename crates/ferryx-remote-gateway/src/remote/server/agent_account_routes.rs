//! Agent account routes.

use super::*;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AccountToggleBody {
    pub account_id: String,
    pub enabled: bool,
}

/// `GET /api/v1/agent-accounts`: this host's account profiles and owner chains, the same view the
/// desktop lists (`cmd_agent_accounts_list`). Profiles name accounts by opaque id and label only;
/// no credential or home path leaves the host. Any paired device may read it.
pub async fn agent_accounts_list_route(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
) -> Response {
    if let Err((status, _)) = authenticate_bearer(&state, &headers).await {
        return machine_error(status, "UNAUTHORIZED");
    }
    let listed = ferryx_foundation::blocking::run_blocking(|| {
        let file = crate::agent_accounts::AgentAccountStore::from_env()?.load()?;
        Ok(ferryx_agent_accounts::accounts_view(
            file,
            crate::agent_accounts::now_ms(),
        ))
    })
    .await;
    match listed {
        Ok(view) => ([(header::CACHE_CONTROL, "no-store")], Json(view)).into_response(),
        Err(error) => ipc_refusal(error),
    }
}

/// `POST /api/v1/agent-accounts/toggle`: enables or disables one account profile on this host.
pub async fn agent_account_toggle_route(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: Result<Json<AccountToggleBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if let Err(response) = machine_control_device(&state, &headers) {
        return *response;
    }
    let Ok(Json(AccountToggleBody {
        account_id,
        enabled,
    })) = body
    else {
        return machine_error(StatusCode::BAD_REQUEST, "INVALID_REQUEST");
    };
    let toggled = ferryx_foundation::blocking::run_blocking(move || {
        Ok(crate::agent_accounts::AgentAccountStore::from_env()?
            .set_enabled(&account_id, enabled)?)
    })
    .await;
    match toggled {
        Ok(profile) => ([(header::CACHE_CONTROL, "no-store")], Json(profile)).into_response(),
        Err(error) => ipc_refusal(error),
    }
}
