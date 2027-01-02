//! The terminal WebSocket for desktop-mirrored sessions.

use super::*;

/// How an admission-gate refusal reaches the socket-upgrade caller (todo 10).
///
/// The body is the stable, machine-readable refusal `code` (SCREAMING_SNAKE);
/// the client action is appended after a `|` as `action=<approve|reselect>` so
/// a client never has to reverse-engineer it from the bare 403:
///
/// - `SESSION_NOT_GRANTED_TO_DEVICE|action=approve` — the device was never
///   granted (or does not hold this session); the owner approves a grant.
/// - `SESSION_OUT_OF_DEVICE_SCOPE|action=reselect` — the device holds a grant
///   but the session it asks for lies outside that scope; it re-selects inside
///   its grant instead of asking for approval.
///
/// Both cases previously returned the same undifferentiated 403 body
/// ("Forbidden: session is not the active desktop session"), so a client could
/// not tell whether to approve or re-select.
pub fn grant_refusal_response(
    refusal: crate::remote::device_grants::GrantRefusal,
) -> (StatusCode, String) {
    let code = refusal.code();
    let action = refusal.action().as_str();
    (StatusCode::FORBIDDEN, format!("{code}|action={action}"))
}

/// A browser cannot read the body of a refused upgrade, so a client that asks with
/// `refusal=frame` is upgraded and told in one frame; every other caller keeps the typed 403.
fn refuse_terminal(
    ws: WebSocketUpgrade,
    refusal: crate::remote::device_grants::GrantRefusal,
    in_frame: bool,
) -> Result<Response, (StatusCode, String)> {
    if !in_frame {
        return Err(grant_refusal_response(refusal));
    }
    let frame = serde_json::json!({
        "type": "accessRefused",
        "code": refusal.code(),
        "action": refusal.action().as_str(),
    })
    .to_string();
    Ok(ws
        .on_upgrade(move |mut socket| async move {
            if socket
                .send(axum::extract::ws::Message::Text(frame.into()))
                .await
                .is_ok()
            {
                // The viewer may already be gone; there is nothing left to tell it.
                let _ = socket.send(axum::extract::ws::Message::Close(None)).await;
            }
        })
        .into_response())
}

