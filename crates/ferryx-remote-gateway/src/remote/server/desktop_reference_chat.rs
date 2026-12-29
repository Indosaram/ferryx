//! The owner-socket entry to reference chat.

use super::*;

// ---------------------------------------------------------------------------------------------
// Desktop bridge
// ---------------------------------------------------------------------------------------------

tokio::task_local! {
    /// Set only by [desktop_reference_chat], which the daemon reaches from its owner-only local
    /// socket. No HTTP request runs inside this scope, so no header can supply it.
    pub static DESKTOP_REFERENCE_TRUST: DeviceInfo;
}

pub fn desktop_reference_device() -> DeviceInfo {
    DeviceInfo {
        id: "desktop-local".to_string(),
        name: "Ferryx desktop".to_string(),
        permission: DevicePermission::Control,
        access_scope: DeviceAccessScope::Machine,
        created_at: 0,
        last_seen_at: 0,
        revoked: false,
        installation_id: None,
        attach_public_key: None,
        account_machine_id: None,
        ssh_login_grant: false,
    }
}

pub fn desktop_reference_chat_identity(
    state: &RemoteGatewayState,
) -> crate::daemon::protocol::DesktopReferenceChatIdentity {
    crate::daemon::protocol::DesktopReferenceChatIdentity {
        host_id: reference_files::reference_host_id(),
        owner_id: state.reference_owner_id.clone(),
        epoch: state
            .daemon_epoch
            .load(std::sync::atomic::Ordering::Acquire)
            .to_string(),
    }
}

/// Serves one allowlisted desktop chat-lens request through the same reference-chat handlers,
/// input queue and owner/epoch/provider fences the HTTP routes use.
pub async fn desktop_reference_chat(
    state: &Arc<RemoteGatewayState>,
    request: crate::daemon::protocol::DesktopReferenceChatRequest,
) -> crate::daemon::protocol::DesktopReferenceChatReply {
    let response = DESKTOP_REFERENCE_TRUST
        .scope(
            desktop_reference_device(),
            desktop_reference_chat_route(Arc::clone(state), request),
        )
        .await;
    desktop_reference_chat_reply(response).await
}

/// Stages or removes one chat attachment for a local desktop pane through the same handlers
/// (`reference_chat_stage_file` / `reference_chat_delete_file`) and `DESKTOP_REFERENCE_TRUST`
/// that the HTTP routes use, populating and cleaning the daemon's `reference_chat_runtime().staged`.
pub async fn desktop_reference_chat_file(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
    op: crate::daemon::protocol::ReferenceChatFileOp,
) -> crate::daemon::protocol::DesktopChatFileReply {
    let response = DESKTOP_REFERENCE_TRUST
        .scope(
            desktop_reference_device(),
            desktop_reference_chat_file_route(
                Arc::clone(state),
                session_id.to_string(),
                op.clone(),
            ),
        )
        .await;
    let status = response.status().as_u16();
    match axum::body::to_bytes(response.into_body(), REFERENCE_CHAT_MUTATION_MAX_BYTES).await {
        Ok(bytes) => {
            crate::remote::reference_chat::paired_forward::file_reply(&op, status, bytes.to_vec())
        }
        Err(error) => crate::daemon::protocol::DesktopChatFileReply {
            status: 500,
            body: serde_json::json!({
                "error": {
                    "code": "INTERNAL_ERROR",
                    "message": format!("the reference-chat file response could not be read: {error}"),
                    "retryable": false,
                }
            }),
        },
    }
}

