//! Vault remote lease and revocation routes.

use super::*;

pub(super) fn vault_remote_lease_machine_error(
    status: axum::http::StatusCode,
    code: &str,
) -> Refusal {
    Refusal::from(machine_error(status, code))
}

pub(super) fn verify_remote_lease_device_binding(
    device: &crate::remote::auth::DeviceInfo,
    request: &crate::vault::remote_lease::VaultLeaseRequestV1,
) -> Result<(), Refusal> {
    if device.access_scope != crate::remote::auth::DeviceAccessScope::Machine {
        return Err(vault_remote_lease_machine_error(
            axum::http::StatusCode::FORBIDDEN,
            "MACHINE_ACCESS_REQUIRED",
        ));
    }
    let expected_machine_id = device
        .account_machine_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(device.id.as_str());
    if request.remote_machine_id != expected_machine_id {
        return Err(vault_remote_lease_machine_error(
            axum::http::StatusCode::FORBIDDEN,
            "MACHINE_IDENTITY_MISMATCH",
        ));
    }
    let Some(expected_attach_pubkey) = device
        .attach_public_key
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return Err(vault_remote_lease_machine_error(
            axum::http::StatusCode::FORBIDDEN,
            "ATTACH_KEY_MISSING",
        ));
    };
    if request.remote_attach_pubkey_b64 != expected_attach_pubkey {
        return Err(vault_remote_lease_machine_error(
            axum::http::StatusCode::FORBIDDEN,
            "ATTACH_KEY_MISMATCH",
        ));
    }
    Ok(())
}

pub(super) async fn vault_remote_lease_request(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Response, Refusal> {
    let device = authenticate_machine_request_async(&state, &headers)
        .await
        .map_err(Refusal)?;
    if device.access_scope != DeviceAccessScope::Machine
        || device.permission != DevicePermission::Control
    {
        return Err(vault_remote_lease_machine_error(
            axum::http::StatusCode::FORBIDDEN,
            "MACHINE_ACCESS_REQUIRED",
        ));
    }
    let request: crate::vault::remote_lease::VaultLeaseRequestV1 =
        crate::remote::machine_protocol::decode_json(
            &body,
            crate::remote::machine_protocol::MACHINE_JSON_MAX_BYTES,
        )
        .map_err(|_| {
            vault_remote_lease_machine_error(axum::http::StatusCode::BAD_REQUEST, "INVALID_REQUEST")
        })?;
    verify_remote_lease_device_binding(&device, &request)?;
    let Some(slot) = state.vault_broker() else {
        return Err(vault_remote_lease_machine_error(
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "BROKER_UNAVAILABLE",
        ));
    };
    let Some(broker) = slot.broker().await else {
        return Err(vault_remote_lease_machine_error(
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "BROKER_UNAVAILABLE",
        ));
    };
    let principal = format!("ferryx:remote:{}", request.remote_machine_id);
    let home = crate::vault::broker_host::vault_home();
    // The key read touches the filesystem or the OS keystore, so it runs off the async workers.
    let key_home = home.clone();
    let pin_key = match ferryx_foundation::task::spawn_blocking(move || {
        crate::vault::remote_lease::existing_pin_file_key(&key_home)
    })
    .await
    .unwrap_or(Err(
        crate::vault::remote_lease::RemoteLeaseError::BrokerUnavailable,
    )) {
        Ok(Some(key)) => key,
        Ok(None) => {
            return Err(vault_remote_lease_machine_error(
                axum::http::StatusCode::FORBIDDEN,
                "DENIED",
            ));
        }
        Err(error) => {
            return Err(vault_remote_lease_machine_error(
                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                error.code(),
            ));
        }
    };
    match crate::vault::remote_lease::handle_remote_lease_request(
        &broker, &home, &pin_key, &principal, &request,
    )
    .await
    {
        Ok(grant) => Ok((axum::http::StatusCode::OK, axum::Json(grant)).into_response()),
        Err(err) => {
            let status = match err.code() {
                "VAULT_REMOTE_UNSUPPORTED"
                | "VAULT_REMOTE_UNSUPPORTED_PURPOSE"
                | "HTTP_EXECUTED_ON_MASTER_ONLY" => axum::http::StatusCode::NOT_IMPLEMENTED,
                "BROKER_UNAVAILABLE" => axum::http::StatusCode::SERVICE_UNAVAILABLE,
                "INVALID_REQUEST" => axum::http::StatusCode::BAD_REQUEST,
                "DENIED" | "REJECTED" | "OWNER_APPROVAL_REQUIRED" => {
                    axum::http::StatusCode::FORBIDDEN
                }
                _ => axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            };
            Err(vault_remote_lease_machine_error(status, err.code()))
        }
    }
}

/// Cursor for `GET /api/v1/vault/revocations/page`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct VaultRevocationPageQuery {
    pub(super) after: u64,
    #[serde(default)]
    pub(super) epoch: Option<String>,
}