pub async fn ws_terminal_handler(
    ws: WebSocketUpgrade,
    AxumPath(requested_session_id): AxumPath<String>,
    Query(query): Query<AuthQuery>,
    headers: HeaderMap,
    State(state): State<Arc<RemoteGatewayState>>,
) -> Result<Response, (StatusCode, String)> {
    // Callers may address a session by its raw ID or by a host-scoped ID of the form
    // "<host_id>::<session_id>" (see `worktree::parse_host_scoped_session_id`). The
    // session backend itself only knows about raw session IDs, so unwrap the scope
    // (if present) before doing any lookups or routing.
    let token = socket_token(
        &state,
        &headers,
        &query,
        // The ticket audience MUST be the path the client actually requested and
        // minted against. A host-scoped id (`<host_id>::<session_id>`) survives
        // `valid_socket_target` and is what the shipped client sends, so rebuilding
        // the audience from the unwrapped id here would never match the issued
        // target and every scoped connect would 401 with its ticket already spent.
        &format!("/api/v1/terminal/{requested_session_id}"),
    )
    .ok_or((StatusCode::UNAUTHORIZED, "Missing auth token".into()))?;
    let device = state
        .auth_manager
        .validate_token_async(&token)
        .await
        .map_err(|_| (StatusCode::UNAUTHORIZED, "Invalid or revoked token".into()))?;
    let refusal_in_frame = query.refusal.as_deref() == Some("frame");
    let mut revocation = state
        .auth_manager
        .device_revocation(&device.id)
        .map_err(|_| (StatusCode::UNAUTHORIZED, "Invalid or revoked token".into()))?;
    if device.access_scope == DeviceAccessScope::Machine {
        // Unscoped Machine devices pass; one the owner has scoped needs its grant.
        if let Err(refusal) = state.admit_session(&device, &requested_session_id).await {
            return refuse_terminal(ws, refusal, refusal_in_frame);
        }
        let json_refusal = headers
            .get("x-ferryx-refusal-format")
            .and_then(|value| value.to_str().ok())
            == Some("json");
        if state.machine_services.as_ref().is_some_and(|services| {
            services
                .sessions
                .has_legacy_peer_for_session(&requested_session_id)
        }) {
            let services = state
                .machine_services
                .as_ref()
                .expect("legacy peer services");
            return services
                .sessions
                .upgrade_legacy_owner_socket(
                    ws,
                    requested_session_id,
                    query,
                    token,
                    revocation,
                    json_refusal,
                )
                .await;
        }
        return machine_terminal_upgrade(
            ws,
            requested_session_id,
            query,
            device,
            revocation,
            state,
            json_refusal,
        )
        .await;
    }
    let session_id = parse_host_scoped_session_id(&requested_session_id)
        .map(|(_, id)| id.to_string())
        .unwrap_or(requested_session_id);
    let render_grid = query.render.as_deref() == Some("grid");
    if let Some(services) = &state.machine_services {
        match services.sessions.machine_only_async(&session_id).await {
            Ok(false) => {}
            Ok(true) => return Err((StatusCode::FORBIDDEN, "MACHINE_ACCESS_REQUIRED".into())),
            Err(code) => return Err(machine_socket_error(&code)),
        }
    }
    let requested_geometry = render_grid
        .then(|| requested_grid_geometry(&query))
        .flatten();
    let input_ack = query.input_ack.as_deref() == Some("1");

    let is_session_valid = match state.session_backend.describe_session(&session_id).await {
        Ok(details) if details.running => true,
        _ => {
            if let Some(session) = state.terminal_service.get_session(&session_id) {
                matches!(
                    session.state(),
                    crate::terminal::PtySessionState::Running
                        | crate::terminal::PtySessionState::Starting
                )
            } else if let Some(details) = state.terminal_service.remote().details(&session_id) {
                ssh_runtime_is_live(details.state)
            } else {
                state.terminal_service.list_sessions().contains(&session_id)
                    || state
                        .session_backend
                        .list_sessions()
                        .await
                        .contains(&session_id)
            }
        }
    };

    // Validity is not exposure: a connected SSH session may still be private.
    if !is_session_valid {
        return refuse_terminal(
            ws,
            crate::remote::device_grants::GrantRefusal::SessionNotGranted,
            refusal_in_frame,
        );
    }
    // Admission (todo 9/10): the device's grant and scope alone. What the desktop has
    // selected neither admits nor refuses. The refusal is typed: the client reads the code.
    let requested = RemoteActiveDesktopSelection {
        workspace_id: Some(session_workspace(&state, &session_id).await),
        session_id: Some(session_id.clone()),
        ..Default::default()
    };
    if let Err(refusal) = state.admit_device_selection(&device.id, Some(&requested)) {
        return refuse_terminal(ws, refusal, refusal_in_frame);
    }

    let mut initial_resized = false;
    let attachment = while_device_authorized(&mut revocation, async {
        if let Some((cols, rows)) =
            requested_geometry.filter(|_| device.permission == DevicePermission::Control)
        {
            if state.session_backend.recovery(&session_id).await?.is_none()
                && state
                    .session_backend
                    .resize(&session_id, cols, rows)
                    .await
                    .is_ok()
            {
                initial_resized = true;
            }
        }
        state
            .session_backend
            .attach_with_sequence(&session_id, None)
            .await
    })
    .await
    .ok_or((StatusCode::UNAUTHORIZED, "Invalid or revoked token".into()))?
    .map_err(|_| (StatusCode::NOT_FOUND, "Session not found".into()))?;

    Ok(ws.on_upgrade(move |socket| async move {
        let _awake = state.activity_lease.attach();
        let resized = Arc::new(std::sync::atomic::AtomicBool::new(initial_resized));
        let _ = while_device_authorized(
            &mut revocation,
            handle_terminal_socket(
                socket,
                session_id.clone(),
                attachment,
                GatewaySocketContext {
                    device,
                    state: Arc::clone(&state),
                },
                TerminalSocketOptions {
                    render_grid,
                    requested_geometry,
                    input_ack,
                    simple_input_ack: false,
                    resized: Arc::clone(&resized),
                },
            ),
        )
        .await;
        if resized.load(std::sync::atomic::Ordering::Acquire) {
            let _ = state
                .session_backend
                .restore_desktop_geometry(&session_id)
                .await;
        }
    }))
}

/// How one legacy terminal socket was asked to run.
pub struct TerminalSocketOptions {
    pub render_grid: bool,
    pub requested_geometry: Option<(u16, u16)>,
    /// Sequenced input (`inputAckV1`): whether the client asked for it (`inputAck=1`) until the
    /// socket's handshake, and from then on whether the socket advertised it.
    pub input_ack: bool,
    /// Fallback monotonic `{"type":"inputAck","inputSeq":N}` confirmation for raw binary input
    /// when the client asked for `inputAck=1` on a local PTY that could not bind `inputAckV1`.
    pub simple_input_ack: bool,
    pub resized: Arc<std::sync::atomic::AtomicBool>,
}

/// Additive, backward-compatible client input envelope carrying a monotonic `inputSeq` for
/// instant delivery verification (`{"type":"input","data":"\r","inputSeq":1}`).
/// Unknown fields are ignored so older and newer peers interoperate gracefully.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InputDeliveryEnvelope {
    #[serde(rename = "type")]
    pub kind: String,
    pub data: String,
    pub input_seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<String>,
}

/// Additive, backward-compatible server acknowledgement confirming that input sequence `inputSeq`
/// was written to the PTY (`{"type":"inputAck","inputSeq":1}`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SimpleInputAck {
    #[serde(rename = "type")]
    pub kind: String,
    pub input_seq: u64,
}

/// Parses an additive client input delivery envelope (`type == "input"` and `inputSeq >= 1`).
pub fn parse_input_delivery_envelope(text: &str) -> Option<InputDeliveryEnvelope> {
    let envelope: InputDeliveryEnvelope = serde_json::from_str(text).ok()?;
    if envelope.kind != "input" || envelope.input_seq == 0 {
        return None;
    }
    Some(envelope)
}

/// Encodes an additive server `inputAck` frame carrying a monotonic `inputSeq`.
pub fn simple_input_ack_message(input_seq: u64) -> Message {
    Message::Text(
        serde_json::to_string(&SimpleInputAck {
            kind: "inputAck".to_owned(),
            input_seq,
        })
        .expect("simple input ack serializes")
        .into(),
    )
}

