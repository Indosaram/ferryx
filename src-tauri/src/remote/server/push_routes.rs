//! Push subscription, preference and panel presence routes.

use super::*;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct PushUnsubscribeRequest {
    pub(super) endpoint: String,
}

pub(super) fn push_store_error(error: crate::remote::push::PushStoreError) -> (StatusCode, String) {
    use crate::remote::push::PushStoreError;
    let status = match error {
        PushStoreError::InvalidEndpoint => StatusCode::BAD_REQUEST,
        PushStoreError::ForeignEndpoint => StatusCode::FORBIDDEN,
        PushStoreError::Storage(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (status, error.to_string())
}

/// Runs a push store write on a blocking worker: the store persists to disk.
pub(super) async fn push_store_write<T: Send + 'static>(
    state: &Arc<RemoteGatewayState>,
    write: impl FnOnce(&crate::remote::push::PushStore) -> Result<T, crate::remote::push::PushStoreError>
        + Send
        + 'static,
) -> Result<T, (StatusCode, String)> {
    let push = Arc::clone(&state.push);
    crate::ipc::run_blocking(move || Ok(write(&push.store)))
        .await
        .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error.message))?
        .map_err(push_store_error)
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct VapidPublicKeyResponse {
    pub(super) public_key: String,
}

pub(super) async fn push_vapid_public_key(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
) -> Result<Json<VapidPublicKeyResponse>, (StatusCode, String)> {
    authenticate_bearer_or_cookie(&state, &headers).await?;
    let keys = state
        .push
        .vapid()
        .await
        .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error))?;
    Ok(Json(VapidPublicKeyResponse {
        public_key: keys.public_key().to_string(),
    }))
}

