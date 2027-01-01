//! The machine terminal WebSocket.

use super::*;

fn replaced_attach_response(replacement: String) -> Response {
    const CODE: &str = "SESSION_NOT_FOUND";
    (
        StatusCode::NOT_FOUND,
        Json(serde_json::json!({
            "code": CODE, "message": CODE,
            "details": { "replacementSessionId": replacement }
        })),
    )
        .into_response()
}

/// Only an opted-in client receives JSON; older terminal clients read the code on line one.
pub fn machine_occupancy_response(
    holder: Option<&str>,
    taken_generation: Option<u64>,
    json: bool,
) -> Response {
    const CODE: &str = "CONTROL_CONFLICT";
    let name = holder
        .map(sanitize_holder_display_name)
        .filter(|name| !name.trim().is_empty());
    if json {
        let mut details = serde_json::json!({ "takeover": true });
        if let Some(holder) = name {
            details["holder"] = holder.into();
        }
        if let Some(generation) = taken_generation {
            details["takenGeneration"] = generation.into();
        }
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "code": CODE, "message": CODE, "details": details
            })),
        )
            .into_response();
    }
    let body = name.map_or_else(|| CODE.to_owned(), |name| format!("{CODE}\n{name}"));
    (StatusCode::CONFLICT, body).into_response()
}

/// A device picks its own name at pairing time, so it is untrusted display text: drop control
/// characters (which would inject escape sequences and extra body lines) and the invisible
/// bidi/zero-width ones that could reorder the sentence around it. Joiners and variation
/// selectors stay, so an emoji holder name still renders as the person wrote it.
pub fn sanitize_holder_display_name(raw: &str) -> String {
    raw.chars()
        .filter(|ch| {
            !ch.is_control()
                && !matches!(
                    u32::from(*ch),
                    0x061C | 0x200B..=0x200C | 0x200E..=0x200F | 0x202A..=0x202E
                        | 0x2060..=0x206F | 0xFEFF
                )
        })
        .collect()
}

pub fn machine_paired_outcome(
    id: &str,
    outcome: crate::terminal::paired_runtime::PairedRecoveryOutcome,
) -> axum::extract::ws::Message {
    terminal_outcome_message(
        id,
        crate::remote::backend::RemotePairedRecoveryOutcome {
            backend_session_id: outcome.backend_session_id,
            daemon_epoch: outcome.daemon_epoch,
            incarnation: outcome.incarnation,
            generation: outcome.generation,
            state: outcome.state,
            blocked_reason: outcome.blocked_reason,
            exit_code: outcome.exit_code,
        },
    )
}

pub fn machine_frame_mutates_input(message: &axum::extract::ws::Message) -> bool {
    use crate::remote::protocol::MachineTerminalControl;
    match message {
        axum::extract::ws::Message::Binary(_) => true,
        axum::extract::ws::Message::Text(text) => matches!(
            serde_json::from_str::<MachineTerminalControl>(text),
            Ok(MachineTerminalControl::Resize { .. }
                | MachineTerminalControl::Signal { .. }
                | MachineTerminalControl::InputTakeover { .. })
        ),
        _ => false,
    }
}

pub fn machine_socket_error(code: &str) -> (StatusCode, String) {
    let status = match code {
        "UNAUTHORIZED" => StatusCode::UNAUTHORIZED,
        "MACHINE_ACCESS_REQUIRED" => StatusCode::FORBIDDEN,
        "SESSION_NOT_FOUND" => StatusCode::NOT_FOUND,
        "CONTROL_CONFLICT"
        | "STALE_EPOCH"
        | "STALE_GENERATION"
        | "SESSION_EXPIRED"
        | "SESSION_OWNERSHIP_CHANGED" => StatusCode::CONFLICT,
        "MACHINE_SERVICE_UNAVAILABLE" | "HOST_UNAVAILABLE" => StatusCode::SERVICE_UNAVAILABLE,
        "MACHINE_OWNER_UNSUPPORTED" => StatusCode::UNPROCESSABLE_ENTITY,
        "TIMEOUT" => StatusCode::GATEWAY_TIMEOUT,
        _ => StatusCode::BAD_REQUEST,
    };
    (status, code.into())
}

/// Queues one control frame for the socket's writer.
fn queue_control(controls: &mpsc::Sender<Message>, message: Message) -> Result<(), String> {
    let control = machine_control(message).map_err(|_| "CONTROL_OVERFLOW".to_owned())?;
    controls
        .try_send(control)
        .map_err(|_| "CONTROL_OVERFLOW".to_owned())
}

