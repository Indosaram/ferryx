//! The controller management sub-protocol on the local browser endpoint.
//!
//! Wire types (`AgentRequest`, `AgentResponse`) live in `ferryx_browser_host::browser::agent::wire`;
//! this module keeps only the desktop Tauri command execution adapter.

pub use ferryx_browser_host::browser::agent::wire::*;

#[cfg(feature = "desktop")]
pub(crate) fn error(error: crate::ipc::error::IpcError) -> AgentResponse {
    let code = serde_json::to_value(&error.code)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_else(|| format!("{:?}", error.code));
    AgentResponse::Error {
        code,
        message: error.message,
        details: error.details,
    }
}

#[cfg(feature = "desktop")]
pub async fn execute<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    auth: Option<&crate::ipc::browser_cli::ControllerAuth>,
    request: AgentRequest,
) -> AgentResponse {
    use super::service;
    use super::AuthorityError;
    let need_auth =
        || auth.ok_or_else(|| crate::ipc::error::IpcError::from(AuthorityError::PairingRequired));
    let outcome =
        match request {
            AgentRequest::Pair { id, label, secret } => {
                service::request_pairing(app, &id, &label, &secret)
                    .await
                    .map(|approval| AgentResponse::Pending {
                        approval_id: approval.to_string(),
                    })
            }
            AgentRequest::Grant {
                origin,
                scopes,
                tool,
                path,
            } => match need_auth() {
                Ok(auth) => service::request_grant(
                    app,
                    auth,
                    origin.as_deref(),
                    &scopes,
                    tool.as_deref(),
                    path.as_deref(),
                )
                .await
                .map(|approval| AgentResponse::Pending {
                    approval_id: approval.to_string(),
                }),
                Err(error) => Err(error),
            },
            AgentRequest::Await { approval_id } => service::await_resolution(&approval_id)
                .await
                .map(|resolution| AgentResponse::Resolved {
                    resolution: serde_json::to_value(resolution)
                        .ok()
                        .and_then(|value| value.as_str().map(str::to_string))
                        .unwrap_or_default(),
                }),
            AgentRequest::Controllers => {
                match need_auth() {
                    Ok(auth) => service::controller_summary(auth).await.map(|list| {
                        AgentResponse::Controllers {
                            controllers: serde_json::to_value(list).unwrap_or_default(),
                        }
                    }),
                    Err(error) => Err(error),
                }
            }
            AgentRequest::Revoke => match need_auth() {
                Ok(auth) => service::revoke_self(app, auth)
                    .await
                    .map(|()| AgentResponse::Revoked),
                Err(error) => Err(error),
            },
            // Served by the connection handler, which holds the connection open.
            AgentRequest::Presence => Err(crate::ipc::error::IpcError::new(
                crate::ipc::error::IpcErrorCode::InvalidArgument,
                "presence is held on its own connection",
            )),
        };
    outcome.unwrap_or_else(error)
}