/// Writes one additive [`InputDeliveryEnvelope`] to `backend` as `device` and returns its
/// [`simple_input_ack_message`] ONLY when the PTY write succeeds. The input fence runs first:
/// `Err` carries the `inputHeld` frame of a device that does not hold input, or nothing when the
/// frame may not be written or its write failed. `on_admitted` runs just before the write.
#[allow(clippy::too_many_arguments)]
pub async fn write_simple_input_envelope(
    backend: &Arc<dyn RemoteSessionBackend>,
    session_id: &str,
    envelope: &InputDeliveryEnvelope,
    device: &crate::remote::input_fence::InputDevice,
    can_control: bool,
    is_ssh: bool,
    is_outage: bool,
    on_admitted: impl FnOnce(),
) -> Result<Message, Option<Message>> {
    if !can_control || is_outage || envelope.input_seq == 0 {
        return Err(None);
    }
    let generation = if is_ssh {
        let generation = envelope
            .generation
            .as_deref()
            .and_then(|g| g.parse::<u64>().ok());
        Some(generation.ok_or(None)?)
    } else {
        None
    };
    let data = envelope.data.as_bytes();
    if let Some(refusal) =
        crate::remote::server::input_writes::input_fence_refusal_message(device, session_id, data)
    {
        return Err(Some(refusal));
    }
    on_admitted();
    match generation {
        Some(generation) => backend.write_generation(session_id, generation, data).await,
        None => backend.write_input(session_id, data).await,
    }
    .map_err(|_| None)?;
    Ok(simple_input_ack_message(envelope.input_seq))
}

