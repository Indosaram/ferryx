//! `GET`/`PUT /api/v1/workspace/layout`: the revisioned layout document a paired client mirrors.
//!
//! Both handlers answer from the in-process store rather than a daemon round trip: the GET is a
//! long-poll that parks up to 25 s, which a shared daemon connection and a project admission slot
//! cannot afford to hold.
use super::*;
use crate::daemon::session_service::{
    validate_layout_tabs, validate_layout_workspace_id, LayoutPutError,
};
use crate::remote::machine_protocol::{validate_shared_worktree_key, LayoutBase, SharedLayout};

/// Query string of the layout long-poll.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LayoutQuery {
    workspace_id: String,
    /// `main`, `wt:<slug>` or `ext:<hex>`; absent is the workspace-level document.
    #[serde(default)]
    worktree_key: Option<String>,
    /// As in `LayoutPutRequest`.
    #[serde(default)]
    worktree_folder: Option<String>,
    after_revision: Option<u64>,
}

/// The key this machine gives the worktree `key` names. A desktop that opened the project over SSH
/// keeps its worktrees in a folder of its own, which can hold a slug this project has as well.
async fn own_key(
    services: &crate::machine_backend::MachineServices,
    workspace_id: &str,
    key: Option<&str>,
    folder: Option<String>,
) -> Option<String> {
    let asked = key.map(str::to_owned);
    let (Some(slug), Some(folder)) = (key.and_then(|key| key.strip_prefix("wt:")), folder) else {
        return asked;
    };
    let (workspaces, workspace, slug) = (
        services.workspaces.clone(),
        workspace_id.to_owned(),
        slug.to_owned(),
    );
    let found = tokio::task::spawn_blocking(move || {
        let manager = workspaces.worktree_manager(&workspace, false).ok()?;
        let folder = manager
            .repo_root()
            .join(ferryx_foundation::worktree_naming::WORKTREE_DIR)
            .join(folder);
        Some(ferryx_foundation::worktree_naming::worktree_layout_key(
            &folder.join(slug).to_string_lossy(),
            &workspace,
        ))
    })
    .await;
    found.ok().flatten().or(asked)
}

/// `layout` under the key it was asked for.
fn named_as(mut layout: SharedLayout, key: Option<&str>) -> SharedLayout {
    layout.worktree_key = key.map(str::to_owned);
    layout
}

/// Whether a bucket selector is usable: absent, or one of the three accepted key forms.
fn valid_worktree_key(worktree_key: Option<&str>) -> bool {
    worktree_key.is_none_or(validate_shared_worktree_key)
}

/// `GET /api/v1/workspace/layout?workspaceId=..&worktreeKey=..&afterRevision=..`
pub async fn get(
    State(state): State<Arc<RemoteGatewayState>>,
    axum::extract::Query(query): axum::extract::Query<LayoutQuery>,
    headers: HeaderMap,
) -> Response {
    let id = uuid::Uuid::new_v4().to_string();
    let device = match authorize_async(&state, &headers).await {
        Ok(device) => device,
        Err(e) => return failure(&e, &id),
    };
    if !validate_layout_workspace_id(&query.workspace_id)
        || !valid_worktree_key(query.worktree_key.as_deref())
    {
        return failure("INVALID_REQUEST", &id);
    }
    let services = state
        .machine_services
        .as_ref()
        .expect("authorized services");
    let sessions = services.sessions.clone();
    let asked = query.worktree_key.as_deref();
    let own = own_key(services, &query.workspace_id, asked, query.worktree_folder).await;
    let worktree_key = own.as_deref();
    let Some(after_revision) = query.after_revision else {
        let layout = sessions.layout_for(&query.workspace_id, worktree_key).await;
        return answer(layout.map(|layout| named_as(layout, asked)), &id);
    };
    let revoked = match state.auth_manager.device_revocation(&device) {
        Ok(revoked) => revoked,
        Err(_) => return failure("UNAUTHORIZED", &id),
    };
    // A parked poll must end when the device is revoked, not 25 s later.
    tokio::select! {
        biased;
        _ = wait_for_revocation(revoked) => failure("UNAUTHORIZED", &id),
        layout = sessions.wait_layout_for(
            &query.workspace_id,
            worktree_key,
            after_revision,
            crate::daemon::session_service::LAYOUT_LONG_POLL_TIMEOUT,
        ) => answer(layout.map(|layout| named_as(layout, asked)), &id),
    }
}

fn answer(layout: Option<SharedLayout>, id: &str) -> Response {
    match layout {
        Some(layout) => response(200, serde_json::json!({"layout": layout})),
        None => failure("MACHINE_SERVICE_UNAVAILABLE", id),
    }
}

/// `PUT /api/v1/workspace/layout` with `{workspaceId, worktreeKey, baseRevision, tabs}`; an
/// absent `worktreeKey` writes the workspace-level document.
pub async fn put(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let id = uuid::Uuid::new_v4().to_string();
    if let Err(e) = authorize_async(&state, &headers).await {
        return failure(&e, &id);
    }
    let request: LayoutPutRequest = match decode_json(&body, MACHINE_JSON_MAX_BYTES) {
        Ok(request) => request,
        Err(DecodeError::PayloadTooLarge) => return failure("PAYLOAD_TOO_LARGE", &id),
        Err(DecodeError::InvalidRequest(_)) => return failure("INVALID_REQUEST", &id),
    };
    if !validate_layout_workspace_id(&request.workspace_id)
        || !valid_worktree_key(request.worktree_key.as_deref())
        || !validate_layout_tabs(&request.tabs)
    {
        return failure("INVALID_REQUEST", &id);
    }
    let services = state
        .machine_services
        .as_ref()
        .expect("authorized services");
    let asked = request.worktree_key.as_deref();
    let own = own_key(
        services,
        &request.workspace_id,
        asked,
        request.worktree_folder,
    )
    .await;
    let written = services.sessions.put_layout_for(
        &request.workspace_id,
        own.as_deref(),
        LayoutBase {
            revision: request.base_revision,
            start_id: request.base_start_id,
        },
        request.tabs,
    );
    match written.await {
        Ok(layout) => {
            let layout = named_as(layout, asked);
            response(200, serde_json::json!({"layout": layout}))
        }
        // A stale base carries the stored document, so the client rebases without a second read.
        Err(LayoutPutError::Conflict(layout)) => {
            let layout = named_as(layout, asked);
            response(409, serde_json::json!({"layout": layout, "conflict": true}))
        }
        Err(LayoutPutError::Unavailable) => failure("MACHINE_SERVICE_UNAVAILABLE", &id),
    }
}

pub(super) async fn wait_for_revocation(mut revoked: tokio::sync::watch::Receiver<bool>) {
    let _ = revoked.wait_for(|revoked| *revoked).await;
}