async fn desktop_reference_chat_file_route(
    state: Arc<RemoteGatewayState>,
    session_id: String,
    op: crate::daemon::protocol::ReferenceChatFileOp,
) -> Response {
    let identity = desktop_reference_chat_identity(&state);
    let epoch = state
        .daemon_epoch
        .load(std::sync::atomic::Ordering::Acquire);
    match op {
        crate::daemon::protocol::ReferenceChatFileOp::Stage { params } => {
            let target = crate::scoped_contracts::TargetRef {
                host_id: identity.host_id,
                owner_id: identity.owner_id,
                epoch: crate::scoped_contracts::Epoch(epoch),
                backend_session_id: session_id.clone(),
            };
            let envelope = serde_json::json!({
                "requestId": uuid::Uuid::new_v4().to_string(),
                "target": target,
                "params": params,
            });
            let body = match serde_json::to_vec(&envelope) {
                Ok(body) => body,
                Err(error) => {
                    return reference_chat_error(
                        ScopeErrorCode::InvalidRequest,
                        format!("the stage envelope is not writable: {error}"),
                    )
                }
            };
            let http = match axum::http::Request::builder()
                .method(axum::http::Method::POST)
                .header(header::CONTENT_TYPE, "application/json")
                .body(axum::body::Body::from(body))
            {
                Ok(http) => http,
                Err(error) => {
                    return reference_chat_error(
                        ScopeErrorCode::InvalidRequest,
                        format!("the stage request is not buildable: {error}"),
                    )
                }
            };
            reference_chat_stage_file(State(state), AxumPath(session_id), http).await
        }
        crate::daemon::protocol::ReferenceChatFileOp::Remove { attachment_id } => {
            let query = ReferenceChatReadQuery {
                host_id: Some(identity.host_id),
                owner_id: Some(identity.owner_id),
                epoch: Some(identity.epoch),
                backend_session_id: Some(session_id.clone()),
                provider_session_id: None,
                registry_id: None,
                limit: None,
                cursor: None,
                cursor_stream: None,
                after: None,
                payload_ref: None,
                thumbnail: None,
                q: None,
            };
            reference_chat_delete_file(
                State(state),
                AxumPath((session_id, attachment_id)),
                Ok(Query(query)),
                HeaderMap::new(),
            )
            .await
        }
    }
}

pub fn desktop_reference_mutation_envelope(
    request: &crate::daemon::protocol::DesktopReferenceChatRequest,
    target: &crate::scoped_contracts::TargetRef,
) -> serde_json::Value {
    if request.kind == crate::daemon::protocol::DesktopReferenceChatKind::Control {
        let mut map = serde_json::Map::new();
        map.insert("requestId".into(), serde_json::json!(request.request_id));
        map.insert("target".into(), serde_json::json!(target));
        map.insert(
            "providerSessionId".into(),
            serde_json::json!(request.target.provider_session_id),
        );
        map.insert("registryId".into(), serde_json::json!(request.registry_id));
        if let Some(params) = request.params.as_object() {
            if let Some(control_id) = params.get("controlId") {
                map.insert("controlId".into(), control_id.clone());
            }
            if let Some(value_id) = params.get("valueId") {
                map.insert("valueId".into(), value_id.clone());
            }
        }
        return serde_json::Value::Object(map);
    }
    serde_json::json!({
        "requestId": request.request_id,
        "target": target,
        "providerSessionId": request.target.provider_session_id,
        "registryId": request.registry_id,
        "params": request.params,
    })
}

pub async fn desktop_reference_chat_route(
    state: Arc<RemoteGatewayState>,
    request: crate::daemon::protocol::DesktopReferenceChatRequest,
) -> Response {
    use crate::daemon::protocol::DesktopReferenceChatKind as Kind;
    let session_id = request.target.target.backend_session_id.clone();
    if request.kind.is_read() {
        let query = match desktop_reference_read_query(&request, None) {
            Ok(query) => query,
            Err(error) => return reference_chat_refusal(&error),
        };
        return match request.kind {
            Kind::History => {
                reference_chat_history(
                    State(state),
                    AxumPath(session_id),
                    Ok(Query(query)),
                    HeaderMap::new(),
                )
                .await
            }
            Kind::Prompt => {
                reference_chat_prompt(
                    State(state),
                    AxumPath(session_id),
                    Ok(Query(query)),
                    HeaderMap::new(),
                )
                .await
            }
            Kind::Payload => {
                reference_chat_payload(
                    State(state),
                    AxumPath(session_id),
                    Ok(Query(query)),
                    HeaderMap::new(),
                )
                .await
            }
            Kind::Image => {
                reference_chat_image(
                    State(state),
                    AxumPath(session_id),
                    Ok(Query(query)),
                    HeaderMap::new(),
                )
                .await
            }
            Kind::WorkspaceFiles => {
                reference_chat_workspace_files(
                    State(state),
                    AxumPath(session_id),
                    Ok(Query(query)),
                    HeaderMap::new(),
                )
                .await
            }
            Kind::Submit
            | Kind::Stop
            | Kind::Answer
            | Kind::Control
            | Kind::ResolvePrompt
            | Kind::Queue => {
                unreachable!("read branch only handles read kinds")
            }
        };
    }
    let envelope = desktop_reference_mutation_envelope(&request, &request.target.target);
    let body = match serde_json::to_vec(&envelope) {
        Ok(body) => body,
        Err(error) => {
            return reference_chat_error(
                ScopeErrorCode::InvalidRequest,
                format!("the mutation envelope is not writable: {error}"),
            )
        }
    };
    let http = match axum::http::Request::builder()
        .method(axum::http::Method::POST)
        .header(header::CONTENT_TYPE, "application/json")
        .body(axum::body::Body::from(body))
    {
        Ok(http) => http,
        Err(error) => {
            return reference_chat_error(
                ScopeErrorCode::InvalidRequest,
                format!("the mutation request is not buildable: {error}"),
            )
        }
    };
    match request.kind {
        Kind::Submit => reference_chat_submit(State(state), AxumPath(session_id), http).await,
        Kind::Stop => reference_chat_stop(State(state), AxumPath(session_id), http).await,
        Kind::Answer => reference_chat_answer(State(state), AxumPath(session_id), http).await,
        Kind::Control => reference_chat_control(State(state), AxumPath(session_id), http).await,
        Kind::ResolvePrompt => {
            reference_chat_resolve_prompt(State(state), AxumPath(session_id), http).await
        }
        Kind::Queue => reference_chat_queue(State(state), AxumPath(session_id), http).await,
        Kind::History | Kind::Prompt | Kind::Payload | Kind::Image | Kind::WorkspaceFiles => {
            unreachable!("mutation branch only handles mutation kinds")
        }
    }
}