pub async fn handle_terminal_socket(
    mut socket: WebSocket,
    session_id: String,
    attachment: SessionAttachment,
    context: GatewaySocketContext,
    options: TerminalSocketOptions,
) {
    let GatewaySocketContext { device, state } = context;
    let TerminalSocketOptions {
        render_grid,
        requested_geometry,
        input_ack: input_ack_requested,
        resized,
        ..
    } = options;
    let recovery_state = Arc::new(parking_lot::RwLock::new(None));
    let mut recovery = match state.session_backend.recovery(&session_id).await {
        Ok(recovery) => recovery,
        Err(_) => return,
    };
    let is_ssh = recovery.is_some();
    if let Some(stream) = recovery.as_mut() {
        let Some(status) = stream.next().await else {
            return;
        };
        if device.permission == DevicePermission::Control {
            if let Some((cols, rows)) = requested_geometry {
                if state
                    .session_backend
                    .resize_generation(&session_id, status.generation, cols, rows)
                    .await
                    .is_ok()
                {
                    resized.store(true, std::sync::atomic::Ordering::Release);
                }
            }
        }
        *recovery_state.write() = Some(status.clone());
        if socket
            .send(terminal_status_message(status, input_ack_requested))
            .await
            .is_err()
        {
            return;
        }
    }
    // A local PTY has no recovery generation; a client that asked for sequenced input gets a
    // `remoteStatus` binding it to the PTY's incarnation instead.
    let pty_incarnation = if input_ack_requested && !is_ssh {
        live_pty_incarnation(&state, &session_id)
    } else {
        None
    };
    // An SSH session fences sequenced input on its recovery generation instead, so it keeps the
    // client's request and advertises `inputAckV1` on every `remoteStatus`.
    let input_ack = if is_ssh {
        input_ack_requested
    } else {
        pty_incarnation.is_some()
    };
    // When a client asked for `inputAck=1` on a local PTY that has no incarnation for full
    // `inputAckV1`, emit lightweight monotonic `{"type":"inputAck","inputSeq":N}` acks after
    // raw binary writes succeed so instant Enter verification still works.
    let simple_input_ack = input_ack_requested && !input_ack && !is_ssh;
    if let Some(pty_incarnation) = pty_incarnation {
        if socket
            .send(local_input_status_message(&pty_incarnation))
            .await
            .is_err()
        {
            return;
        }
    }
    if render_grid {
        handle_terminal_grid_socket(
            socket,
            session_id,
            attachment,
            GatewaySocketContext { device, state },
            recovery,
            recovery_state,
            TerminalSocketOptions {
                render_grid,
                requested_geometry,
                input_ack,
                simple_input_ack,
                resized,
            },
        )
        .await;
        return;
    }

    let (mut sender, mut receiver) = socket.split();
    let SessionAttachment {
        snapshot,
        receiver: mut output_rx,
    } = attachment;
    let mut last_emitted_sequence = None;

    if snapshot.gap.is_some() || !snapshot.history.is_empty() {
        let frame = encode_remote_terminal_snapshot_frame(&snapshot, snapshot.gap.is_some());
        if sender.send(Message::Binary(frame.into())).await.is_err() {
            return;
        }
        last_emitted_sequence = snapshot.history_end_sequence;
    }

    // Answers to sequenced `remoteWrite` frames, sent by the writer below.
    let (input_answer_tx, mut input_answer_rx) = mpsc::channel::<Message>(GRID_OUTBOUND_CAPACITY);
    let session_backend = Arc::clone(&state.session_backend);
    let send_session_id = session_id.clone();
    let send_recovery_state = Arc::clone(&recovery_state);
    let mut send_task = std::pin::pin!(async move {
        loop {
            let output = tokio::select! {
                status = next_recovery(&mut recovery) => {
                    let Some(status) = status else { break; };
                    *send_recovery_state.write() = Some(status.clone());
                    if sender.send(terminal_status_message(status, input_ack)).await.is_err() { break; }
                    continue;
                }
                Some(answer) = input_answer_rx.recv() => {
                    if sender.send(answer).await.is_err() { break; }
                    continue;
                }
                output = output_rx.recv() => output,
            };
            match output {
                Ok(chunk) => {
                    if chunk.replay_gap.is_none()
                        && last_emitted_sequence.is_some_and(|last| chunk.sequence <= last)
                    {
                        continue;
                    }
                    let frame = encode_remote_terminal_output_frame(&chunk);
                    if sender.send(Message::Binary(frame.into())).await.is_err() {
                        break;
                    }
                    last_emitted_sequence = Some(chunk.sequence);
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    let recovered = match recover_remote_terminal_attachment(
                        &session_backend,
                        &send_session_id,
                        last_emitted_sequence,
                    )
                    .await
                    {
                        Ok(attachment) => attachment,
                        Err(_) => break,
                    };
                    output_rx = recovered.receiver;
                    let snapshot = recovered.snapshot;
                    // Without a gap this is a delta that continues what the client shows; a reset
                    // would erase everything before it.
                    let frame =
                        encode_remote_terminal_snapshot_frame(&snapshot, snapshot.gap.is_some());
                    if sender.send(Message::Binary(frame.into())).await.is_err() {
                        break;
                    }
                    if let Some(end_sequence) = snapshot.history_end_sequence {
                        last_emitted_sequence = Some(end_sequence);
                    }
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });

    let session_backend = Arc::clone(&state.session_backend);
    let session_id_clone = session_id.clone();
    let can_control = device.permission == DevicePermission::Control;
    let recv_recovery_state = Arc::clone(&recovery_state);
    let input_marks = Arc::clone(&state.agent_events);
    let read_state = Arc::clone(&state);
    // Input fencing (todo 12): this socket types as its paired device. One clone drives the
    // recv loop's writes; the other releases the right when this socket closes.
    let input_device = crate::remote::input_fence::InputDevice::PairedDevice(device.id.clone());
    let release_device = input_device.clone();

    let mut recv_task = std::pin::pin!(async move {
        let mut binary_input_seq: u64 = 0;
        while let Some(Ok(msg)) = receiver.next().await {
            match msg {
                Message::Binary(bytes) => {
                    let is_outage = recv_recovery_state.read().as_ref().is_some_and(|status| {
                        matches!(
                            status.state,
                            crate::terminal::remote::RemoteConnectionState::Reconnecting
                                | crate::terminal::remote::RemoteConnectionState::Disconnected
                                | crate::terminal::remote::RemoteConnectionState::Expired
                        )
                    });
                    if can_control && !is_outage && !is_ssh {
                        use crate::remote::input_fence::{
                            classify_input, input_fence, InputFenceVerdict,
                        };
                        let admitted = matches!(
                            input_fence().lock().admit_and_note(
                                &session_id_clone,
                                &input_device,
                                classify_input(&bytes)
                            ),
                            InputFenceVerdict::Admitted { .. }
                        );
                        if admitted {
                            note_remote_input(&read_state, &bytes);
                            agent_control_service::note_raw_write(
                                &input_marks,
                                &session_id_clone,
                                &bytes,
                            );
                            agent_control_service::note_human_keystrokes_bytes(
                                &session_id_clone,
                                &bytes,
                            );
                            let write_ok = session_backend
                                .write_input(&session_id_clone, &bytes)
                                .await
                                .is_ok();
                            // A chat submit right behind these keys waits for the pane to read them.
                            reference_chat_runtime().input.note_raw_input(
                                &session_id_clone,
                                reference_input::SystemReferenceClock.now_ms(),
                            );
                            if simple_input_ack && write_ok {
                                binary_input_seq = binary_input_seq.saturating_add(1);
                                if input_answer_tx
                                    .send(simple_input_ack_message(binary_input_seq))
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            }
                        }
                    }
                }
                Message::Text(text) => {
                    if let Ok(ctrl) = serde_json::from_str::<ClientControlMessage>(&text) {
                        if is_ssh {
                            if let ClientControlMessage::RemoteWrite { data, .. } = &ctrl {
                                if can_control {
                                    note_remote_input(&read_state, data.as_bytes());
                                    agent_control_service::note_raw_write(
                                        &input_marks,
                                        &session_id_clone,
                                        data.as_bytes(),
                                    );
                                }
                            }
                            if input_ack
                                && can_control
                                && matches!(ctrl, ClientControlMessage::RemoteWrite { .. })
                            {
                                if let Some(answer) = ssh_remote_write(
                                    &session_backend,
                                    &session_id_clone,
                                    &ctrl,
                                    &recv_recovery_state,
                                    &input_device,
                                )
                                .await
                                {
                                    if input_answer_tx.send(answer).await.is_err() {
                                        break;
                                    }
                                }
                                continue;
                            }
                            let ok = ssh_control(
                                &session_backend,
                                &session_id_clone,
                                &ctrl,
                                can_control,
                            )
                            .await;
                            if can_control
                                && matches!(&ctrl, ClientControlMessage::Signal { signal } if signal == "interrupt")
                            {
                                // An interrupt is typing: the fence refuses a non-holder's
                                // Ctrl-C so it never reaches the program (todo 12).
                                use crate::remote::input_fence::{
                                    input_fence, InputFenceVerdict, InputKind,
                                };
                                let admitted = matches!(
                                    input_fence().lock().admit_and_note(
                                        &session_id_clone,
                                        &input_device,
                                        InputKind::Typing
                                    ),
                                    InputFenceVerdict::Admitted { .. }
                                );
                                if admitted {
                                    let generation = recv_recovery_state
                                        .read()
                                        .as_ref()
                                        .map(|status| status.generation);
                                    if let Some(generation) = generation {
                                        let _ = session_backend
                                            .write_generation(
                                                &session_id_clone,
                                                generation,
                                                b"\x03",
                                            )
                                            .await;
                                    }
                                }
                            }
                            if ok && matches!(ctrl, ClientControlMessage::RemoteResize { .. }) {
                                resized.store(true, std::sync::atomic::Ordering::Release);
                            }
                            if matches!(ctrl, ClientControlMessage::InputTakeover) {
                                if can_control {
                                    let answer =
                                        crate::remote::server::input_writes::input_takeover_message(
                                            &input_device,
                                            &session_id_clone,
                                        );
                                    if input_answer_tx.send(answer).await.is_err() {
                                        break;
                                    }
                                }
                                continue;
                            }
                            if !matches!(
                                ctrl,
                                ClientControlMessage::Scroll { .. }
                                    | ClientControlMessage::Ping
                                    | ClientControlMessage::AcknowledgeAgentOutcome
                            ) {
                                continue;
                            }
                        }
                        if input_ack
                            && can_control
                            && matches!(ctrl, ClientControlMessage::RemoteWrite { .. })
                        {
                            if let Some(answer) = local_remote_write(
                                &read_state,
                                &session_id_clone,
                                &ctrl,
                                &input_device,
                            )
                            .await
                            {
                                if input_answer_tx.send(answer).await.is_err() {
                                    break;
                                }
                            }
                            continue;
                        }
                        let ctrl = local_remote_resize(ctrl, input_ack);
                        match ctrl {
                            ClientControlMessage::AcknowledgeAgentOutcome => {
                                if !can_control {
                                    continue;
                                }
                                let read = agent_control_service::acknowledge_read(
                                    &read_state,
                                    &session_id_clone,
                                );
                                read_state.acknowledge_push(&session_id_clone).await;
                                if let Err(error) = session_backend
                                    .acknowledge_agent_outcome(&session_id_clone)
                                    .await
                                    .or_else(|error| match error {
                                        crate::remote::backend::OutcomeAckError::NoMirror
                                            if read =>
                                        {
                                            Ok(())
                                        }
                                        other => Err(other),
                                    })
                                {
                                    tracing::warn!(session_id = session_id_clone, %error, "outcome acknowledgement failed");
                                }
                            }
                            ClientControlMessage::RemoteWrite { .. }
                            | ClientControlMessage::RemoteResize { .. } => {}
                            ClientControlMessage::Resize { cols, rows } => {
                                if !can_control {
                                    continue;
                                }
                                if let Some((cols, rows)) = validated_grid_geometry(cols, rows) {
                                    if session_backend
                                        .resize(&session_id_clone, cols, rows)
                                        .await
                                        .is_ok()
                                    {
                                        resized.store(true, std::sync::atomic::Ordering::Release);
                                    }
                                }
                            }
                            ClientControlMessage::Signal { signal } => {
                                if can_control && signal == "interrupt" {
                                    // An interrupt is typing: the fence refuses a non-holder's
                                    // Ctrl-C so it never reaches the program (todo 12).
                                    use crate::remote::input_fence::{
                                        input_fence, InputFenceVerdict, InputKind,
                                    };
                                    let admitted = matches!(
                                        input_fence().lock().admit_and_note(
                                            &session_id_clone,
                                            &input_device,
                                            InputKind::Typing
                                        ),
                                        InputFenceVerdict::Admitted { .. }
                                    );
                                    if admitted {
                                        let _ = session_backend
                                            .signal(&session_id_clone, TerminalSignal::Interrupt)
                                            .await;
                                    }
                                }
                            }
                            ClientControlMessage::Ping => {}
                            ClientControlMessage::InputTakeover => {
                                if can_control {
                                    let answer =
                                        crate::remote::server::input_writes::input_takeover_message(
                                            &input_device,
                                            &session_id_clone,
                                        );
                                    if input_answer_tx.send(answer).await.is_err() {
                                        break;
                                    }
                                }
                            }
                            // Raw-byte viewers hold their own history: these are grid-only.
                            ClientControlMessage::Scroll { .. }
                            | ClientControlMessage::Search { .. }
                            | ClientControlMessage::SearchJump { .. } => {}
                        }
                    } else if let Some(envelope) = parse_input_delivery_envelope(&text) {
                        let is_outage = recv_recovery_state.read().as_ref().is_some_and(|status| {
                            matches!(
                                status.state,
                                crate::terminal::remote::RemoteConnectionState::Reconnecting
                                    | crate::terminal::remote::RemoteConnectionState::Disconnected
                                    | crate::terminal::remote::RemoteConnectionState::Expired
                            )
                        });
                        if can_control && !is_outage {
                            let ack = write_simple_input_envelope(
                                &session_backend,
                                &session_id_clone,
                                &envelope,
                                &input_device,
                                can_control,
                                is_ssh,
                                is_outage,
                                || {
                                    let bytes = envelope.data.as_bytes();
                                    note_remote_input(&read_state, bytes);
                                    agent_control_service::note_raw_write(
                                        &input_marks,
                                        &session_id_clone,
                                        bytes,
                                    );
                                    if !is_ssh {
                                        agent_control_service::note_human_keystrokes_bytes(
                                            &session_id_clone,
                                            bytes,
                                        );
                                    }
                                },
                            )
                            .await;
                            if !is_ssh && ack.is_ok() {
                                reference_chat_runtime().input.note_raw_input(
                                    &session_id_clone,
                                    reference_input::SystemReferenceClock.now_ms(),
                                );
                            }
                            if let Some(answer) = ack.map_or_else(|refusal| refusal, Some) {
                                if input_answer_tx.send(answer).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
    });

    // Per-device focus watcher (todo 11): this socket watches only its own device's
    // selection, never the desktop's. A desktop focus change or a sibling device's
    // move never closes it; it closes only when this device selects a different
    // session. The watcher never parks on `pending()`, so a socket bound before the
    // device has selected still closes on the first later selection (rust-remote.md
    // leak class).
    let device_selection_rx = state.device_selection_watch_rx(&device.id);
    let target_session_id = session_id.clone();
    let mut focus_watcher = std::pin::pin!(async move {
        watch_device_session_focus(device_selection_rx, &target_session_id, || ()).await;
    });

    tokio::select! {
        _ = &mut focus_watcher => {},
        _ = &mut send_task => {},
        _ = &mut recv_task => {},
    };
    // Socket closed (disconnect, focus move, revocation): release this device's input right so
    // a held session does not stay fenced after the phone is gone (todo 12).
    crate::remote::input_fence::input_fence()
        .lock()
        .release(&session_id, &release_device);
}

/// The input incarnation of an SSH session at `generation`. The remote PTY's own incarnation is
/// not visible here; the recovery generation is what fences its input, so it stands in.
pub fn ssh_input_incarnation(generation: u64) -> String {
    format!("ssh:{generation}")
}

pub async fn next_recovery(stream: &mut Option<RecoveryStream>) -> Option<RemoteRecoveryStatus> {
    match stream {
        Some(stream) => stream.next().await,
        None => std::future::pending().await,
    }
}

/// Records a paired device's keyboard input on the awake lease. A terminal report (a focus, cursor
/// or colour answer) is the client's terminal replying to the pane, not the user typing, so it does
/// not count.
pub fn note_remote_input(state: &RemoteGatewayState, bytes: &[u8]) {
    if !crate::daemon::session_service::is_terminal_report(bytes) {
        state.activity_lease.touch();
    }
}

/// SSH input always carries the generation chosen by the client, never one sampled
/// by the gateway after buffering or recovery. The runtime performs atomic admission.
pub async fn ssh_control(
    backend: &Arc<dyn RemoteSessionBackend>,
    id: &str,
    control: &ClientControlMessage,
    can_control: bool,
) -> bool {
    if !can_control {
        return false;
    }
    match control {
        ClientControlMessage::RemoteWrite {
            generation, data, ..
        } => {
            if let Ok(generation) = generation.parse::<u64>() {
                return backend
                    .write_generation(id, generation, data.as_bytes())
                    .await
                    .is_ok();
            }
            false
        }
        ClientControlMessage::RemoteResize {
            generation,
            cols,
            rows,
        } => {
            if let (Ok(generation), Some((cols, rows))) = (
                generation.parse::<u64>(),
                validated_grid_geometry(*cols, *rows),
            ) {
                return backend
                    .resize_generation(id, generation, cols, rows)
                    .await
                    .is_ok();
            }
            false
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::backend::RemoteSessionDetails;
    use crate::remote::input_fence::InputDevice;
    use futures_util::future::BoxFuture;

    #[derive(Default)]
    struct StubSessionBackend {
        local_writes: parking_lot::Mutex<Vec<(String, Vec<u8>)>>,
        ssh_writes: parking_lot::Mutex<Vec<(String, u64, Vec<u8>)>>,
        fail_writes: std::sync::atomic::AtomicBool,
    }

    impl RemoteSessionBackend for StubSessionBackend {
        fn list_sessions(&self) -> BoxFuture<'_, Vec<String>> {
            Box::pin(async { vec!["sess-1".into()] })
        }

        fn describe_session<'a>(
            &'a self,
            session_id: &'a str,
        ) -> BoxFuture<'a, Result<RemoteSessionDetails, String>> {
            let id = session_id.to_owned();
            Box::pin(async move {
                Ok(RemoteSessionDetails {
                    session_id: id,
                    running: true,
                    ..Default::default()
                })
            })
        }

        fn attach_with_sequence<'a>(
            &'a self,
            _session_id: &'a str,
            _after_sequence: Option<u64>,
        ) -> BoxFuture<'a, Result<SessionAttachment, String>> {
            Box::pin(async { Err("unused in unit test".into()) })
        }

        fn write_input<'a>(
            &'a self,
            session_id: &'a str,
            data: &'a [u8],
        ) -> BoxFuture<'a, Result<(), String>> {
            let fail = self.fail_writes.load(std::sync::atomic::Ordering::Acquire);
            if !fail {
                self.local_writes
                    .lock()
                    .push((session_id.to_owned(), data.to_vec()));
            }
            Box::pin(async move {
                if fail {
                    Err("pty closed".into())
                } else {
                    Ok(())
                }
            })
        }

        fn write_generation<'a>(
            &'a self,
            session_id: &'a str,
            generation: u64,
            data: &'a [u8],
        ) -> BoxFuture<'a, Result<(), String>> {
            let fail = self.fail_writes.load(std::sync::atomic::Ordering::Acquire);
            if !fail {
                self.ssh_writes
                    .lock()
                    .push((session_id.to_owned(), generation, data.to_vec()));
            }
            Box::pin(async move {
                if fail {
                    Err("ssh disconnected".into())
                } else {
                    Ok(())
                }
            })
        }

        fn resize<'a>(
            &'a self,
            _session_id: &'a str,
            _cols: u16,
            _rows: u16,
        ) -> BoxFuture<'a, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }

        fn signal<'a>(
            &'a self,
            _session_id: &'a str,
            _signal: TerminalSignal,
        ) -> BoxFuture<'a, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
    }

    #[test]
    fn parse_input_delivery_envelope_ignores_unknown_fields_and_rejects_zero_seq() {
        let parsed = parse_input_delivery_envelope(
            r#"{"type":"input","data":"\r","inputSeq":7,"futureFlag":true,"clientVersion":"2.0"}"#,
        )
        .expect("valid additive envelope");
        assert_eq!(parsed.kind, "input");
        assert_eq!(parsed.data, "\r");
        assert_eq!(parsed.input_seq, 7);
        assert_eq!(parsed.generation, None);

        let ssh = parse_input_delivery_envelope(
            r#"{"type":"input","data":"ls\r","inputSeq":8,"generation":"42"}"#,
        )
        .expect("valid ssh additive envelope");
        assert_eq!(ssh.generation.as_deref(), Some("42"));

        assert!(
            parse_input_delivery_envelope(r#"{"type":"input","data":"\r","inputSeq":0}"#).is_none()
        );
        assert!(
            parse_input_delivery_envelope(r#"{"type":"ping","data":"","inputSeq":1}"#).is_none()
        );
        assert!(parse_input_delivery_envelope(r#"{"type":"input","data":"\r"}"#).is_none());
    }

    #[test]
    fn simple_input_ack_message_encodes_monotonic_camel_case_envelope() {
        let Message::Text(text) = simple_input_ack_message(19) else {
            panic!("expected text frame");
        };
        let decoded: serde_json::Value = serde_json::from_str(&text).expect("valid json");
        assert_eq!(
            decoded,
            serde_json::json!({
                "type": "inputAck",
                "inputSeq": 19,
            })
        );
    }

    #[tokio::test]
    async fn write_simple_input_envelope_acks_monotonic_local_writes_and_suppresses_failures() {
        let stub = Arc::new(StubSessionBackend::default());
        let backend: Arc<dyn RemoteSessionBackend> = stub.clone();
        let device = InputDevice::PairedDevice("simple-input".into());

        for (seq, payload) in [(1u64, "echo ok"), (2u64, "\r")] {
            let env = InputDeliveryEnvelope {
                kind: "input".into(),
                data: payload.into(),
                input_seq: seq,
                generation: None,
            };
            let msg = write_simple_input_envelope(
                &backend,
                "sess-1",
                &env,
                &device,
                true,
                false,
                false,
                || (),
            )
            .await
            .expect("ack returned on successful write");
            let Message::Text(text) = msg else {
                panic!("expected text ack");
            };
            let json: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert_eq!(
                json,
                serde_json::json!({"type": "inputAck", "inputSeq": seq})
            );
        }
        assert_eq!(
            *stub.local_writes.lock(),
            vec![
                ("sess-1".to_owned(), b"echo ok".to_vec()),
                ("sess-1".to_owned(), b"\r".to_vec()),
            ]
        );

        // View-only device must neither write nor ack.
        let view_only = InputDeliveryEnvelope {
            kind: "input".into(),
            data: "\r".into(),
            input_seq: 3,
            generation: None,
        };
        assert!(write_simple_input_envelope(
            &backend,
            "sess-1",
            &view_only,
            &device,
            false,
            false,
            false,
            || ()
        )
        .await
        .is_err());
        // Outage must neither write nor ack.
        assert!(write_simple_input_envelope(
            &backend,
            "sess-1",
            &view_only,
            &device,
            true,
            false,
            true,
            || ()
        )
        .await
        .is_err());
        assert_eq!(stub.local_writes.lock().len(), 2);

        // Failed PTY write must never emit a false ack.
        stub.fail_writes
            .store(true, std::sync::atomic::Ordering::Release);
        assert!(write_simple_input_envelope(
            &backend,
            "sess-1",
            &view_only,
            &device,
            true,
            false,
            false,
            || ()
        )
        .await
        .is_err());
    }

    #[tokio::test]
    async fn write_simple_input_envelope_enforces_ssh_generation_fencing() {
        let stub = Arc::new(StubSessionBackend::default());
        let backend: Arc<dyn RemoteSessionBackend> = stub.clone();
        let device = InputDevice::PairedDevice("simple-input".into());

        // Missing or invalid generation on SSH is rejected without writing or acking.
        let missing_gen = InputDeliveryEnvelope {
            kind: "input".into(),
            data: "\r".into(),
            input_seq: 1,
            generation: None,
        };
        assert!(write_simple_input_envelope(
            &backend,
            "ssh-1",
            &missing_gen,
            &device,
            true,
            true,
            false,
            || ()
        )
        .await
        .is_err());
        assert!(stub.ssh_writes.lock().is_empty());

        // Explicit numeric generation succeeds and returns matching inputAck.
        let valid_ssh = InputDeliveryEnvelope {
            kind: "input".into(),
            data: "\r".into(),
            input_seq: 2,
            generation: Some("9".into()),
        };
        let msg = write_simple_input_envelope(
            &backend,
            "ssh-1",
            &valid_ssh,
            &device,
            true,
            true,
            false,
            || (),
        )
        .await
        .expect("ssh ack");
        let Message::Text(text) = msg else {
            panic!("expected text ack");
        };
        let json: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(json, serde_json::json!({"type": "inputAck", "inputSeq": 2}));
        assert_eq!(
            *stub.ssh_writes.lock(),
            vec![("ssh-1".to_owned(), 9, b"\r".to_vec())]
        );
    }

    #[tokio::test]
    async fn write_simple_input_envelope_refuses_a_device_that_does_not_hold_input() {
        let stub = Arc::new(StubSessionBackend::default());
        let backend: Arc<dyn RemoteSessionBackend> = stub.clone();
        let holder = InputDevice::PairedDevice("simple-holder".into());
        let other = InputDevice::PairedDevice("simple-other".into());
        let env = InputDeliveryEnvelope {
            kind: "input".into(),
            data: "ls\r".into(),
            input_seq: 1,
            generation: None,
        };
        let session = "sess-simple-fence";
        let write = |device, admitted| {
            write_simple_input_envelope(
                &backend, session, &env, device, true, false, false, admitted,
            )
        };

        write(&holder, || ())
            .await
            .expect("the first writer holds input");
        let mut noted = false;
        let refusal = write_simple_input_envelope(
            &backend,
            session,
            &env,
            &other,
            true,
            false,
            false,
            || noted = true,
        )
        .await
        .expect_err("a non-holder is refused");
        let Some(Message::Text(text)) = refusal else {
            panic!("expected an inputHeld frame, got {refusal:?}");
        };
        let frame: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            frame["type"],
            crate::remote::input_fence::INPUT_HELD_MESSAGE
        );
        assert!(!noted);
        write(&holder, || ()).await.expect("the holder still types");
        assert_eq!(stub.local_writes.lock().len(), 2);
    }

    use super::grant_refusal_response;
    use crate::remote::device_grants::{
        GrantRefusal, SESSION_NOT_GRANTED_TO_DEVICE, SESSION_OUT_OF_DEVICE_SCOPE,
    };
    use axum::http::StatusCode;

    /// Todo 10: the two 403 cases the terminal socket can return are typed
    /// DISTINCTLY on the wire, and each maps to the right client action —
    /// approve when the device was never granted, re-select when the session
    /// is outside the granted scope. Both used to be the same undifferentiated
    /// 403 "Forbidden: session is not the active desktop session".
    #[test]
    fn grant_refusals_are_distinct_typed_codes_with_the_right_client_action() {
        // Case 1: device never granted -> approve.
        let (not_granted_status, not_granted_body) = grant_refusal_response(GrantRefusal::NoGrant);
        assert_eq!(not_granted_status, StatusCode::FORBIDDEN);
        assert!(not_granted_body.starts_with(SESSION_NOT_GRANTED_TO_DEVICE));
        assert!(not_granted_body.ends_with("action=approve"));

        // Case 2: session outside the granted scope -> re-select.
        let (out_of_scope_status, out_of_scope_body) =
            grant_refusal_response(GrantRefusal::SessionNotGranted);
        assert_eq!(out_of_scope_status, StatusCode::FORBIDDEN);
        assert!(out_of_scope_body.starts_with(SESSION_OUT_OF_DEVICE_SCOPE));
        assert!(out_of_scope_body.ends_with("action=reselect"));

        // The two cases are distinct on `code`, so the client tells them apart.
        assert_ne!(not_granted_body, out_of_scope_body);

        // A workspace outside the grant is a re-select scope refusal too.
        let (_, wrong_workspace_body) = grant_refusal_response(GrantRefusal::WorkspaceNotGranted);
        assert!(wrong_workspace_body.starts_with(SESSION_OUT_OF_DEVICE_SCOPE));
        assert!(wrong_workspace_body.ends_with("action=reselect"));

        // Neither refusal is the old undifferentiated string.
        assert!(!not_granted_body.contains("not the active desktop session"));
        assert!(!out_of_scope_body.contains("not the active desktop session"));
    }
}