/// `GET /api/v1/vault/revocations/page`: revocations issued after `after`, for a remote that polls
/// over the paired-host channel instead of holding the NDJSON stream open.
///
/// A cursor from an earlier ring, or one past what this ring issued, answers `truncated` so the
/// remote stops serving rather than run with a gap in its revocation history.
pub(super) async fn vault_remote_revocations_page(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    query: Result<Query<VaultRevocationPageQuery>, QueryRejection>,
) -> Result<Response, Refusal> {
    let device = authenticate_machine_request_async(&state, &headers)
        .await
        .map_err(Refusal)?;
    if device.access_scope != DeviceAccessScope::Machine
        || device.permission != DevicePermission::Control
    {
        return Err(vault_remote_lease_machine_error(
            axum::http::StatusCode::FORBIDDEN,
            "MACHINE_ACCESS_REQUIRED",
        ));
    }
    let Query(query) = query.map_err(|_| {
        vault_remote_lease_machine_error(axum::http::StatusCode::BAD_REQUEST, "INVALID_REQUEST")
    })?;
    let Some(slot) = state.vault_broker() else {
        return Err(vault_remote_lease_machine_error(
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "BROKER_UNAVAILABLE",
        ));
    };
    let page = slot
        .remote_revocations()
        .since_in_epoch(query.after, query.epoch.as_deref());
    Ok((axum::http::StatusCode::OK, axum::Json(page)).into_response())
}

pub(super) async fn vault_remote_revocations_stream(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
) -> Result<Response, Refusal> {
    let device = authenticate_machine_request_async(&state, &headers)
        .await
        .map_err(Refusal)?;
    if device.access_scope != DeviceAccessScope::Machine
        || device.permission != DevicePermission::Control
    {
        return Err(vault_remote_lease_machine_error(
            axum::http::StatusCode::FORBIDDEN,
            "MACHINE_ACCESS_REQUIRED",
        ));
    }
    let revoked_watch = state
        .auth_manager
        .device_revocation(&device.id)
        .map_err(|_| {
            vault_remote_lease_machine_error(axum::http::StatusCode::UNAUTHORIZED, "UNAUTHORIZED")
        })?;
    let Some(slot) = state.vault_broker() else {
        return Err(vault_remote_lease_machine_error(
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "BROKER_UNAVAILABLE",
        ));
    };
    let rx = slot.remote_revocations().subscribe();
    let stream = futures_util::stream::unfold(
        (rx, revoked_watch),
        |(mut rx, mut revoked_watch)| async move {
            loop {
                if *revoked_watch.borrow() {
                    return None;
                }
                let next_revoke = tokio::select! {
                    biased;
                    changed = revoked_watch.changed() => {
                        if changed.is_err() || *revoked_watch.borrow() {
                            return None;
                        }
                        continue;
                    }
                    received = rx.recv() => match received {
                        Ok(revoke) => revoke,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            crate::vault::remote_lease::VaultRevokeV1::all()
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
                    },
                };
                match serde_json::to_vec(&next_revoke) {
                    Ok(mut line) => {
                        line.push(b'\n');
                        return Some((
                            Ok::<axum::body::Bytes, std::convert::Infallible>(
                                axum::body::Bytes::from(line),
                            ),
                            (rx, revoked_watch),
                        ));
                    }
                    Err(error) => {
                        tracing::error!(%error, "Failed to serialize vault revocation frame");
                        continue;
                    }
                }
            }
        },
    );
    Ok((
        axum::http::StatusCode::OK,
        [
            (axum::http::header::CONTENT_TYPE, "application/x-ndjson"),
            (axum::http::header::CACHE_CONTROL, "no-store"),
        ],
        axum::body::Body::from_stream(stream),
    )
        .into_response())
}

