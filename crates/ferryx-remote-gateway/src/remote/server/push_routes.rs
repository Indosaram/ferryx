//! Push subscription, preference and panel presence routes.

use super::*;

pub fn push_store_error(error: crate::remote::push::PushStoreError) -> (StatusCode, String) {
    use crate::remote::push::PushStoreError;
    let status = match error {
        PushStoreError::InvalidEndpoint => StatusCode::BAD_REQUEST,
        PushStoreError::ForeignEndpoint => StatusCode::FORBIDDEN,
        PushStoreError::Storage(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (status, error.to_string())
}

/// Runs a push store write on a blocking worker: the store persists to disk.
pub async fn push_store_write<T: Send + 'static>(
    state: &Arc<RemoteGatewayState>,
    write: impl FnOnce(&crate::remote::push::PushStore) -> Result<T, crate::remote::push::PushStoreError>
        + Send
        + 'static,
) -> Result<T, (StatusCode, String)> {
    let push = Arc::clone(&state.push);
    ferryx_foundation::blocking::run_blocking(move || Ok(write(&push.store)))
        .await
        .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error.message))?
        .map_err(push_store_error)
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PushRegisterResponse {
    pub ok: bool,
    pub grant: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PushSealKeyRequest {
    pub seal_key_b64: String,
}

/// `POST /api/v1/push/apns`: an iOS install registers its APNs device token (and optional
/// E2EE `sealKeyB64`), returning `{ ok: true, grant }`.
pub async fn push_apns_subscribe(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    Json(payload): Json<crate::remote::push::PushApnsSubscribeRequest>,
) -> Result<Json<PushRegisterResponse>, (StatusCode, String)> {
    use crate::remote::apns::ApnsEnvironment;
    let device = authenticate_bearer(&state, &headers).await?;
    let device_id = device.id.clone();
    let environment = if payload.sandbox {
        ApnsEnvironment::Sandbox
    } else {
        ApnsEnvironment::Production
    };
    let prefs = (payload.phone_finished_mode.is_some()
        || payload.phone_error_enabled.is_some()
        || payload.phone_loudness.is_some())
    .then_some(crate::remote::push::PushPreferences {
        phone_needs_input: Some(payload.phone_needs_input),
        phone_finished_mode: payload.phone_finished_mode,
        phone_error_enabled: payload.phone_error_enabled,
        phone_loudness: payload.phone_loudness,
    });
    let seal_key_update = payload.seal_key_b64.map(Some);
    push_store_write(&state, move |store| {
        store.subscribe_apns_with_options(
            &device_id,
            &payload.token,
            environment,
            payload.phone_needs_input,
            prefs.as_ref(),
            seal_key_update,
        )
    })
    .await?;
    Ok(Json(PushRegisterResponse {
        ok: true,
        grant: device.id,
    }))
}

/// `POST /api/v1/push/seal-key`: registers or rotates the calling device's 32-byte E2EE push
/// seal key (`{ sealKeyB64 }`), returning `{ ok: true, grant }`.
pub async fn push_seal_key(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    Json(payload): Json<PushSealKeyRequest>,
) -> Result<Json<PushRegisterResponse>, (StatusCode, String)> {
    let device = authenticate_bearer(&state, &headers).await?;
    let device_id = device.id.clone();
    push_store_write(&state, move |store| {
        store.set_device_seal_key(&device_id, Some(payload.seal_key_b64))
    })
    .await?;
    Ok(Json(PushRegisterResponse {
        ok: true,
        grant: device.id,
    }))
}

/// `POST /api/v1/push/apns/unsubscribe`: the iOS install stops receiving alerts. Apple has no
/// push endpoint to delete, so the only record is the stored row: without this the token stays
/// registered and the phone keeps getting decision alerts after the user switched them off.
/// It takes no body because a WKWebView cannot read its own token back to name it.
pub async fn push_apns_unsubscribe(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
) -> Result<StatusCode, (StatusCode, String)> {
    let device = authenticate_bearer(&state, &headers).await?;
    push_store_write(&state, move |store| {
        store.unsubscribe_apns_device(&device.id)
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /api/v1/push/fcm`: an Android install registers its FCM registration token (and
/// optional E2EE `sealKeyB64`), returning `{ ok: true, grant }`.
pub async fn push_fcm_subscribe(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    Json(payload): Json<crate::remote::push::PushFcmSubscribeRequest>,
) -> Result<Json<PushRegisterResponse>, (StatusCode, String)> {
    let device = authenticate_bearer(&state, &headers).await?;
    let device_id = device.id.clone();
    let prefs = (payload.phone_finished_mode.is_some()
        || payload.phone_error_enabled.is_some()
        || payload.phone_loudness.is_some())
    .then_some(crate::remote::push::PushPreferences {
        phone_needs_input: Some(payload.phone_needs_input),
        phone_finished_mode: payload.phone_finished_mode,
        phone_error_enabled: payload.phone_error_enabled,
        phone_loudness: payload.phone_loudness,
    });
    let seal_key_update = payload.seal_key_b64.map(Some);
    push_store_write(&state, move |store| {
        store.subscribe_fcm_with_options(
            &device_id,
            &payload.token,
            payload.phone_needs_input,
            prefs.as_ref(),
            seal_key_update,
        )
    })
    .await?;
    Ok(Json(PushRegisterResponse {
        ok: true,
        grant: device.id,
    }))
}

/// `POST /api/v1/push/fcm/unsubscribe`: drops every FCM registration owned by the calling device.
pub async fn push_fcm_unsubscribe(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
) -> Result<StatusCode, (StatusCode, String)> {
    let device = authenticate_bearer(&state, &headers).await?;
    push_store_write(&state, move |store| {
        store.unsubscribe_fcm_device(&device.id)
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn push_preferences(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    Json(payload): Json<crate::remote::push::PushPreferences>,
) -> Result<StatusCode, (StatusCode, String)> {
    let device = authenticate_bearer(&state, &headers).await?;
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
pub struct SessionMuteRequest {
    pub session_ref: String,
    pub muted: bool,
}

/// Mutes or unmutes phone push for one session (`<hostId>:<sessionId>`); the panel still lists
/// it. Muting changes what every paired phone receives, so only a Control device may do it, and
/// only for a session its grant covers.
pub async fn push_session_mute(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    Json(payload): Json<SessionMuteRequest>,
) -> Result<StatusCode, (StatusCode, String)> {
    let device = authenticate_bearer(&state, &headers).await?;
    if device.permission != DevicePermission::Control {
        return Err((StatusCode::FORBIDDEN, "Control permission required".into()));
    }
    if !state
        .session_ref_granted(&device, &payload.session_ref)
        .await
    {
        return Err((
            StatusCode::FORBIDDEN,
            crate::remote::device_grants::GrantRefusal::SessionNotGranted
                .code()
                .into(),
        ));
    }
    state
        .set_session_push_muted(&payload.session_ref, payload.muted)
        .await
        .map_err(|error| {
            let status = match error.code {
                ferryx_foundation::ipc_error::IpcErrorCode::InvalidRequest => {
                    StatusCode::BAD_REQUEST
                }
                _ => StatusCode::INTERNAL_SERVER_ERROR,
            };
            (status, error.message)
        })?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PanelPresenceRequest {
    pub visible: bool,
    /// The client's screen is being captured or mirrored (absent: not reported).
    #[serde(default)]
    pub screen_captured: Option<bool>,
    /// The client asked for every alert to stay silent (absent: off).
    #[serde(default)]
    pub privacy_silence: Option<bool>,
}

/// A paired client says whether it shows the panel (on show, on hide, and on a heartbeat while
/// shown). While any client does, decision pushes are held back.
pub async fn push_panel_presence(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    Json(payload): Json<PanelPresenceRequest>,
) -> Result<StatusCode, (StatusCode, String)> {
    let device = authenticate_bearer(&state, &headers).await?;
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
pub struct PushTestResponse {
    pub sent: usize,
    pub delivered: usize,
    pub removed: usize,
}

/// Sends one test push to every registration of the calling device.
/// Desktop focus does not hold it back: the user asked for it.
pub async fn push_test(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
) -> Result<Json<PushTestResponse>, (StatusCode, String)> {
    use crate::remote::push::{AgentStateNotification, SendOutcome};
    let device = authenticate_bearer(&state, &headers).await?;
    let targets = state.push.store.subscriptions_for_device(&device.id);
    if targets.is_empty() || state.auth_manager.live_device(&device.id).is_none() {
        return Err((
            StatusCode::NOT_FOUND,
            "No push subscription for this device".into(),
        ));
    }
    if state.push.apns().await.is_none() && state.push.relay().is_none() {
        return Err((
            StatusCode::BAD_GATEWAY,
            "No push transport is configured on this computer, so the test alert was not sent"
                .into(),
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
    // Route through PushActor's serialized FIFO outbound queue so per-device seal_seqs stay
    // strictly monotonic with concurrent alert and clear deliveries.
    let mut outcomes = Vec::with_capacity(targets.len());
    for sub in targets {
        outcomes.push(
            state
                .push_actor
                .send_test_push(&state, sub, notification.clone())
                .await,
        );
    }
    let delivered = outcomes
        .iter()
        .filter(|o| **o == SendOutcome::Delivered)
        .count();
    let removed = outcomes.iter().filter(|o| **o == SendOutcome::Gone).count();
    if delivered == 0 && removed < outcomes.len() {
        let reason = outcomes
            .iter()
            .find_map(|outcome| match outcome {
                SendOutcome::Failed(reason) => Some(reason.clone()),
                _ => None,
            })
            .unwrap_or_default();
        return Err((StatusCode::BAD_GATEWAY, reason));
    }
    Ok(Json(PushTestResponse {
        sent: outcomes.len(),
        delivered,
        removed,
    }))
}
