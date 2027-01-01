//! The /events WebSocket.

use super::*;

pub async fn ws_events_handler(
    ws: WebSocketUpgrade,
    Query(query): Query<AuthQuery>,
    headers: HeaderMap,
    State(state): State<Arc<RemoteGatewayState>>,
) -> Result<Response, (StatusCode, String)> {
    let token = socket_token(&state, &headers, &query, "/api/v1/events")
        .ok_or((StatusCode::UNAUTHORIZED, "Missing auth token".into()))?;
    let device = state
        .auth_manager
        .validate_token_async(&token)
        .await
        .map_err(|_| (StatusCode::UNAUTHORIZED, "Invalid or revoked token".into()))?;
    let mut revocation = state
        .auth_manager
        .device_revocation(&device.id)
        .map_err(|_| (StatusCode::UNAUTHORIZED, "Invalid or revoked token".into()))?;

    // Subscribe before reading the snapshot: a desktop focus change in between
    if device.access_scope == DeviceAccessScope::Machine {
        if device.permission != DevicePermission::Control {
            return Err((StatusCode::FORBIDDEN, "MACHINE_ACCESS_REQUIRED".into()));
        }
        let services = state.machine_services.as_ref().ok_or((
            StatusCode::SERVICE_UNAVAILABLE,
            "MACHINE_SERVICE_UNAVAILABLE".into(),
        ))?;
        let receiver = services.workspaces.machine_events.subscribe();
        // The owner's own devices (agent control admits them, a same-account machine peer unless
        // excluded) also get prompt bodies on the `panel.session` frames; every other machine
        // device gets state only. The socket asks the policy again for every frame, so a later
        // change takes effect at once.
        return Ok(ws.on_upgrade(move |socket| async move {
            let _awake = state.activity_lease.attach();
            let _ = while_device_authorized(
                &mut revocation,
                crate::remote::machine_events::serve(socket, state, receiver, device, token),
            )
            .await;
        }));
    }

    // Subscribe before reading the snapshot: a desktop focus change in between
    // is then queued as a follow-up event, never missed by this client.
    let rx = state.event_tx.subscribe();
    let agent_rx = state.agent_events.subscribe();
    let history_rx = state.agent_events.subscribe_history();
    let selection_rx = state.device_selection_watch_rx(&device.id);
    let pending_handoffs = state.pending_browser_handoffs();
    Ok(ws.on_upgrade(move |socket| async move {
        let _awake = state.activity_lease.attach();
        let _ = while_device_authorized(
            &mut revocation,
            handle_events_socket(
                socket,
                rx,
                agent_rx,
                history_rx,
                DeviceView {
                    state: Arc::clone(&state),
                    device_id: device.id,
                    selection_rx,
                },
                pending_handoffs,
            ),
        )
        .await;
    }))
}

/// Biased cancellation also checks the retained watch value before the first
/// poll of work. The work future owns all socket pumps, so dropping it cancels
/// pending sends/input/attachments, rather than detaching spawned tasks.
pub async fn while_device_authorized<T>(
    revocation: &mut tokio::sync::watch::Receiver<bool>,
    work: impl std::future::Future<Output = T>,
) -> Option<T> {
    tokio::select! {
        biased;
        _ = revocation.wait_for(|revoked| *revoked) => None,
        result = work => Some(result),
    }
}

/// The mirror events socket hides machine-only sessions, the same rule as prompt pushes.
///
/// A frame that does not name a session is not exposed when machine services can answer
/// ownership. With no machine services there is no machine-only session to hide.
pub async fn reference_history_mirror_frame(
    prompts: &mut crate::agent_control::events::PromptChangeFilter,
    machine_services: &Option<Arc<crate::daemon::MachineServices>>,
    frame: &str,
) -> Option<String> {
    let Some(services) = machine_services else {
        return Some(frame.to_string());
    };
    let session_id = crate::agent_control::events::reference_history_frame_session(frame)?;
    let exposed = match prompts.exposure(&session_id) {
        Some(exposed) => exposed,
        None => match mirror_session_exposed(&services.sessions, &session_id).await {
            Ok(exposed) => {
                prompts.remember_exposure(&session_id, exposed);
                exposed
            }
            // Unknown ownership stays hidden for this reading only.
            Err(()) => false,
        },
    };
    exposed.then(|| frame.to_string())
}

/// Whether a Mirror caller may see this session.
///
/// `Ok(false)` is machine-only. `Err` is an ownership lookup that failed; the mirror events
/// socket hides that reading and does not cache it. Callers with no machine services have
/// nothing to hide and do not call this.
pub async fn mirror_session_exposed(
    services: &Arc<dyn crate::machine_backend::MachineDaemonBackend>,
    session_id: &str,
) -> Result<bool, ()> {
    match services.machine_only_async(session_id).await {
        Ok(machine_only) => Ok(!machine_only),
        Err(_) => Err(()),
    }
}

