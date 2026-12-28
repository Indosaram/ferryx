//! `GET`/`PUT /api/v1/workspace/view`: the revisioned worktree order and pane marks a client
//! mirrors. Answers from the in-process store, like the layout route.
use super::layout::wait_for_revocation;
use super::*;
use crate::daemon::session_service::{validate_layout_workspace_id, ViewPutError};

/// Query string of the view long-poll.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ViewQuery {
    workspace_id: String,
    after_revision: Option<u64>,
}

/// `GET /api/v1/workspace/view?workspaceId=..&afterRevision=..`
pub async fn get(
    State(state): State<Arc<RemoteGatewayState>>,
    axum::extract::Query(query): axum::extract::Query<ViewQuery>,
    headers: HeaderMap,
) -> Response {
    let id = uuid::Uuid::new_v4().to_string();
    let device = match authorize_async(&state, &headers).await {
        Ok(device) => device,
        Err(e) => return failure(&e, &id),
    };
    if !validate_layout_workspace_id(&query.workspace_id) {
        return failure("INVALID_REQUEST", &id);
    }
    let sessions = state
        .machine_services
        .as_ref()
        .expect("authorized services")
        .sessions
        .clone();
    let Some(after_revision) = query.after_revision else {
        return response(
            200,
            serde_json::json!({"view": sessions.view_for(&query.workspace_id).await}),
        );
    };
    let revoked = match state.auth_manager.device_revocation(&device) {
        Ok(revoked) => revoked,
        Err(_) => return failure("UNAUTHORIZED", &id),
    };
    // A parked poll must end when the device is revoked, not 25 s later.
    tokio::select! {
        biased;
        _ = wait_for_revocation(revoked) => failure("UNAUTHORIZED", &id),
        view = sessions.wait_view_for(
            &query.workspace_id,
            after_revision,
            crate::daemon::session_service::LAYOUT_LONG_POLL_TIMEOUT,
        ) => response(200, serde_json::json!({"view": view})),
    }
}

/// `PUT /api/v1/workspace/view` with `{workspaceId, baseRevision, worktreeOrder?, read?}`.
pub async fn put(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let id = uuid::Uuid::new_v4().to_string();
    if let Err(e) = authorize_async(&state, &headers).await {
        return failure(&e, &id);
    }
    let request: WorkspaceViewPutRequest = match decode_json(&body, MACHINE_JSON_MAX_BYTES) {
        Ok(request) => request,
        Err(DecodeError::PayloadTooLarge) => return failure("PAYLOAD_TOO_LARGE", &id),
        Err(DecodeError::InvalidRequest(_)) => return failure("INVALID_REQUEST", &id),
    };
    let sessions = state
        .machine_services
        .as_ref()
        .expect("authorized services")
        .sessions
        .clone();
    match sessions
        .put_view(
            &request.workspace_id,
            request.base_revision,
            request.worktree_order,
            request.read,
        )
        .await
    {
        Ok(view) => response(200, serde_json::json!({"view": view})),
        // A stale base carries the stored document, so the client rebases without a second read.
        Err(ViewPutError::Conflict(view)) => {
            response(409, serde_json::json!({"view": view, "conflict": true}))
        }
        Err(ViewPutError::HubOwnsOrder(view)) => response(
            409,
            serde_json::json!({
                "view": view,
                "conflict": false,
                "code": crate::daemon::protocol::HUB_OWNS_ORDER,
            }),
        ),
        Err(ViewPutError::Invalid) => failure("INVALID_REQUEST", &id),
        Err(ViewPutError::Unavailable) => failure("MACHINE_SERVICE_UNAVAILABLE", &id),
    }
}