/// `GET /api/v1/vault/approvals/pending`: lists remote-eligible pending vault and headless
/// browser approvals on this target. Machine + Control devices only; view-only and phone/mirror
/// devices are refused with 403 `APPROVAL_FORBIDDEN_TRANSPORT` and audited.
pub(super) async fn vault_remote_approvals_pending(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
) -> Result<Response, Refusal> {
    let device = authenticate_machine_request_async(&state, &headers)
        .await
        .map_err(Refusal)?;
    if device.access_scope != DeviceAccessScope::Machine
        || device.permission != DevicePermission::Control
    {
        state
            .remote_approvals()
            .audit_refusal(
                None,
                None,
                crate::vault::remote_approval::APPROVAL_FORBIDDEN_TRANSPORT,
                Some(&device.id),
                None,
            )
            .await;
        return Err(vault_remote_lease_machine_error(
            axum::http::StatusCode::FORBIDDEN,
            crate::vault::remote_approval::APPROVAL_FORBIDDEN_TRANSPORT,
        ));
    }
    let approvals = state.remote_approvals().list_pending_offers().await;
    Ok((
        axum::http::StatusCode::OK,
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        axum::Json(serde_json::json!({ "approvals": approvals })),
    )
        .into_response())
}

/// `POST /api/v1/vault/approvals/{approval_id}/decide`: accepts a signed
/// [`crate::vault::remote_approval::RemoteApprovalDecisionEnvelope`] from a paired Machine +
/// Control peer. View-only and phone/mirror devices are refused with 403
/// `APPROVAL_FORBIDDEN_TRANSPORT` and audited.
pub(super) async fn vault_remote_approval_decide(
    AxumPath(approval_id_raw): AxumPath<String>,
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Response, Refusal> {
    let device = authenticate_machine_request_async(&state, &headers)
        .await
        .map_err(Refusal)?;
    if device.access_scope != DeviceAccessScope::Machine
        || device.permission != DevicePermission::Control
    {
        state
            .remote_approvals()
            .audit_refusal(
                uuid::Uuid::parse_str(&approval_id_raw).ok(),
                None,
                crate::vault::remote_approval::APPROVAL_FORBIDDEN_TRANSPORT,
                Some(&device.id),
                None,
            )
            .await;
        return Err(vault_remote_lease_machine_error(
            axum::http::StatusCode::FORBIDDEN,
            crate::vault::remote_approval::APPROVAL_FORBIDDEN_TRANSPORT,
        ));
    }
    let Ok(path_approval_id) = uuid::Uuid::parse_str(&approval_id_raw) else {
        state
            .remote_approvals()
            .audit_refusal(
                None,
                None,
                crate::vault::remote_approval::APPROVAL_INVALID_REQUEST,
                Some(&device.id),
                None,
            )
            .await;
        return Err(vault_remote_lease_machine_error(
            axum::http::StatusCode::BAD_REQUEST,
            crate::vault::remote_approval::APPROVAL_INVALID_REQUEST,
        ));
    };
    let envelope: crate::vault::remote_approval::RemoteApprovalDecisionEnvelope =
        crate::remote::machine_protocol::decode_json(
            &body,
            crate::vault::remote_approval::REMOTE_APPROVAL_BODY_MAX_BYTES,
        )
        .map_err(|_| {
            vault_remote_lease_machine_error(
                axum::http::StatusCode::BAD_REQUEST,
                crate::vault::remote_approval::APPROVAL_INVALID_REQUEST,
            )
        })?;
    if envelope.approval_id != path_approval_id {
        state
            .remote_approvals()
            .audit_refusal(
                Some(path_approval_id),
                None,
                crate::vault::remote_approval::APPROVAL_INVALID_REQUEST,
                Some(&envelope.signer_device_id),
                None,
            )
            .await;
        return Err(vault_remote_lease_machine_error(
            axum::http::StatusCode::BAD_REQUEST,
            crate::vault::remote_approval::APPROVAL_INVALID_REQUEST,
        ));
    }
    match state.remote_approvals().submit_decision(envelope).await {
        Ok(decision) => Ok((
            axum::http::StatusCode::OK,
            [(axum::http::header::CACHE_CONTROL, "no-store")],
            axum::Json(decision),
        )
            .into_response()),
        Err(error) => Err(vault_remote_lease_machine_error(
            error.http_status(),
            error.code(),
        )),
    }
}
