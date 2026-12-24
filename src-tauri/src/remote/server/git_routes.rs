//! Worktree commit, push, land, approval and pull request routes.

use super::*;

/// Splits the managed worktree a remote git write targets (`workspaceId`, `slug`) off its body;
/// the rest is the write request itself. The target is never a path.
pub(super) fn worktree_write_target<T: serde::de::DeserializeOwned>(
    body: TeamBody,
) -> Result<(String, String, T), Response> {
    match checkout_write_target(body)? {
        (workspace_id, Some(slug), request) => Ok((workspace_id, slug, request)),
        (_, None, _) => Err(machine_error(StatusCode::BAD_REQUEST, "INVALID_REQUEST")),
    }
}

/// Advertised by a host whose remote commit and push accept a body without `slug`: the write
/// then targets the workspace's own root checkout.
pub(crate) const GIT_ROOT_CHECKOUT_CAPABILITY: &str = "gitRootCheckout";

/// [`worktree_write_target`] for a commit or push, which may also target the workspace's root
/// checkout: an absent (or null) `slug` names that root, never any other path. An empty or
/// non-string slug is still refused.
pub(super) fn checkout_write_target<T: serde::de::DeserializeOwned>(
    body: TeamBody,
) -> Result<(String, Option<String>, T), Response> {
    let invalid = || machine_error(StatusCode::BAD_REQUEST, "INVALID_REQUEST");
    let Ok(Json(mut value)) = body else {
        return Err(invalid());
    };
    let fields = value.as_object_mut().ok_or_else(invalid)?;
    let workspace_id = match fields.remove("workspaceId") {
        Some(serde_json::Value::String(text)) if !text.is_empty() => text,
        _ => return Err(invalid()),
    };
    let slug = match fields.remove("slug") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(text)) if !text.is_empty() => Some(text),
        Some(_) => return Err(invalid()),
    };
    let request = serde_json::from_value(value).map_err(|_| invalid())?;
    Ok((workspace_id, slug, request))
}

pub(super) async fn companion_store(
) -> Result<Arc<crate::remote::companion_state::CompanionStateStore>, Response> {
    let data_dir = ferryx_data_dir()?;
    crate::ipc::run_blocking(move || {
        crate::remote::companion_state::CompanionStateStore::open(
            crate::attribution::companion_state_path(&data_dir),
        )
        .map(Arc::new)
        .map_err(crate::ipc::IpcError::internal)
    })
    .await
    .map_err(ipc_refusal)
}

/// `POST /api/v1/worktrees/commit`: a fenced commit in one managed worktree, or in the
/// workspace's root checkout when the body names no slug, with a receipt.
pub(super) async fn worktree_commit_route(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: TeamBody,
) -> Response {
    if let Err(response) = machine_control_device(&state, &headers) {
        return *response;
    }
    let (workspace_id, slug, request) = match checkout_write_target(body) {
        Ok(target) => target,
        Err(response) => return response,
    };
    let store = match companion_store().await {
        Ok(store) => store,
        Err(response) => return response,
    };
    match crate::ipc::worktree::commit_for_remote(
        state.workspace_registry.clone(),
        store,
        workspace_id,
        slug,
        request,
    )
    .await
    {
        Ok(receipt) => ([(header::CACHE_CONTROL, "no-store")], Json(receipt)).into_response(),
        Err(error) => ipc_refusal(error),
    }
}

/// `POST /api/v1/worktrees/push`: a fenced, never forced push of one managed worktree, or of
/// the workspace's root checkout when the body names no slug.
pub(super) async fn worktree_push_route(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: TeamBody,
) -> Response {
    if let Err(response) = machine_control_device(&state, &headers) {
        return *response;
    }
    let (workspace_id, slug, request) = match checkout_write_target(body) {
        Ok(target) => target,
        Err(response) => return response,
    };
    let store = match companion_store().await {
        Ok(store) => store,
        Err(response) => return response,
    };
    match crate::ipc::worktree::push_for_remote(
        state.workspace_registry.clone(),
        store,
        workspace_id,
        slug,
        request,
    )
    .await
    {
        Ok(receipt) => ([(header::CACHE_CONTROL, "no-store")], Json(receipt)).into_response(),
        Err(error) => ipc_refusal(error),
    }
}

/// The owner-approval ledger a phone create, merge or Land is checked against: the persisted
/// receipts `POST /api/v1/approvals/issue` minted. It approves only an unexpired receipt issued to
/// this caller's device for this route's op and exactly the confirmation's digest, and consumes the
/// receipt on presentation, so a missing, forged, expired, replayed or mismatched receipt is
/// refused with `APPROVAL_RECEIPT_INVALID`. A ledger that cannot be read refuses too.
pub(super) struct CompanionApprovalLedger {
    pub(super) store: Arc<crate::remote::approval_receipts::ApprovalReceiptStore>,
    pub(super) device_id: String,
    pub(super) op: crate::remote::approval_receipts::ApprovalOp,
}