#[allow(clippy::too_many_arguments)]
pub async fn machine_terminal_upgrade(
    ws: WebSocketUpgrade,
    id: String,
    query: AuthQuery,
    device: DeviceInfo,
    mut revoked: tokio::sync::watch::Receiver<bool>,
    state: Arc<RemoteGatewayState>,
    json_refusal: bool,
) -> Result<Response, (StatusCode, String)> {
    if device.permission != DevicePermission::Control {
        return Err(machine_socket_error("MACHINE_ACCESS_REQUIRED"));
    }
    // No host-scope stripping or query-driven geometry in machine socket.
    if id.contains("::") || query.cols.is_some() || query.rows.is_some() {
        return Err(machine_socket_error("INVALID_REQUEST"));
    }
    let render_grid = match query.render.as_deref() {
        None => false,
        Some("grid") => true,
        Some(_) => return Err(machine_socket_error("INVALID_REQUEST")),
    };
    let takeover = match query.takeover.as_deref() {
        None | Some("0") => false,
        Some("1") => true,
        Some(_) => return Err(machine_socket_error("INVALID_REQUEST")),
    };
    let epoch = query
        .daemon_epoch
        .ok_or_else(|| machine_socket_error("STALE_EPOCH"))?;
    let services = state
        .machine_services
        .as_ref()
        .ok_or_else(|| machine_socket_error("MACHINE_SERVICE_UNAVAILABLE"))?;
    let identity = load_gateway_identity(state.clone())
        .await
        .map_err(|_| machine_socket_error("MACHINE_SERVICE_UNAVAILABLE"))?;
    let target = crate::remote::machine_protocol::RemoteTerminalTarget {
        machine_id: identity.machine_id,
        daemon_epoch: epoch,
        session_id: id,
    };
    let mut displaced_holder: Option<String> = None;
    let mut taken_generation: Option<u64> = None;
    let admission = async {
        let input_generation = services
            .sessions
            .machine_input_generation(&target.session_id);
        let (session, attachment) = services
            .sessions
            .admit_machine_terminal(&target, query.after_sequence.map(|s| s.0), render_grid)
            .await?;
        let (mut controllers, _geometry) = loop {
            let controllers = services.sessions.machine_controllers().lock().await;
            let Some(controller) = controllers.get(&target.session_id) else {
                break (controllers, None);
            };
            let fence = controller.geometry_fence.clone();
            match fence.clone().try_lock_owned() {
                Ok(guard) => break (controllers, Some(guard)),
                Err(_) => {
                    drop(controllers);
                    drop(fence.lock_owned().await);
                }
            }
        };
        // Output/status admission is independent of the input fence.
        if services
            .sessions
            .machine_input_generation(&target.session_id)
            != input_generation
        {
            return Err("STALE_GENERATION".into());
        }
        let lease = match crate::daemon::session_service::acquire_machine_controller_with(
            &mut controllers,
            &target.session_id,
            &device.id,
            takeover,
        ) {
            Ok(lease) => lease,
            Err(code) => {
                // Resolve the holder while the map is still locked, so the name in the
                // refusal matches the decision that produced it.
                displaced_holder = crate::daemon::session_service::machine_controller_holder(
                    &controllers,
                    &target.session_id,
                    &device.id,
                    takeover,
                );
                taken_generation = controllers
                    .get(&target.session_id)
                    .map(|controller| controller.taken_generation.unwrap_or(0));
                return Err(code);
            }
        };
        Ok::<_, String>((session, attachment, lease, input_generation))
    };
    let admitted = while_device_authorized(
        &mut revoked,
        tokio::time::timeout(Duration::from_secs(45), admission),
    )
    .await
    .ok_or_else(|| machine_socket_error("UNAUTHORIZED"))?
    .map_err(|_| machine_socket_error("TIMEOUT"))?;
    let (session, attachment, lease, input_generation) = match admitted {
        Ok(admission) => admission,
        Err(code) if code == "CONTROL_CONFLICT" => {
            let holder = displaced_holder.as_deref().map(|id| {
                state
                    .auth_manager
                    .live_device(id)
                    .map(|device| device.name)
                    .unwrap_or_else(|| "another device".to_string())
            });
            return Ok(machine_occupancy_response(
                holder.as_deref(),
                taken_generation,
                json_refusal,
            ));
        }
        Err(code) => {
            // Like the occupancy refusal, only an opted-in client is sent JSON.
            if json_refusal && code == "SESSION_NOT_FOUND" {
                if let Some(replacement) = services.sessions.replaced_session(&target.session_id) {
                    return Ok(replaced_attach_response(replacement));
                }
            }
            return Err(machine_socket_error(&code));
        }
    };
    let response = ws
        .max_message_size(64 * 1024)
        .max_frame_size(64 * 1024)
        .max_write_buffer_size(1024 * 1024)
        .write_buffer_size(0)
        .on_upgrade(move |socket| async move {
            let _awake = state.activity_lease.attach();
            let session_id = session.target.session_id.clone();
            let device_id = device.id.clone();
            let generation = lease.generation;
            // The restore debt belongs to the session's geometry and is carried across
            // a takeover, so the flag is the controller's rather than this socket's. A
            // per-socket flag lost the debt whenever a resizing holder was displaced: it
            // failed the current-generation check at its own teardown and never restored,
            // while its successor - which never resized - had nothing to restore.
            let resized = lease.resized.clone();
            let work = handle_machine_terminal_socket(
                socket,
                session,
                attachment,
                GatewaySocketContext {
                    device,
                    state: Arc::clone(&state),
                },
                MachineSocketScope {
                    generation,
                    input_generation,
                    fenced: lease.cancelled.clone(),
                    resized: Arc::clone(&resized),
                    render_grid,
                },
            );
            tokio::select! {
                biased;
                _ = revoked.wait_for(|v| *v) => {},
                _ = work => {},
            }
            // No task is detached, no input survives this scope, and failed
            // upgrades also drop the captured lease without closing the PTY.
            drop(lease);
            if let Some(services) = state.machine_services.as_ref() {
                let sessions = &services.sessions;
                let controllers = sessions.machine_controllers().lock().await;
                if sessions.release_remote_size(&session_id, &device_id, generation) {
                    // The device moved to a newer socket while its size applied: that socket
                    // drives now, so desktop typing still takes the size back from it.
                    let successor = controllers.get(&session_id).filter(|current| {
                        current.generation != generation
                            && current.device == device_id
                            && current.disconnected.lock().is_none()
                    });
                    if let Some(successor) = successor {
                        let _ = sessions.claim_remote_size(
                            &session_id,
                            &device_id,
                            successor.generation,
                        );
                    }
                }
                let replaced = controllers.get(&session_id).is_some_and(|current| {
                    current.generation != generation
                        && current.device == device_id
                        && current.disconnected.lock().is_none()
                });
                if !replaced {
                    crate::remote::input_fence::input_fence().lock().release(
                        &session_id,
                        &crate::remote::input_fence::InputDevice::PairedHost(device_id.clone()),
                    );
                }
            }
            #[cfg(any(test, feature = "test-support"))]
            let teardown_finished = machine_teardown_probe::before(&session_id).await;
            if resized.load(std::sync::atomic::Ordering::Acquire) {
                if let Some(services) = state.machine_services.as_ref() {
                    let restore = async {
                        let fence = services
                            .sessions
                            .machine_controllers()
                            .lock()
                            .await
                            .get(&session_id)
                            .map(|controller| controller.geometry_fence.clone());
                        let Some(fence) = fence else {
                            return Ok::<_, String>(());
                        };
                        let _geometry = fence.lock_owned().await;
                        let controllers = services.sessions.machine_controllers().lock().await;
                        let current = controllers
                            .get(&session_id)
                            .is_some_and(|controller| controller.generation == generation);
                        drop(controllers);
                        if current {
                            #[cfg(any(test, feature = "test-support"))]
                            let restore_finished =
                                machine_teardown_probe::before(&format!("restore:{session_id}"))
                                    .await;
                            let operation = async {
                                if crate::terminal::paired_runtime::Runtime::owns(&session_id) {
                                    let baseline = services
                                        .sessions
                                        .desktop_geometry(&session_id)
                                        .or_else(|| {
                                            state
                                                .terminal_service
                                                .output_hub()
                                                .initial_size(&session_id)
                                        });
                                    if let Some((cols, rows)) = baseline {
                                        // Desktop restoration owns geometry under this fence; unlike
                                        // phone input, it must survive a paired transport reconnect.
                                        match state
                                            .terminal_service
                                            .paired()
                                            .resize(&session_id, 0, cols, rows)
                                            .map_err(|error| error.to_string())?
                                            .await
                                        {
                                            Ok(()) => {}
                                            Err(error) if error.message == "PAIRED_NOT_SENT" => {}
                                            Err(error) => return Err(error.to_string()),
                                        }
                                    }
                                } else if services.sessions.owns_machine_session(&session_id) {
                                    // A machine pane this desktop never sized has no recorded
                                    // baseline; the hub spawn geometry is then the size the pane
                                    // opens at, exactly as the paired branch above and
                                    // projection_geometry resolve it. Without the fallback the
                                    // restore was skipped and the phone-sized PTY stayed behind.
                                    let baseline = services
                                        .sessions
                                        .desktop_geometry(&session_id)
                                        .or_else(|| {
                                            state
                                                .terminal_service
                                                .output_hub()
                                                .initial_size(&session_id)
                                        });
                                    if let Some((cols, rows)) = baseline {
                                        let current_input =
                                            services.sessions.machine_input_generation(&session_id);
                                        services
                                            .sessions
                                            .resize_machine_input(
                                                &session_id,
                                                current_input,
                                                cols,
                                                rows,
                                            )
                                            .await?;
                                    }
                                } else {
                                    state
                                        .session_backend
                                        .restore_desktop_geometry(&session_id)
                                        .await?;
                                }
                                Ok::<_, String>(())
                            };
                            match tokio::time::timeout(Duration::from_secs(3), operation).await {
                                Ok(result) => {
                                    result?;
                                    // The debt is settled under the same fence and only for the
                                    // current generation, so a displaced socket that also owed a
                                    // restore cannot clear it for the holder that inherited it.
                                    resized.swap(false, std::sync::atomic::Ordering::AcqRel);
                                }
                                Err(_) => return Err("machine geometry restore timed out".into()),
                            }
                            #[cfg(any(test, feature = "test-support"))]
                            if let Some(finished) = restore_finished {
                                let _ = finished.send(());
                            }
                        }
                        Ok::<_, String>(())
                    };
                    match restore.await {
                        Ok(()) => {}
                        Err(error) => {
                            tracing::warn!(%session_id, %error, "machine geometry restore failed")
                        }
                    }
                }
            }
            #[cfg(any(test, feature = "test-support"))]
            if let Some(finished) = teardown_finished {
                let _ = finished.send(());
            }
        });
    Ok(([(header::CACHE_CONTROL, "no-store")], response).into_response())
}