pub(super) async fn push_subscribe(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    Json(payload): Json<crate::remote::push::PushSubscribeRequest>,
) -> Result<StatusCode, (StatusCode, String)> {
    let device = authenticate_bearer_or_cookie(&state, &headers).await?;
    push_store_write(&state, move |store| store.subscribe(&device.id, payload)).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /api/v1/push/apns`: an iOS install registers its APNs device token, because a WKWebView
/// cannot create a Web Push subscription the way a browser does.
pub(super) async fn push_apns_subscribe(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    Json(payload): Json<crate::remote::push::PushApnsSubscribeRequest>,
) -> Result<StatusCode, (StatusCode, String)> {
    use crate::remote::apns::ApnsEnvironment;
    let device = authenticate_bearer_or_cookie(&state, &headers).await?;
    let environment = if payload.sandbox {
        ApnsEnvironment::Sandbox
    } else {
        ApnsEnvironment::Production
    };
    push_store_write(&state, move |store| {
        store.subscribe_apns(
            &device.id,
            &payload.token,
            environment,
            payload.phone_needs_input,
        )
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn push_unsubscribe(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    Json(payload): Json<PushUnsubscribeRequest>,
) -> Result<StatusCode, (StatusCode, String)> {
    let device = authenticate_bearer_or_cookie(&state, &headers).await?;
    push_store_write(&state, move |store| {
        store.unsubscribe(&device.id, &payload.endpoint)
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /api/v1/push/apns/unsubscribe`: the iOS install stops receiving alerts. Apple has no
/// push endpoint to delete, so the only record is the stored row: without this the token stays
/// registered and the phone keeps getting decision alerts after the user switched them off.
/// It takes no body because a WKWebView cannot read its own token back to name it.
pub(super) async fn push_apns_unsubscribe(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
) -> Result<StatusCode, (StatusCode, String)> {
    let device = authenticate_bearer_or_cookie(&state, &headers).await?;
    push_store_write(&state, move |store| store.revoke_apns_device(&device.id)).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn push_preferences(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    Json(payload): Json<crate::remote::push::PushPreferences>,
) -> Result<StatusCode, (StatusCode, String)> {
    let device = authenticate_bearer_or_cookie(&state, &headers).await?;
    let updated = push_store_write(&state, move |store| {
        store.set_preferences(&device.id, &payload)
    })
    .await?;
    if updated == 0 {
        return Err((
            StatusCode::NOT_FOUND,
            "No push subscription for this device".into(),
        ));
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct SessionMuteRequest {
    pub(super) session_ref: String,
    pub(super) muted: bool,
}

/// Mutes or unmutes phone push for one session (`<hostId>:<sessionId>`); the panel still lists
/// it. Muting changes what every paired phone receives, so only a Control device may do it.
pub(super) async fn push_session_mute(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    Json(payload): Json<SessionMuteRequest>,
) -> Result<StatusCode, (StatusCode, String)> {
    let device = authenticate_bearer_or_cookie(&state, &headers).await?;
    if device.permission != DevicePermission::Control {
        return Err((StatusCode::FORBIDDEN, "Control permission required".into()));
    }
    state
        .set_session_push_muted(&payload.session_ref, payload.muted)
        .await
        .map_err(|error| {
            let status = match error.code {
                crate::ipc::IpcErrorCode::InvalidRequest => StatusCode::BAD_REQUEST,
                _ => StatusCode::INTERNAL_SERVER_ERROR,
            };
            (status, error.message)
        })?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PanelPresenceRequest {
    pub(super) visible: bool,
    /// The client's screen is being captured or mirrored (absent: not reported).
    #[serde(default)]
    pub(super) screen_captured: Option<bool>,
    /// The client asked for every alert to stay silent (absent: off).
    #[serde(default)]
    pub(super) privacy_silence: Option<bool>,
}

/// A paired client says whether it shows the panel (on show, on hide, and on a heartbeat while
/// shown). While any client does, decision pushes are held back.
pub(super) async fn push_panel_presence(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    Json(payload): Json<PanelPresenceRequest>,
) -> Result<StatusCode, (StatusCode, String)> {
    let device = authenticate_bearer_or_cookie(&state, &headers).await?;
    state.set_panel_presence(
        &device.id,
        payload.visible,
        crate::notification::capture_guard::CaptureGuard::from_report(
            payload.screen_captured,
            payload.privacy_silence,
        ),
    );
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PushTestResponse {
    pub(super) sent: usize,
    pub(super) delivered: usize,
    pub(super) removed: usize,
}

/// Sends one test push to every subscription of the calling device, over both transports.
/// Desktop focus does not hold it back: the user asked for it.
pub(super) async fn push_test(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
) -> Result<Json<PushTestResponse>, (StatusCode, String)> {
    use crate::remote::push::{AgentStateNotification, SendOutcome};
    let device = authenticate_bearer_or_cookie(&state, &headers).await?;
    let targets = state.push.store.for_device(&device.id);
    // An iOS install has no PushManager and registers only an APNs token, so a Web Push only
    // lookup would answer 404 to exactly the phone whose settings button asked.
    let apns_targets = state.push.store.apns_for_device(&device.id);
    let apns = if apns_targets.is_empty() {
        None
    } else {
        state.push.apns().await
    };
    let any_apns = apns.is_some();
    if (targets.is_empty() && apns_targets.is_empty())
        || state.auth_manager.live_device(&device.id).is_none()
    {
        return Err((
            StatusCode::NOT_FOUND,
            "No push subscription for this device".into(),
        ));
    }
    let notification = AgentStateNotification {
        agent_id: String::new(),
        agent_name: "Ferryx".into(),
        worktree: None,
        state: "test".into(),
        title: "Test alert".into(),
        body: "Phone alerts are working.".into(),
        url: None,
    };
    let mut outcomes = futures_util::future::join_all(
        targets
            .iter()
            .map(|sub| state.push.send(sub, &notification)),
    )
    .await;
    if let Some(sender) = &apns {
        outcomes.extend(
            futures_util::future::join_all(
                apns_targets
                    .iter()
                    .map(|sub| state.push.send_apns(sender, sub, &notification)),
            )
            .await,
        );
    }
    let delivered = outcomes
        .iter()
        .filter(|o| **o == SendOutcome::Delivered)
        .count();
    let removed = outcomes.iter().filter(|o| **o == SendOutcome::Gone).count();
    if delivered == 0 {
        // A token is registered but this daemon holds no Apple key, so nothing could be sent to
        // it. Answering 200 would tell the phone its alerts work when the alert never left here.
        if !apns_targets.is_empty() && !any_apns {
            return Err((
                StatusCode::BAD_GATEWAY,
                "APNs is not configured on this computer, so the test alert was not sent".into(),
            ));
        }
        if removed < outcomes.len() {
            let reason = outcomes
                .iter()
                .find_map(|outcome| match outcome {
                    SendOutcome::Failed(reason) => Some(reason.clone()),
                    _ => None,
                })
                .unwrap_or_default();
            return Err((StatusCode::BAD_GATEWAY, reason));
        }
    }
    Ok(Json(PushTestResponse {
        sent: outcomes.len(),
        delivered,
        removed,
    }))
}