impl crate::ipc::github_pr_write::ApprovalLedger for CompanionApprovalLedger {
    /// Runs on the write's blocking worker (`run_blocking`), so the ledger's disk I/O is allowed.
    fn approves(&self, approval_receipt_id: &str, confirmation_digest: &str) -> bool {
        match self.store.consume(
            approval_receipt_id,
            &self.device_id,
            self.op,
            confirmation_digest,
            unix_now_ms(),
        ) {
            Ok(approved) => approved,
            Err(error) => {
                tracing::warn!(%error, "approval ledger unavailable; refusing the write");
                false
            }
        }
    }
}

pub(super) fn unix_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// The approval receipt ledger of this gateway: beside its auth store when it has one, else in
/// the Ferryx data directory. Opening it touches no file.
pub(super) fn approval_receipt_store(
    state: &RemoteGatewayState,
) -> Result<Arc<crate::remote::approval_receipts::ApprovalReceiptStore>, Response> {
    let dir = match &state.identity_dir {
        Some(dir) => dir.clone(),
        None => ferryx_data_dir()?,
    };
    Ok(Arc::new(
        crate::remote::approval_receipts::ApprovalReceiptStore::new(
            dir.join(crate::remote::approval_receipts::APPROVAL_RECEIPTS_FILE),
        ),
    ))
}

/// The ledger one phone write route checks its caller's receipt against.
pub(super) fn phone_approvals(
    state: &RemoteGatewayState,
    device: DeviceInfo,
    op: crate::remote::approval_receipts::ApprovalOp,
) -> Result<Arc<dyn crate::ipc::github_pr_write::ApprovalLedger>, Response> {
    Ok(Arc::new(CompanionApprovalLedger {
        store: approval_receipt_store(state)?,
        device_id: device.id,
        op,
    }))
}

/// `POST /api/v1/approvals/issue` body: the write the owner approved on this device.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct ApprovalIssueBody {
    pub(super) op: crate::remote::approval_receipts::ApprovalOp,
    /// The approved confirmation's `confirmationDigest`.
    pub(super) target_digest: String,
    /// An opaque label of the target the phone showed; recorded for audit, never resolved.
    #[serde(default)]
    pub(super) worktree_path: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ApprovalIssueResponse {
    pub(super) receipt_id: String,
    pub(super) op: crate::remote::approval_receipts::ApprovalOp,
    pub(super) target_digest: String,
    pub(super) expires_at_ms: u64,
}

/// `POST /api/v1/approvals/issue`: mints a single-use, short-lived approval receipt bound to the
/// calling device, the write and its confirmation digest. A browser session authenticates by its
/// cookie, and the gateway middleware requires its CSRF value for this write; a view-only device
/// cannot approve anything.
pub(super) async fn approval_issue_route(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: Result<Json<ApprovalIssueBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    use crate::remote::approval_receipts::ApprovalReceiptError;
    let device = match authenticate_bearer_or_cookie(&state, &headers).await {
        Ok(device) => device,
        Err((status, _)) => return machine_error(status, "UNAUTHORIZED"),
    };
    if device.permission != DevicePermission::Control {
        return machine_error(StatusCode::FORBIDDEN, "PERMISSION_DENIED");
    }
    let Ok(Json(request)) = body else {
        return machine_error(StatusCode::BAD_REQUEST, "INVALID_REQUEST");
    };
    let store = match approval_receipt_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    let issued = crate::ipc::run_blocking(move || {
        Ok(store.issue(
            &device.id,
            request.op,
            &request.target_digest,
            request.worktree_path,
            unix_now_ms(),
        ))
    })
    .await;
    match issued {
        Ok(Ok(receipt)) => (
            [(header::CACHE_CONTROL, "no-store")],
            Json(ApprovalIssueResponse {
                receipt_id: receipt.receipt_id,
                op: receipt.op,
                target_digest: receipt.target_digest,
                expires_at_ms: receipt.expires_at_ms,
            }),
        )
            .into_response(),
        Ok(Err(ApprovalReceiptError::Invalid(_))) => {
            machine_error(StatusCode::BAD_REQUEST, "INVALID_REQUEST")
        }
        Ok(Err(ApprovalReceiptError::Full)) => {
            machine_error(StatusCode::TOO_MANY_REQUESTS, "RATE_LIMITED")
        }
        Ok(Err(error)) => {
            tracing::error!(%error, "approval receipt could not be recorded");
            machine_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "MACHINE_SERVICE_UNAVAILABLE",
            )
        }
        Err(error) => ipc_refusal(error),
    }
}