pub fn machine_control_message(value: serde_json::Value) -> Message {
    Message::Text(value.to_string().into())
}

pub async fn send_machine_agent_state<S>(
    sender: &mut S,
    state: &crate::daemon::agent_state::AgentState,
    launch_argv: bool,
    target: &crate::remote::machine_protocol::RemoteTerminalTarget,
    termination: &mut tokio::sync::watch::Receiver<
        Option<crate::terminal::output_hub::machine_output::MachineOutputError>,
    >,
) -> Result<(), ()>
where
    S: futures_util::Sink<Message> + Unpin,
{
    let msg = crate::remote::machine_agent_state::MachineAgentStateMessage::new(
        target.clone(),
        state.state.clone(),
        state.agent.clone(),
        state.provider_session.clone(),
        state.detail.clone(),
    )
    .with_report_marks(state, launch_argv);
    let json_str = serde_json::to_string(&msg).map_err(|_| ())?;
    // Guard against oversized metadata without dropping the PTY terminal connection:
    // If the full message (e.g. carrying an unusually long detail question or path)
    // exceeds the 1024-byte control slot, fallback to sending the essential provider identity
    // and activity state with explicit metadata_truncated flag, omitting detail and long transcriptPath.
    let text_message = match machine_control(Message::Text(json_str.clone().into())) {
        Ok(control) => control,
        Err(()) => {
            let bounded_provider = state.provider_session.as_ref().map(|ps| {
                crate::daemon::protocol::AgentProviderSession {
                    launcher: ps.launcher,
                    key: ps.key,
                    id: ps.id.clone(),
                    transcript_path: None, // Exclude oversized transcript paths; root badge requires key+id
                }
            });
            let compact_msg =
                crate::remote::machine_agent_state::MachineAgentStateMessage::truncated(
                    target.clone(),
                    state.state.clone(),
                    state.agent.clone(),
                    bounded_provider,
                )
                .with_report_marks(state, launch_argv);
            let compact_json = serde_json::to_string(&compact_msg).map_err(|_| ())?;
            match machine_control(Message::Text(compact_json.into())) {
                Ok(control) => {
                    tracing::warn!(
                        session_id = %target.session_id,
                        "AgentState metadata exceeded 1024B control slot; sent explicit truncated identity (metadataTruncated: true)"
                    );
                    control
                }
                Err(()) => return Ok(()), // Non-fatal to PTY stream: skip frame rather than dropping terminal
            }
        }
    };
    machine_send(sender, text_message, termination).await
}

pub struct GatewaySocketContext {
    pub device: DeviceInfo,
    pub state: Arc<RemoteGatewayState>,
}

/// The admitted machine socket's identity and options: the generations it speaks for, the fence
/// that revokes it, the shared restore-debt flag and whether the grid is mirrored. Grouped so the
/// handler's signature stays readable; every field crosses the admission boundary together.
pub struct MachineSocketScope {
    pub generation: u64,
    pub input_generation: u64,
    pub fenced: tokio::sync::watch::Receiver<bool>,
    pub resized: Arc<std::sync::atomic::AtomicBool>,
    pub render_grid: bool,
}