pub fn desktop_reference_read_query(
    request: &crate::daemon::protocol::DesktopReferenceChatRequest,
    rebound: Option<&crate::scoped_contracts::TargetRef>,
) -> Result<ReferenceChatReadQuery, ScopeError> {
    #[derive(Deserialize, Default)]
    #[serde(rename_all = "camelCase")]
    struct ReadParams {
        #[serde(default)]
        cursor: Option<reference_types::ReferenceHistoryCursor>,
        #[serde(default)]
        limit: Option<usize>,
        #[serde(default)]
        after: Option<serde_json::Value>,
        #[serde(default, rename = "ref", alias = "payloadRef", alias = "imageRef")]
        payload_ref: Option<String>,
        #[serde(default)]
        thumbnail: Option<bool>,
        #[serde(default)]
        q: Option<String>,
    }
    let params = match &request.params {
        serde_json::Value::Null => ReadParams::default(),
        value => serde_json::from_value::<ReadParams>(value.clone()).map_err(|error| {
            reference_chat_scope(
                ScopeErrorCode::InvalidRequest,
                format!("the read params are not readable: {error}"),
            )
        })?,
    };
    let after = match params.after {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(text)) => Some(text),
        Some(value) => Some(value.to_string()),
    };
    let target = rebound.unwrap_or(&request.target.target);
    Ok(ReferenceChatReadQuery {
        host_id: Some(target.host_id.clone()),
        owner_id: Some(target.owner_id.clone()),
        epoch: Some(target.epoch.0.to_string()),
        backend_session_id: Some(target.backend_session_id.clone()),
        provider_session_id: request.target.provider_session_id.clone(),
        registry_id: request.registry_id.clone(),
        limit: params.limit,
        cursor: params.cursor.as_ref().map(|cursor| cursor.offset),
        cursor_stream: params.cursor.map(|cursor| cursor.stream_id),
        after,
        payload_ref: params.payload_ref,
        thumbnail: params.thumbnail,
        q: params.q,
    })
}

pub async fn desktop_reference_chat_reply(
    response: Response,
) -> crate::daemon::protocol::DesktopReferenceChatReply {
    let status = response.status().as_u16();
    let body =
        match axum::body::to_bytes(response.into_body(), REFERENCE_CHAT_MUTATION_MAX_BYTES).await {
            Ok(bytes) if bytes.is_empty() => serde_json::Value::Null,
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|_| {
                serde_json::Value::String(String::from_utf8_lossy(&bytes).into_owned())
            }),
            Err(error) => serde_json::json!({
                "error": {
                    "code": "INTERNAL_ERROR",
                    "message": format!("the reference-chat response could not be read: {error}"),
                    "retryable": false,
                }
            }),
        };
    crate::daemon::protocol::DesktopReferenceChatReply { status, body }
}