/// The one device an events socket serves.
pub struct DeviceView {
    pub state: Arc<RemoteGatewayState>,
    pub device_id: String,
    pub selection_rx:
        tokio::sync::watch::Receiver<Option<crate::remote::device_selection::DeviceSelection>>,
}

impl DeviceView {
    fn selection_frame(&self) -> Option<String> {
        let selection = self.state.selection_for_device(&self.device_id)?;
        serde_json::to_string(&RemoteEventMessage {
            event: REMOTE_ACTIVE_SELECTION_CHANGED_EVENT.to_string(),
            payload: serde_json::to_value(selection).unwrap_or(serde_json::Value::Null),
        })
        .ok()
    }

    /// A desktop focus change must not move a device that selected for itself.
    fn own_selection_instead_of(&self, frame: String) -> String {
        let desktop_selection = serde_json::from_str::<serde_json::Value>(&frame)
            .is_ok_and(|message| message["event"] == REMOTE_ACTIVE_SELECTION_CHANGED_EVENT);
        if desktop_selection && self.state.device_selection(&self.device_id).is_some() {
            return self.selection_frame().unwrap_or(frame);
        }
        frame
    }
}

pub async fn handle_events_socket(
    mut socket: WebSocket,
    mut rx: broadcast::Receiver<String>,
    mut agent_rx: broadcast::Receiver<crate::agent_control::events::AgentObservation>,
    mut history_rx: broadcast::Receiver<String>,
    mut view: DeviceView,
    pending_handoffs: Vec<BrowserHandoffRecord>,
) {
    let machine_services = view.state.machine_services.clone();
    if let Some(snapshot) = view.selection_frame() {
        if socket.send(Message::Text(snapshot.into())).await.is_err() {
            return;
        }
    }
    for handoff in pending_handoffs {
        let snapshot = serde_json::to_string(&RemoteEventMessage {
            event: BROWSER_HANDOFF_CHANGED_EVENT.to_string(),
            payload: serde_json::to_value(handoff).unwrap_or(serde_json::Value::Null),
        })
        .unwrap_or_default();
        if socket.send(Message::Text(snapshot.into())).await.is_err() {
            return;
        }
    }
    let mut prompts = crate::agent_control::events::PromptChangeFilter::default();
    let mut agent_open = true;
    let mut history_open = true;
    let mut selection_open = true;
    loop {
        let msg = tokio::select! {
            // The socket is read as well as written: a client that leaves (a close frame, or the
            // connection ending) ends the socket at once, not at the next event it would be sent.
            // An idle host may publish nothing for hours, and until this future returns the
            // socket keeps holding its awake lease.
            incoming = socket.recv() => match incoming {
                None | Some(Err(_)) | Some(Ok(Message::Close(_))) => break,
                // Clients send nothing on this socket; reading answers their pings.
                Some(Ok(_)) => continue,
            },
            event = rx.recv() => match event {
                Ok(msg) => view.own_selection_instead_of(msg),
                Err(_) => break,
            },
            changed = view.selection_rx.changed(), if selection_open => match changed {
                Ok(()) => match view.selection_frame() {
                    Some(frame) => frame,
                    None => continue,
                },
                Err(_) => {
                    selection_open = false;
                    continue;
                }
            },
            history = history_rx.recv(), if history_open => match history {
                Ok(frame) => match reference_history_mirror_frame(&mut prompts, &machine_services, &frame).await {
                    Some(frame) => frame,
                    None => continue,
                },
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => {
                    history_open = false;
                    continue;
                }
            },
            observation = agent_rx.recv(), if agent_open => match observation {
                Ok(observation) => {
                    // The mirror surface never names a machine-only session (same rule as the
                    // workspace state and terminal routes), so neither does its prompt push.
                    if let Some(services) = &machine_services {
                        let exposed = match prompts.exposure(&observation.session_id) {
                            Some(exposed) => exposed,
                            None => match mirror_session_exposed(
                                &services.sessions,
                                &observation.session_id,
                            )
                            .await
                            {
                                Ok(exposed) => {
                                    prompts.remember_exposure(&observation.session_id, exposed);
                                    exposed
                                }
                                // Unknown ownership stays hidden for this reading only.
                                Err(()) => false,
                            },
                        };
                        if !exposed {
                            continue;
                        }
                    }
                    match prompts.frame(&observation) {
                        Some(frame) => frame,
                        None => continue,
                    }
                }
                // A lagged reader only loses pushes; the client's prompt poll still converges.
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => {
                    agent_open = false;
                    continue;
                }
            },
        };
        if socket.send(Message::Text(msg.into())).await.is_err() {
            break;
        }
    }
}