pub async fn handle_machine_terminal_socket(
    socket: WebSocket,
    session: crate::remote::machine_protocol::Session,
    attachment: crate::terminal::output_hub::machine_output::MachineAttachment,
    context: GatewaySocketContext,
    scope: MachineSocketScope,
) {
    let MachineSocketScope {
        generation,
        input_generation,
        mut fenced,
        resized,
        render_grid,
    } = scope;
    let GatewaySocketContext { device, state } = context;
    use crate::remote::protocol::MachineTerminalControl;
    use crate::remote::terminal_wire::{encode_frame, Metadata, ReplayGap};
    use crate::scoped_contracts::Epoch;
    let services = state.machine_services.as_ref().expect("admitted services");
    let target = &session.target;
    let mut input_recovery = services
        .sessions
        .subscribe_machine_input_recovery(&target.session_id);
    let mut ssh_recovery = state
        .terminal_service
        .remote()
        .subscribe(&target.session_id)
        .ok();
    let stale_input = std::sync::atomic::AtomicBool::new(false);
    // An SSH-backed session has no local `PtySession`: its terminal lives in the remote
    // runtime. Admission and output replay are already session-agnostic, so requiring a
    // local PTY here silently dropped every remote session from the machine wire. Input,
    // resize and exit status go through the backend instead, which knows the owner.
    if services.sessions.machine_pty(&target.session_id).is_none()
        && !services.sessions.owns_machine_session(&target.session_id)
        && input_recovery.is_none()
    {
        return;
    }

    // Subscribe to authoritative agent state updates BEFORE emitting the Attached boundary
    // so no racing agent state update or initial conversation identity is lost.
    let mut agent_subscription = services.sessions.subscribe_agent_states(&target.session_id);

    let (mut sender, mut receiver) = socket.split();
    let crate::terminal::output_hub::machine_output::MachineAttachment {
        snapshot: charged_snapshot,
        receiver: mut output,
        history_ranges,
        mut deferred,
    } = attachment;
    let deferred_offered = deferred.is_some();
    let mut termination = output.termination();
    let snapshot = &charged_snapshot.value;
    let gap = snapshot
        .gap
        .as_ref()
        .map(|g| crate::remote::machine_protocol::ReplayGap {
            requested_after_sequence: Epoch(g.requested_after_sequence),
            available_from_sequence: Epoch(g.available_from_sequence),
        });
    let boundary = crate::remote::machine_protocol::Attached::Attached {
        target: target.clone(),
        generation: Epoch(generation),
        cols: session.cols,
        rows: session.rows,
        start_sequence: Epoch(snapshot.history_start_sequence.unwrap_or(0)),
        end_sequence: Epoch(snapshot.history_end_sequence.unwrap_or(0)),
        replay_gap: gap,
        host_answers_vt_queries: state
            .terminal_service
            .output_hub()
            .daemon_query_replies_enabled(&target.session_id),
        deferred_history: deferred_offered,
        reattach_resize: true,
    };
    let Ok(boundary) = serde_json::to_string(&boundary) else {
        return;
    };
    let Ok(boundary) = machine_control(Message::Text(boundary.into())) else {
        return;
    };
    let retained_output = input_recovery.is_some()
        && *termination.borrow()
            != Some(crate::terminal::output_hub::machine_output::MachineOutputError::Overflow);
    let boundary_sent = if retained_output {
        matches!(
            tokio::time::timeout(Duration::from_secs(3), sender.send(boundary)).await,
            Ok(Ok(()))
        )
    } else {
        machine_send(&mut sender, boundary, &mut termination)
            .await
            .is_ok()
    };
    if !boundary_sent {
        return;
    }

    // Recovery is control-plane evidence, not output. Deliver the initial tuple
    // before starting futures that can finish on an already-ended output stream.
    if let Some(recovery) = input_recovery.as_ref() {
        let outcome = recovery.borrow().clone();
        let message = machine_paired_outcome(&target.session_id, outcome);
        if !matches!(
            tokio::time::timeout(Duration::from_secs(3), sender.send(message)).await,
            Ok(Ok(()))
        ) {
            return;
        }
    }

    // Send initial authoritative agent state snapshot immediately after the boundary
    if let Some(initial_state) = agent_subscription.snapshot.as_ref() {
        if initial_state.session_id == target.session_id
            && services
                .sessions
                .validate_machine_target(target)
                .await
                .is_ok()
            && send_machine_agent_state(
                &mut sender,
                initial_state,
                agent_subscription.snapshot_launch_argv,
                target,
                &mut termination,
            )
            .await
            .is_err()
        {
            return;
        }
    }
    let grid_notify = Arc::new(tokio::sync::Notify::new());
    // Set by the reader when the client asks for the deferred history.
    let backfill_requested = tokio::sync::Notify::new();
    let mirror: Option<Arc<parking_lot::Mutex<SharedGridMirror>>> = if render_grid {
        if session.cols == 0
            || session.rows == 0
            || session.cols > REMOTE_GRID_MAX_COLS
            || session.rows > REMOTE_GRID_MAX_ROWS
        {
            return;
        }
        for range in &history_ranges {
            if let (Some(cols), Some(rows)) = (range.cols, range.rows) {
                if cols == 0
                    || rows == 0
                    || cols > REMOTE_GRID_MAX_COLS
                    || rows > REMOTE_GRID_MAX_ROWS
                {
                    return;
                }
            }
        }
        let (initial_frame, mirror_inst) = {
            let mut m = SharedGridMirror::new(
                Arc::clone(state.terminal_service.output_hub()),
                target.session_id.clone(),
                session.cols,
                session.rows,
            );
            let initial_frame = match m.full_frame() {
                Ok(frame) => frame,
                Err(_) => return,
            };
            (initial_frame, m)
        };
        let initial_text = match machine_grid_text(&initial_frame) {
            Ok(text) => text,
            Err(_) => return,
        };
        let _permit = output.try_charge(initial_text.len() + WS_HEADER_BYTES).ok();
        if machine_send(
            &mut sender,
            Message::Text(initial_text.into()),
            &mut termination,
        )
        .await
        .is_err()
        {
            return;
        }
        drop(_permit);
        Some(Arc::new(parking_lot::Mutex::new(mirror_inst)))
    } else {
        let replay = |snapshot: &AttachmentSnapshot, reset| {
            encode_frame(
                Metadata::Replay {
                    start: snapshot.history_start_sequence,
                    end: snapshot.history_end_sequence,
                    gap: snapshot.gap.as_ref().map(|g| ReplayGap {
                        requested_after_sequence: g.requested_after_sequence,
                        available_from_sequence: g.available_from_sequence,
                    }),
                },
                &snapshot.history,
                reset,
            )
        };
        if !snapshot.history.is_empty() || snapshot.gap.is_some() {
            let Ok(frame) = replay(snapshot, snapshot.gap.is_some()) else {
                return;
            };
            let Ok(frame) = machine_frame(frame, snapshot.history.len()) else {
                return;
            };
            if machine_send(&mut sender, frame, &mut termination)
                .await
                .is_err()
            {
                return;
            }
        }
        None
    };
    let mut viewer_outbox = crate::remote::viewer_outbox::ViewerOutbox::new();
    let mut history_gate = crate::remote::sync_gate::HistoryGate::new(generation);
    let mut last = snapshot.history_end_sequence;
    let _ = history_gate.on_snapshot_applied(crate::remote::sync_gate::SyncCursor::new(
        generation,
        last.unwrap_or(0),
        crate::remote::sync_gate::SequenceNumbering(0),
    ));
    drop(history_ranges);
    drop(charged_snapshot);

    // Eight queued controls plus one in flight and one being admitted each fit
    // a 1KiB slot, below the hub's permanent 16KiB control reservation.
    let (controls, mut control_rx) = mpsc::channel::<Message>(8);
    let send_mirror = mirror.clone();
    let send_grid_notify = Arc::clone(&grid_notify);
    // Search answers, charged against the output budget like any frame.
    let (search_tx, mut search_rx) = mpsc::channel::<String>(8);
    // Where the next deferred-history chunk starts; `None` until the client asks for it.
    let mut backfill_offset: Option<usize> = None;
    let send = async {
        // Output drained in one go; emptied before the next wait.
        let mut batch = Vec::new();
        loop {
            let next = tokio::select! {
                biased;
                control = control_rx.recv() => {
                    let Some(control) = control else { return; };
                    if machine_send(&mut sender, control, &mut termination).await.is_err() { return; }
                    continue;
                }
                _ = send_grid_notify.notified(), if send_mirror.is_some() => {
                    let Some(mirror) = &send_mirror else { continue; };
                    let frame = {
                        let mut m = mirror.lock();
                        match m.full_frame() {
                            Ok(frame) => frame,
                            Err(_) => return,
                        }
                    };
                    let text = match machine_grid_text(&frame) {
                        Ok(t) => t,
                        Err(_) => return,
                    };
                    let _permit = output.try_charge(text.len() + WS_HEADER_BYTES).ok();
                    if machine_send(&mut sender, Message::Text(text.into()), &mut termination).await.is_err() {
                        return;
                    }
                    drop(_permit);
                    continue;
                }
                // After the grid branch, so a jump's frame is sent before its `searchView`.
                Some(text) = search_rx.recv() => {
                    let _permit = match output.try_charge(text.len() + WS_HEADER_BYTES) {
                        Ok(p) => p,
                        Err(_) => return,
                    };
                    if machine_send(&mut sender, Message::Text(text.into()), &mut termination).await.is_err() {
                        return;
                    }
                    drop(_permit);
                    continue;
                }
                agent_update = agent_subscription.receiver.recv() => {
                    match agent_update {
                        Ok(update) if update.state.session_id == target.session_id => {
                            if services.sessions.validate_machine_target(target).await.is_err() {
                                return;
                            }
                            if send_machine_agent_state(&mut sender, &update.state, update.launch_argv, target, &mut termination).await.is_err() {
                                return;
                            }
                        }
                        Ok(_) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            if let Some(current) = agent_subscription.resynchronize(&target.session_id) {
                                if current.session_id == target.session_id
                                    && services.sessions.validate_machine_target(target).await.is_ok()
                                    && send_machine_agent_state(&mut sender, &current, agent_subscription.snapshot_launch_argv, target, &mut termination).await.is_err()
                                {
                                    return;
                                }
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                    }
                    continue;
                }
                next = output.recv() => next,
                _ = backfill_requested.notified(), if deferred.is_some() && backfill_offset.is_none() => {
                    backfill_offset = Some(0);
                    continue;
                }
                // Last in the biased order: older history goes out only while no live
                // output, control or screen is waiting, so it never delays what is current.
                _ = std::future::ready(()), if backfill_offset.is_some() => {
                    let (Some(history), Some(offset)) = (&deferred, backfill_offset) else {
                        continue;
                    };
                    let end = (offset + MACHINE_HISTORY_CHUNK_BYTES).min(history.history.len());
                    let chunk = &history.history[offset..end];
                    // Live output published since the last poll holds the budget; it goes first.
                    let Ok(_permit) = output.try_charge(
                        chunk.len()
                            + crate::terminal::output_hub::machine_output::MACHINE_FRAME_OVERHEAD,
                    ) else {
                        tokio::task::yield_now().await;
                        continue;
                    };
                    if services.sessions.validate_machine_target(target).await.is_err() {
                        return;
                    }
                    let last = end == history.history.len();
                    let Ok(frame) = encode_frame(
                        Metadata::History {
                            start: history.start_sequence,
                            end: history.end_sequence,
                            last,
                        },
                        chunk,
                        false,
                    ) else {
                        return;
                    };
                    if viewer_outbox
                        .try_send(
                            crate::remote::viewer_outbox::OutboxPool::BulkFrame,
                            bytes::Bytes::copy_from_slice(&frame),
                        )
                        .is_err()
                    {
                        return;
                    }
                    let Ok(frame) = machine_frame(frame, chunk.len()) else {
                        viewer_outbox.disconnect();
                        return;
                    };
                    let send_result = machine_send(&mut sender, frame, &mut termination).await;
                    let _ = viewer_outbox.pop_pool(crate::remote::viewer_outbox::OutboxPool::BulkFrame);
                    if send_result.is_err() {
                        return;
                    }
                    if last {
                        deferred = None;
                        backfill_offset = None;
                    } else {
                        backfill_offset = Some(end);
                    }
                    continue;
                }
            };
            if matches!(
                next,
                Err(crate::terminal::output_hub::machine_output::MachineOutputError::Overflow)
            ) {
                // The viewer fell more than the budget behind, as it does when images flood the
                // session. It keeps its socket and is brought up to date from the hub.
                // A grid viewer draws the shared mirror, so it needs no missed bytes.
                let cursor = if send_mirror.is_some() {
                    state
                        .terminal_service
                        .output_hub()
                        .session_next_sequence(&target.session_id)
                        .map(|next| next.saturating_sub(1))
                } else {
                    last
                };
                if let Some(Ok(attachment)) = services
                    .sessions
                    .attach_machine_output(&target.session_id, cursor)
                {
                    if services
                        .sessions
                        .validate_machine_target(target)
                        .await
                        .is_err()
                    {
                        return;
                    }
                    let attachment = if send_mirror.is_some() {
                        attachment.without_history()
                    } else {
                        attachment
                    };
                    output = attachment.receiver;
                    termination = output.termination();
                    let snapshot = &attachment.snapshot.value;
                    if send_mirror.is_some() {
                        last = snapshot.history_end_sequence.or(cursor);
                        send_grid_notify.notify_one();
                    } else if !snapshot.history.is_empty() || snapshot.gap.is_some() {
                        // An output frame, because a client takes a replay only after attaching.
                        let end = snapshot.history_end_sequence.or(last);
                        let Ok(frame) = encode_frame(
                            Metadata::Output {
                                sequence: end.unwrap_or(0),
                                gap: snapshot.gap.as_ref().map(|g| ReplayGap {
                                    requested_after_sequence: g.requested_after_sequence,
                                    available_from_sequence: g.available_from_sequence,
                                }),
                            },
                            &snapshot.history,
                            false,
                        ) else {
                            return;
                        };
                        let Ok(frame) = machine_frame(frame, snapshot.history.len()) else {
                            return;
                        };
                        if machine_send(&mut sender, frame, &mut termination)
                            .await
                            .is_err()
                        {
                            return;
                        }
                        last = end;
                    }
                    continue;
                }
            }
            match next {
                Ok(charged) => {
                    // Output already queued joins this chunk: one authority check, and for a grid
                    // viewer one frame, per batch instead of per chunk. Nothing waits for more
                    // output, so echo latency is unchanged. An overflow or close met while
                    // draining is reported by the next `recv`.
                    batch.push(charged);
                    while let Ok(Some(queued)) = output.try_recv() {
                        batch.push(queued);
                    }
                    if services
                        .sessions
                        .validate_machine_target(target)
                        .await
                        .is_err()
                    {
                        return;
                    }
                    if let Some(mirror) = &send_mirror {
                        // The mirror already holds every drained chunk; the chunks only decide
                        // whether the frame is full and how far the viewer has read.
                        let mut fresh = false;
                        let mut full = false;
                        for charged in &batch {
                            let chunk = &charged.value;
                            if chunk.replay_gap.is_none()
                                && last.is_some_and(|last| chunk.sequence <= last)
                            {
                                continue;
                            }
                            fresh = true;
                            full |= chunk.replay_gap.is_some();
                            last = Some(chunk.sequence);
                        }
                        // The frame is charged on its own, so the chunks give their charges back
                        // first.
                        batch.clear();
                        if !fresh {
                            continue;
                        }
                        let frame_res = {
                            let mut m = mirror.lock();
                            if full {
                                m.full_frame()
                            } else {
                                m.frame()
                            }
                        };
                        let Ok(frame) = frame_res else {
                            return;
                        };
                        let Ok(text) = machine_grid_text(&frame) else {
                            return;
                        };
                        let _permit = output.try_charge(text.len() + WS_HEADER_BYTES).ok();
                        if machine_send(&mut sender, Message::Text(text.into()), &mut termination)
                            .await
                            .is_err()
                        {
                            return;
                        }
                        drop(_permit);
                    } else {
                        for charged in batch.drain(..) {
                            while let Ok(control) = control_rx.try_recv() {
                                if machine_send(&mut sender, control, &mut termination)
                                    .await
                                    .is_err()
                                {
                                    return;
                                }
                            }
                            let chunk = &charged.value;
                            if chunk.replay_gap.is_none()
                                && last.is_some_and(|last| chunk.sequence <= last)
                            {
                                continue;
                            }
                            let Ok(frame) = encode_frame(
                                Metadata::Output {
                                    sequence: chunk.sequence,
                                    gap: chunk.replay_gap.as_ref().map(|g| ReplayGap {
                                        requested_after_sequence: g.requested_after_sequence,
                                        available_from_sequence: g.available_from_sequence,
                                    }),
                                },
                                &chunk.bytes,
                                false,
                            ) else {
                                return;
                            };
                            if viewer_outbox
                                .try_send(
                                    crate::remote::viewer_outbox::OutboxPool::Backlog,
                                    bytes::Bytes::copy_from_slice(&frame),
                                )
                                .is_err()
                            {
                                return;
                            }
                            let Ok(frame) = machine_frame(frame, chunk.bytes.len()) else {
                                viewer_outbox.disconnect();
                                return;
                            };
                            let send_result =
                                machine_send(&mut sender, frame, &mut termination).await;
                            let _ = viewer_outbox
                                .pop_pool(crate::remote::viewer_outbox::OutboxPool::Backlog);
                            if send_result.is_err() {
                                return;
                            }
                            last = Some(chunk.sequence);
                        }
                    }
                }
                // Closed, or overflowed in a session that has ended since.
                Err(_) => {
                    let status = match services.sessions.machine_exit_status(&target.session_id) {
                        Some(crate::terminal::PtySessionState::Exited { code, .. }) => {
                            serde_json::json!({"type":"exit","target":target,"exit":{"code":code,"signal":null}})
                        }
                        _ => {
                            serde_json::json!({"type":"status","status":"disconnected","target":target})
                        }
                    };
                    if let Ok(status) = machine_control(machine_control_message(status)) {
                        let _ = machine_send(&mut sender, status, &mut termination).await;
                    }
                    return;
                }
            }
        }
    };
    let (input_tx, mut input_rx) = mpsc::channel(if cfg!(any(test, feature = "test-support")) {
        1
    } else {
        64
    });
    let (close_tx, mut close_rx) = mpsc::channel::<Option<axum::extract::ws::CloseFrame>>(1);
    let read = async {
        let mut pending_message: Option<Message> = None;
        loop {
            let message = match pending_message.take() {
                Some(msg) => msg,
                None => {
                    match tokio::time::timeout(Duration::from_secs(60), receiver.next()).await {
                        Ok(Some(Ok(msg))) => msg,
                        _ => return,
                    }
                }
            };
            if let Message::Close(frame) = message {
                let _ = close_tx.send(frame).await;
                return;
            }
            // One bounded in-flight frame; all pending input is dropped when
            // either the reader, writer, grant or controller lifetime ends.
            #[cfg(any(test, feature = "test-support"))]
            if input_tx.capacity() == 0 {
                machine_input_probe::queue_full(&target.session_id);
            }
            // Throttle under saturation with backpressure while keeping
            // lookahead alive for Close/EOF cancellation.
            let send = input_tx.send(message);
            tokio::pin!(send);
            let mut next_message = None;
            tokio::select! {
                biased;
                result = send.as_mut() => {
                    if result.is_err() {
                        return;
                    }
                }
                next_frame = receiver.next() => {
                    match next_frame {
                        Some(Ok(Message::Close(frame))) => {
                            let _ = close_tx.send(frame).await;
                            return;
                        }
                        None | Some(Err(_)) => return,
                        Some(Ok(next)) => {
                            next_message = Some(next);
                        }
                    }
                }
            }
            if let Some(next) = next_message {
                if send.await.is_err() {
                    return;
                }
                pending_message = Some(next);
            }
        }
    };
    let recv_mirror = mirror.clone();
    let recv_grid_notify = Arc::clone(&grid_notify);
    // The size this viewer asked for; applied only while it drives the PTY size.
    let requested_size: parking_lot::Mutex<Option<(u16, u16)>> = parking_lot::Mutex::new(None);
    let receive = async {
        loop {
            let Some(message) = input_rx.recv().await else {
                return;
            };
            if matches!(&message, Message::Text(text) if text.len() > 16 * 1024) {
                return;
            }
            let controllers = services.sessions.machine_controllers().lock().await;
            if controllers.get(&target.session_id).is_none_or(|c| {
                c.device != device.id
                    || c.generation != generation
                    || c.disconnected.lock().is_some()
            }) {
                return;
            }
            let authority = controllers[&target.session_id].cancelled.subscribe();
            drop(controllers);
            if services
                .sessions
                .validate_machine_target(target)
                .await
                .is_err()
            {
                return;
            }
            // A paired client reads untagged error frames as failures of the stream,
            // so the rejection of a fire-and-forget acknowledgement names its operation.
            let acknowledgement = matches!(
                &message,
                Message::Text(text) if matches!(
                    serde_json::from_str::<MachineTerminalControl>(text),
                    Ok(MachineTerminalControl::AcknowledgeAgentOutcome { .. })
                )
            );
            let operation = async {
                if machine_frame_mutates_input(&message) {
                    services
                        .sessions
                        .validate_machine_input_generation(&target.session_id, input_generation)?;
                }
                match message {
                    Message::Binary(bytes) if bytes.len() <= 64 * 1024 => {
                        // Input fencing (todo 12): the paired host types as a synthetic device;
                        // a held pane refuses its bytes before any reaches the program and tells
                        // the viewer who holds it.
                        if let Some(refusal) = input_fence_refusal_message(
                            &crate::remote::input_fence::InputDevice::PairedHost(
                                device.id.clone(),
                            ),
                            &target.session_id,
                            &bytes,
                        ) {
                            return queue_control(&controls, refusal);
                        }
                        note_remote_input(&state, &bytes);
                        // Typing here makes this viewer the size driver, so its size takes over.
                        if !crate::daemon::session_service::is_terminal_report(&bytes)
                            && services.sessions.claim_remote_size(
                                &target.session_id,
                                &device.id,
                                generation,
                            )
                        {
                            let requested = *requested_size.lock();
                            if let Some((cols, rows)) = requested {
                                if services
                                    .sessions
                                    .resize_machine_input(
                                        &target.session_id,
                                        input_generation,
                                        cols,
                                        rows,
                                    )
                                    .await
                                    .is_ok()
                                {
                                    resized.store(true, std::sync::atomic::Ordering::Release);
                                    if let Some(mirror) = &recv_mirror {
                                        let resized_mirror =
                                            mirror.lock().resize(cols, rows).is_ok();
                                        if resized_mirror {
                                            recv_grid_notify.notify_one();
                                        }
                                    }
                                }
                            }
                        }
                        #[cfg(feature = "local-split-qa")]
                        let obs_seq = machine_delivery_observer::record_ingress(
                            target, generation, "write", &bytes, None,
                        );
                        let input = services.sessions.write_machine_input(
                            &target.session_id,
                            input_generation,
                            &bytes,
                        );
                        #[cfg(any(test, feature = "test-support"))]
                        let input = machine_input_probe::observe(&target.session_id, input);
                        let res = input.await.map_err(|error| error.to_string());
                        #[cfg(feature = "local-split-qa")]
                        machine_delivery_observer::record_delivery(
                            obs_seq,
                            res.is_ok(),
                            res.as_ref().err().cloned(),
                        );
                        res
                    }
                    Message::Text(text) if text.len() <= 16 * 1024 => {
                        match serde_json::from_str::<MachineTerminalControl>(&text) {
                            Ok(MachineTerminalControl::AcknowledgeAgentOutcome {
                                generation: supplied,
                            }) if supplied.0 == generation => {
                                // The owner of a paired pane keeps its read state.
                                let read = agent_control_service::acknowledge_read(
                                    &state,
                                    &target.session_id,
                                );
                                state.acknowledge_push(&target.session_id).await;
                                match state
                                    .session_backend
                                    .acknowledge_agent_outcome(&target.session_id)
                                    .await
                                {
                                    Err(crate::remote::backend::OutcomeAckError::NoMirror)
                                        if read =>
                                    {
                                        Ok(())
                                    }
                                    other => other.map_err(|error| error.to_string()),
                                }
                            }
                            Ok(MachineTerminalControl::Resize {
                                generation: supplied,
                                cols,
                                rows,
                                reattach,
                            }) if supplied.0 == generation
                                && cols > 0
                                && rows > 0
                                && cols <= 1000
                                && rows <= 1000
                                && (recv_mirror.is_none()
                                    || (cols <= REMOTE_GRID_MAX_COLS
                                        && rows <= REMOTE_GRID_MAX_ROWS)) =>
                            {
                                *requested_size.lock() = Some((cols, rows));
                                // A viewer that only reconnected gets its size back when it typed
                                // last. Otherwise a terminal the desktop sized stays as it is
                                // until the viewer types or resizes.
                                if reattach
                                    && !services
                                        .sessions
                                        .remote_may_resume_size(&target.session_id, &device.id)
                                {
                                    return Ok(());
                                }
                                let _ = services.sessions.claim_remote_size(
                                    &target.session_id,
                                    &device.id,
                                    generation,
                                );
                                resized.store(true, std::sync::atomic::Ordering::Release);
                                services
                                    .sessions
                                    .resize_machine_input(
                                        &target.session_id,
                                        input_generation,
                                        cols,
                                        rows,
                                    )
                                    .await?;
                                if let Some(mirror) = &recv_mirror {
                                    {
                                        let mut m = mirror.lock();
                                        m.resize(cols, rows).map_err(|e| e.to_string())?;
                                    }
                                    recv_grid_notify.notify_one();
                                }
                                Ok(())
                            }
                            Ok(MachineTerminalControl::Signal {
                                generation: supplied,
                                signal,
                                intent_id: _intent_id,
                            }) if supplied.0 == generation && signal == "interrupt" => {
                                // An interrupt is typing: the fence refuses a non-holder's
                                // Ctrl-C so it never reaches the program (todo 12).
                                if let Some(refusal) = input_fence_refusal_message(
                                    &crate::remote::input_fence::InputDevice::PairedHost(
                                        device.id.clone(),
                                    ),
                                    &target.session_id,
                                    b"\x03",
                                ) {
                                    return queue_control(&controls, refusal);
                                }
                                #[cfg(feature = "local-split-qa")]
                                let obs_seq = machine_delivery_observer::record_ingress(
                                    target,
                                    generation,
                                    "signal",
                                    signal.as_bytes(),
                                    _intent_id.as_deref(),
                                );
                                let res = services
                                    .sessions
                                    .interrupt_machine_input(&target.session_id, input_generation)
                                    .await;
                                #[cfg(feature = "local-split-qa")]
                                machine_delivery_observer::record_delivery(
                                    obs_seq,
                                    res.is_ok(),
                                    res.as_ref().err().cloned(),
                                );
                                res
                            }
                            Ok(MachineTerminalControl::InputTakeover {
                                generation: supplied,
                            }) if supplied.0 == generation => queue_control(
                                &controls,
                                input_takeover_message(
                                    &crate::remote::input_fence::InputDevice::PairedHost(
                                        device.id.clone(),
                                    ),
                                    &target.session_id,
                                ),
                            ),
                            Ok(MachineTerminalControl::HistoryBackfill {
                                generation: supplied,
                            }) if supplied.0 == generation && deferred_offered => {
                                backfill_requested.notify_one();
                                Ok(())
                            }
                            Ok(MachineTerminalControl::Ping) => {
                                let control = machine_control(machine_control_message(
                                    serde_json::json!({"type":"pong"}),
                                ))
                                .map_err(|_| "CONTROL_OVERFLOW".to_owned())?;
                                controls
                                    .try_send(control)
                                    .map_err(|_| "CONTROL_OVERFLOW".to_owned())?;
                                Ok(())
                            }
                            Ok(MachineTerminalControl::Scroll {
                                generation: supplied,
                                rows: scroll_rows,
                            }) if supplied.0 == generation && recv_mirror.is_some() => {
                                let Some(mirror) = &recv_mirror else {
                                    return Err("INVALID_CONTROL_OR_GENERATION".into());
                                };
                                let clamped = scroll_rows.clamp(-50, 50);
                                if clamped == 0 {
                                    return Err("INVALID_CONTROL".into());
                                }
                                {
                                    let mut m = mirror.lock();
                                    m.scroll(clamped).map_err(|e| e.to_string())?;
                                }
                                recv_grid_notify.notify_one();
                                Ok(())
                            }
                            Ok(MachineTerminalControl::Search {
                                generation: supplied,
                                id,
                                query,
                                case_sensitive,
                            }) if supplied.0 == generation && recv_mirror.is_some() => {
                                let Some(mirror) = &recv_mirror else {
                                    return Err("INVALID_CONTROL_OR_GENERATION".into());
                                };
                                let found = mirror.lock().search(&query, case_sensitive)?;
                                search_tx
                                    .try_send(search_result_text(id, &found))
                                    .map_err(|_| "CONTROL_OVERFLOW".to_owned())
                            }
                            Ok(MachineTerminalControl::SearchJump {
                                generation: supplied,
                                row,
                                text,
                            }) if supplied.0 == generation && recv_mirror.is_some() => {
                                let Some(mirror) = &recv_mirror else {
                                    return Err("INVALID_CONTROL_OR_GENERATION".into());
                                };
                                let (_, viewport_row) = mirror
                                    .lock()
                                    .search_jump(row.map(|row| (row, text.as_str())))?;
                                recv_grid_notify.notify_one();
                                search_tx
                                    .try_send(search_view_text(row, viewport_row))
                                    .map_err(|_| "CONTROL_OVERFLOW".to_owned())
                            }
                            _ => Err("INVALID_CONTROL_OR_GENERATION".into()),
                        }
                    }
                    Message::Ping(bytes) => {
                        let control = machine_control(Message::Pong(bytes))
                            .map_err(|_| "CONTROL_OVERFLOW".to_owned())?;
                        controls
                            .try_send(control)
                            .map_err(|_| "CONTROL_OVERFLOW".to_owned())?;
                        Ok(())
                    }
                    Message::Pong(_) => Ok(()),
                    _ => Err("INVALID_CONTROL".into()),
                }
            };
            tokio::pin!(operation);
            // The per-generation watch read guard covers each IO poll, never
            // an await. Replacement's send_replace takes its write guard, so
            // fencing cannot race a stale IO poll after authority is revoked.
            let result = std::future::poll_fn(|cx| {
                let cancelled = authority.borrow();
                if *cancelled {
                    return std::task::Poll::Ready(Err("SESSION_OWNERSHIP_CHANGED".into()));
                }
                std::future::Future::poll(operation.as_mut(), cx)
            })
            .await;
            if let Err(code) = result {
                if code == "STALE_GENERATION" {
                    stale_input.store(true, std::sync::atomic::Ordering::Release);
                    return;
                }
                let mut frame = serde_json::json!({"type":"error","code":code});
                if acknowledgement {
                    frame["op"] = serde_json::Value::from("acknowledgeAgentOutcome");
                }
                let Ok(control) = machine_control(machine_control_message(frame)) else {
                    return;
                };
                if controls.try_send(control).is_err() {
                    return;
                }
            }
        }
    };
    let fence_state = fenced.clone();
    let transport_changed = async {
        loop {
            let mut paired_read_only = false;
            if let Some(recovery) = input_recovery.as_ref() {
                let outcome = recovery.borrow().clone();
                paired_read_only = outcome.state != "proxy_attached";
                let message = terminal_outcome_message(
                    &target.session_id,
                    crate::remote::backend::RemotePairedRecoveryOutcome {
                        backend_session_id: outcome.backend_session_id,
                        daemon_epoch: outcome.daemon_epoch,
                        incarnation: outcome.incarnation,
                        generation: outcome.generation,
                        state: outcome.state,
                        blocked_reason: outcome.blocked_reason,
                        exit_code: outcome.exit_code,
                    },
                );
                let Ok(message) = machine_control(message) else {
                    return;
                };
                if controls.send(message).await.is_err() {
                    return;
                }
            }
            if !paired_read_only
                && services
                    .sessions
                    .machine_input_generation(&target.session_id)
                    != input_generation
            {
                stale_input.store(true, std::sync::atomic::Ordering::Release);
                return;
            }
            tokio::select! {
                result = async {
                    match input_recovery.as_mut() {
                        Some(recovery) => recovery.changed().await,
                        None => std::future::pending().await,
                    }
                } => { if result.is_err() { return; } }
                result = async {
                    match ssh_recovery.as_mut() {
                        Some(recovery) => recovery.changed().await,
                        None => std::future::pending().await,
                    }
                } => { if result.is_err() { return; } }
            }
        }
    };
    let displaced = {
        tokio::select! {
            biased;
            _ = fenced.wait_for(|value| *value) => true,
            _ = transport_changed => false,
            _ = read => false,
            _ = send => false,
            _ = receive => *fence_state.borrow(),
        }
    };
    // Controller displacement takes precedence over a simultaneous transport change.
    let displaced = displaced || *fence_state.borrow();
    if !displaced && stale_input.load(std::sync::atomic::Ordering::Acquire) {
        let refusal =
            machine_control_message(serde_json::json!({"type":"error","code":"STALE_GENERATION"}));
        match tokio::time::timeout(Duration::from_secs(3), sender.send(refusal)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!(%error, "machine recovery refusal send failed"),
            Err(_) => tracing::warn!("machine recovery refusal send timed out"),
        }
        return;
    }
    if displaced {
        let outcome = terminal_outcome_message(
            &target.session_id,
            crate::remote::backend::RemotePairedRecoveryOutcome {
                backend_session_id: target.session_id.clone(),
                daemon_epoch: target.daemon_epoch.0.to_string(),
                incarnation: format!("{}:{}", target.machine_id, target.daemon_epoch.0),
                generation: Some(generation),
                state: "blocked".into(),
                blocked_reason: Some("SESSION_OWNERSHIP_CHANGED".into()),
                exit_code: None,
            },
        );
        match tokio::time::timeout(Duration::from_secs(3), sender.send(outcome)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!(%error, "machine ownership outcome send failed"),
            Err(_) => tracing::warn!("machine ownership outcome send timed out"),
        }
        return;
    }

    // Output termination cancels machine_send, including queued recovery controls.
    // Read the authoritative tuple after the writer ends and flush it independently
    // so an affirmative exit cannot lose a race to its own output termination.
    if let Some(recovery) = input_recovery.as_ref() {
        let message = machine_paired_outcome(&target.session_id, recovery.borrow().clone());
        match tokio::time::timeout(Duration::from_secs(3), sender.send(message)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!(%error, "machine final recovery outcome send failed"),
            Err(_) => tracing::warn!("machine final recovery outcome send timed out"),
        }
    }

    if close_rx.try_recv().is_ok() {
        match tokio::time::timeout(Duration::from_secs(5), sender.flush()).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::warn!(session_id = %target.session_id, %error, "machine terminal close ack flush sink error");
            }
            Err(_) => {
                tracing::warn!(session_id = %target.session_id, "machine terminal close ack flush timed out");
            }
        }
    }
}