/// `RemoteGitConfirmSheet`'s create body after the target is split off.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct RemotePrCreateBody {
    pub(super) title: String,
    #[serde(default)]
    pub(super) body: String,
    pub(super) confirmation: crate::ipc::github_pr_write::WriteConfirmation,
    #[serde(default)]
    pub(super) approval_receipt_id: Option<String>,
}

/// `RemoteGitConfirmSheet`'s merge and Land body after the target is split off.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct RemoteConfirmedWriteBody {
    pub(super) confirmation: crate::ipc::github_pr_write::WriteConfirmation,
    #[serde(default)]
    pub(super) approval_receipt_id: Option<String>,
}

/// The paired phone as a write caller; a missing receipt id is an empty one, which never matches.
pub(super) fn phone_origin(
    approval_receipt_id: Option<String>,
) -> crate::ipc::github_pr_write::CallerOrigin {
    crate::ipc::github_pr_write::CallerOrigin::PhoneE2e {
        approval_receipt_id: approval_receipt_id.unwrap_or_default(),
    }
}

/// `POST /api/v1/worktrees/land`: a confirmed, owner-approved Land of one managed worktree.
pub(super) async fn worktree_land_route(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: TeamBody,
) -> Response {
    let device = match machine_control_device(&state, &headers) {
        Ok(device) => device,
        Err(response) => return *response,
    };
    let (workspace_id, slug, request): (_, _, RemoteConfirmedWriteBody) =
        match worktree_write_target(body) {
            Ok(target) => target,
            Err(response) => return response,
        };
    let approvals = match phone_approvals(
        &state,
        device,
        crate::remote::approval_receipts::ApprovalOp::Land,
    ) {
        Ok(approvals) => approvals,
        Err(response) => return response,
    };
    let store = match companion_store().await {
        Ok(store) => store,
        Err(response) => return response,
    };
    match crate::ipc::github_pr_write::worktree_land_for_remote(
        state.workspace_registry.clone(),
        store,
        approvals,
        phone_origin(request.approval_receipt_id),
        workspace_id,
        slug,
        request.confirmation,
    )
    .await
    {
        Ok(result) => ([(header::CACHE_CONTROL, "no-store")], Json(result)).into_response(),
        Err(error) => ipc_refusal(error),
    }
}

/// `POST /api/v1/github/pr/create`: a confirmed, owner-approved pull request for one worktree.
pub(super) async fn github_pr_create_route(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: TeamBody,
) -> Response {
    let device = match machine_control_device(&state, &headers) {
        Ok(device) => device,
        Err(response) => return *response,
    };
    let (workspace_id, slug, request): (_, _, RemotePrCreateBody) =
        match worktree_write_target(body) {
            Ok(target) => target,
            Err(response) => return response,
        };
    let approvals = match phone_approvals(
        &state,
        device,
        crate::remote::approval_receipts::ApprovalOp::PrCreate,
    ) {
        Ok(approvals) => approvals,
        Err(response) => return response,
    };
    let store = match companion_store().await {
        Ok(store) => store,
        Err(response) => return response,
    };
    let origin = phone_origin(request.approval_receipt_id);
    let create = crate::ipc::github_pr_write::RemotePrCreateRequest {
        title: request.title,
        body: request.body,
        confirmation: request.confirmation,
    };
    match crate::ipc::github_pr_write::github_pr_create_for_remote(
        state.workspace_registry.clone(),
        store,
        approvals,
        origin,
        workspace_id,
        slug,
        create,
    )
    .await
    {
        Ok(receipt) => ([(header::CACHE_CONTROL, "no-store")], Json(receipt)).into_response(),
        Err(error) => ipc_refusal(error),
    }
}

/// `POST /api/v1/github/pr/merge`: a confirmed, owner-approved squash merge for one worktree.
pub(super) async fn github_pr_merge_route(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: TeamBody,
) -> Response {
    let device = match machine_control_device(&state, &headers) {
        Ok(device) => device,
        Err(response) => return *response,
    };
    let (workspace_id, slug, request): (_, _, RemoteConfirmedWriteBody) =
        match worktree_write_target(body) {
            Ok(target) => target,
            Err(response) => return response,
        };
    let approvals = match phone_approvals(
        &state,
        device,
        crate::remote::approval_receipts::ApprovalOp::PrMerge,
    ) {
        Ok(approvals) => approvals,
        Err(response) => return response,
    };
    let store = match companion_store().await {
        Ok(store) => store,
        Err(response) => return response,
    };
    match crate::ipc::github_pr_write::github_pr_merge_for_remote(
        state.workspace_registry.clone(),
        store,
        approvals,
        phone_origin(request.approval_receipt_id),
        workspace_id,
        slug,
        request.confirmation,
    )
    .await
    {
        Ok(receipt) => ([(header::CACHE_CONTROL, "no-store")], Json(receipt)).into_response(),
        Err(error) => ipc_refusal(error),
    }
}
