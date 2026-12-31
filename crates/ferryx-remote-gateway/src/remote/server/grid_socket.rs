//! The terminal grid WebSocket and focus watching.

use super::*;

pub const GRID_OUTBOUND_CAPACITY: usize = 64;

pub const GRID_OUTBOUND_SEND_TIMEOUT: Duration = Duration::from_secs(15);

pub const PENDING_BYTES_SHRINK_THRESHOLD: usize = 256 * 1024;

pub const PENDING_BYTES_RETAIN_CAPACITY: usize = 64 * 1024;

pub fn reset_pending_bytes(buf: &mut Vec<u8>) {
    buf.clear();
    if buf.capacity() > PENDING_BYTES_SHRINK_THRESHOLD {
        buf.shrink_to(PENDING_BYTES_RETAIN_CAPACITY);
    }
}

pub async fn send_bounded_grid_message(
    outbound_tx: &mpsc::Sender<Message>,
    message: Message,
) -> bool {
    match outbound_tx.try_send(message) {
        Ok(()) => true,
        Err(mpsc::error::TrySendError::Closed(_)) => false,
        Err(mpsc::error::TrySendError::Full(message)) => {
            tokio::time::timeout(GRID_OUTBOUND_SEND_TIMEOUT, outbound_tx.send(message))
                .await
                .is_ok_and(|res| res.is_ok())
        }
    }
}

pub async fn enqueue_grid_operation<E>(
    mirror: &Arc<parking_lot::Mutex<GridSource>>,
    outbound_tx: &mpsc::Sender<Message>,
    operation: impl FnOnce(&mut GridSource) -> Result<RemoteGridFrame, E>,
) -> bool {
    let message = {
        let mut mirror = mirror.lock();
        match operation(&mut mirror) {
            Ok(frame) => grid_text_message(frame),
            Err(_) => return false,
        }
    };
    send_bounded_grid_message(outbound_tx, message).await
}

pub async fn handle_terminal_grid_socket(
    mut socket: WebSocket,
    session_id: String,
    attachment: SessionAttachment,
    context: GatewaySocketContext,
    mut recovery: Option<RecoveryStream>,
    recovery_state: Arc<parking_lot::RwLock<Option<RemoteRecoveryStatus>>>,
    options: TerminalSocketOptions,
) {
    let GatewaySocketContext { device, state } = context;
    let TerminalSocketOptions {
        input_ack,
        simple_input_ack,
        resized,
        ..
    } = options;
    let is_ssh = recovery_state.read().is_some();
    if let Ok(Some(outcome)) = state
        .session_backend
        .paired_recovery_outcome(&session_id)
        .await
    {
        if outcome.backend_session_id == session_id
            && socket
                .send(terminal_outcome_message(&session_id, outcome))
                .await
                .is_err()
        {
            return;
        }
    }
    let (mut sender, mut receiver) = socket.split();
    let SessionAttachment {
        snapshot,
        receiver: mut output_rx,
    } = attachment;

    let Ok(details) = state.session_backend.describe_session(&session_id).await else {
        return;
    };
    let (cols, rows) = (
        details.cols.clamp(1, REMOTE_GRID_MAX_COLS),
        details.rows.clamp(1, REMOTE_GRID_MAX_ROWS),
    );
    let source = match state.session_backend.grid_hub(&session_id) {
        Some(hub) => GridSource::Shared(SharedGridMirror::new(hub, session_id.clone(), cols, rows)),
        None => {
            let Ok(mut mirror) = RemoteTerminalMirror::new(cols, rows) else {
                return;
            };
            if !snapshot.history_segments.is_empty() {
                if mirror.feed_segments(&snapshot.history_segments).is_err() {
                    return;
                }
            } else if !snapshot.history.is_empty() && mirror.feed(&snapshot.history).is_err() {
                return;
            }
            if mirror.dimensions().ok() != Some((cols, rows)) && mirror.resize(cols, rows).is_err()
            {
                return;
            }
            GridSource::Private(mirror)
        }
    };
    let mirror = Arc::new(parking_lot::Mutex::new(source));

    let initial_frame = {
        let mut mirror = mirror.lock();
        match mirror.full_frame() {
            Ok(frame) => frame,
            Err(_) => return,
        }
    };
    if sender.send(grid_text_message(initial_frame)).await.is_err() {
        return;
    }
    let initial_outcome = state
        .session_backend
        .paired_recovery_outcome(&session_id)
        .await
        .ok()
        .flatten();
    if let Some(outcome) = initial_outcome.clone() {
        if outcome.backend_session_id == session_id
            && !outcome.incarnation.is_empty()
            && !outcome.daemon_epoch.is_empty()
            && sender
                .send(terminal_outcome_message(&session_id, outcome))
                .await
                .is_err()
        {
            return;
        }
    }
    let mut last_emitted_sequence = snapshot.history_end_sequence;

    let (outbound_tx, mut outbound_rx) = mpsc::channel::<Message>(GRID_OUTBOUND_CAPACITY);
    let outcome_backend = Arc::clone(&state.session_backend);
    let outcome_session_id = session_id.clone();
    let outcome_tx = outbound_tx.clone();
    let mut outcome_task = std::pin::pin!(async move {
        // Local and SSH sessions never produce a paired recovery outcome: skip
        // the polling loop altogether instead of waking at 10 Hz per socket.
        if initial_outcome.is_none() {
            std::future::pending::<()>().await;
            return;
        }
        let mut previous = initial_outcome;
        let mut poll_delay = Duration::from_millis(100);
        const MAX_POLL_DELAY: Duration = Duration::from_secs(1);
        loop {
            tokio::time::sleep(poll_delay).await;
            let current = outcome_backend
                .paired_recovery_outcome(&outcome_session_id)
                .await
                .ok()
                .flatten();
            if current == previous {
                poll_delay = (poll_delay * 2).min(MAX_POLL_DELAY);
                continue;
            }
            poll_delay = Duration::from_millis(100);
            previous = current.clone();
            if let Some(outcome) = current {
                if outcome.backend_session_id == outcome_session_id
                    && !outcome.daemon_epoch.is_empty()
                    && !outcome.incarnation.is_empty()
                    && !send_bounded_grid_message(
                        &outcome_tx,
                        terminal_outcome_message(&outcome_session_id, outcome),
                    )
                    .await
                {
                    break;
                }
            }
        }
    });
    let status_tx = outbound_tx.clone();
    let status_recovery_state = Arc::clone(&recovery_state);
    let mut status_task = std::pin::pin!(async move {
        while let Some(status) = next_recovery(&mut recovery).await {
            *status_recovery_state.write() = Some(status.clone());
            if !send_bounded_grid_message(&status_tx, terminal_status_message(status, input_ack))
                .await
            {
                break;
            }
        }
    });
    let mut writer_task = std::pin::pin!(async move {
        while let Some(message) = outbound_rx.recv().await {
            if sender.send(message).await.is_err() {
                break;
            }
        }
    });

    let session_backend = Arc::clone(&state.session_backend);
    let send_session_id = session_id.clone();
    let send_mirror = Arc::clone(&mirror);
    let send_tx = outbound_tx.clone();
    let mut send_task = std::pin::pin!(async move {
        let frame_interval = Duration::from_millis(33);
        let mut pending_bytes = Vec::new();
        let mut pending_end_sequence = None;
        let mut next_emit = tokio::time::Instant::now() + frame_interval;

        loop {
            if !pending_bytes.is_empty() && tokio::time::Instant::now() >= next_emit {
                if !enqueue_grid_operation(&send_mirror, &send_tx, |mirror| {
                    mirror.output(&pending_bytes)
                })
                .await
                {
                    break;
                }
                reset_pending_bytes(&mut pending_bytes);
                last_emitted_sequence = pending_end_sequence.take();
                next_emit = tokio::time::Instant::now() + frame_interval;
                continue;
            }

            let received = if pending_bytes.is_empty() {
                Some(output_rx.recv().await)
            } else {
                tokio::select! {
                    result = output_rx.recv() => Some(result),
                    _ = tokio::time::sleep_until(next_emit) => None,
                }
            };
            let Some(received) = received else {
                continue;
            };

            match received {
                Ok(chunk) => {
                    let latest_sequence = pending_end_sequence.or(last_emitted_sequence);
                    if chunk.replay_gap.is_some() {
                        // A gap invalidates even bytes waiting for the next grid tick.
                        reset_pending_bytes(&mut pending_bytes);
                        pending_end_sequence = None;
                        if send_mirror.lock().is_shared() {
                            // The hub already ingested the gap seam into the shared mirror.
                            last_emitted_sequence = Some(chunk.sequence);
                            if !enqueue_grid_operation(
                                &send_mirror,
                                &send_tx,
                                GridSource::full_frame,
                            )
                            .await
                            {
                                break;
                            }
                            next_emit = tokio::time::Instant::now() + frame_interval;
                            continue;
                        }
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
                        let mut recovered_receiver = recovered.receiver;
                        let snapshot = recovered.snapshot;
                        // Preserve already-published continuation across receiver replacement.
                        let mut resumed_chunk = None;
                        while let Ok(chunk) = recovered_receiver.try_recv() {
                            if chunk.replay_gap.is_none()
                                && chunk.sequence > snapshot.history_end_sequence.unwrap_or(0)
                            {
                                resumed_chunk = Some(chunk);
                                break;
                            }
                        }
                        let (cols, rows) =
                            match session_backend.describe_session(&send_session_id).await {
                                Ok(details) => (
                                    details.cols.clamp(1, REMOTE_GRID_MAX_COLS),
                                    details.rows.clamp(1, REMOTE_GRID_MAX_ROWS),
                                ),
                                Err(_) => break,
                            };
                        let mut replacement = match RemoteTerminalMirror::new(cols, rows) {
                            Ok(mirror) => mirror,
                            Err(_) => break,
                        };
                        // publish_gap clears the hub's pre-gap chunks, so a snapshot that starts after
                        // this gap boundary holds only post-gap output: send the reset first, then that output.
                        let post_gap_snapshot = snapshot
                            .history_start_sequence
                            .is_some_and(|start| start > chunk.sequence);
                        if !post_gap_snapshot {
                            if !snapshot.history_segments.is_empty() {
                                if replacement
                                    .feed_segments(&snapshot.history_segments)
                                    .is_err()
                                {
                                    break;
                                }
                            } else if !snapshot.history.is_empty()
                                && replacement.feed(&snapshot.history).is_err()
                            {
                                break;
                            }
                        }
                        let chunk_covered = snapshot
                            .history_end_sequence
                            .is_some_and(|end| chunk.sequence <= end);
                        if !chunk_covered
                            && !chunk.bytes.is_empty()
                            && replacement.feed(&chunk.bytes).is_err()
                        {
                            break;
                        }
                        if replacement.dimensions().ok() != Some((cols, rows))
                            && replacement.resize(cols, rows).is_err()
                        {
                            break;
                        }
                        let frame = match replacement.full_frame() {
                            Ok(frame) => frame,
                            Err(_) => break,
                        };
                        *send_mirror.lock() = GridSource::Private(replacement);
                        if !send_bounded_grid_message(&send_tx, grid_text_message(frame)).await {
                            break;
                        }
                        if post_gap_snapshot
                            && !snapshot.history.is_empty()
                            && !enqueue_grid_operation(&send_mirror, &send_tx, |mirror| {
                                mirror.output(&snapshot.history)
                            })
                            .await
                        {
                            break;
                        }
                        last_emitted_sequence = Some(
                            snapshot
                                .history_end_sequence
                                .unwrap_or(chunk.sequence)
                                .max(chunk.sequence),
                        );
                        if let Some(resumed_chunk) = resumed_chunk {
                            if resumed_chunk.sequence > last_emitted_sequence.unwrap_or(0) {
                                if !enqueue_grid_operation(&send_mirror, &send_tx, |mirror| {
                                    mirror.output(&resumed_chunk.bytes)
                                })
                                .await
                                {
                                    break;
                                }
                                last_emitted_sequence = Some(resumed_chunk.sequence);
                            }
                        }
                        output_rx = recovered_receiver;
                        next_emit = tokio::time::Instant::now() + frame_interval;
                        continue;
                    }
                    if latest_sequence.is_some_and(|last| chunk.sequence <= last) {
                        continue;
                    }
                    pending_bytes.extend_from_slice(&chunk.bytes);
                    pending_end_sequence = Some(chunk.sequence);
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    reset_pending_bytes(&mut pending_bytes);
                    pending_end_sequence = None;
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
                    if send_mirror.lock().is_shared() {
                        if let Some(end_sequence) = snapshot.history_end_sequence {
                            last_emitted_sequence = Some(end_sequence);
                        }
                        if !enqueue_grid_operation(&send_mirror, &send_tx, GridSource::full_frame)
                            .await
                        {
                            break;
                        }
                        next_emit = tokio::time::Instant::now() + frame_interval;
                        continue;
                    }
                    let (cols, rows) =
                        match session_backend.describe_session(&send_session_id).await {
                            Ok(d) => (
                                d.cols.clamp(1, REMOTE_GRID_MAX_COLS),
                                d.rows.clamp(1, REMOTE_GRID_MAX_ROWS),
                            ),
                            Err(_) => break,
                        };

                    let frame = {
                        let mut guard = send_mirror.lock();
                        let GridSource::Private(mirror) = &mut *guard else {
                            break;
                        };
                        if snapshot.gap.is_some() {
                            let mut replacement = match RemoteTerminalMirror::new(cols, rows) {
                                Ok(mirror) => mirror,
                                Err(_) => break,
                            };
                            if !snapshot.history_segments.is_empty() {
                                if replacement
                                    .feed_segments(&snapshot.history_segments)
                                    .is_err()
                                {
                                    break;
                                }
                            } else if !snapshot.history.is_empty()
                                && replacement.feed(&snapshot.history).is_err()
                            {
                                break;
                            }
                            if replacement.dimensions().ok() != Some((cols, rows))
                                && replacement.resize(cols, rows).is_err()
                            {
                                break;
                            }
                            let frame = match replacement.full_frame() {
                                Ok(frame) => frame,
                                Err(_) => break,
                            };
                            *mirror = replacement;
                            frame
                        } else {
                            if !snapshot.history_segments.is_empty() {
                                if mirror.feed_segments(&snapshot.history_segments).is_err() {
                                    break;
                                }
                            } else if !snapshot.history.is_empty()
                                && mirror.feed(&snapshot.history).is_err()
                            {
                                break;
                            }
                            if mirror.dimensions().ok() != Some((cols, rows))
                                && mirror.resize(cols, rows).is_err()
                            {
                                break;
                            }
                            match mirror.full_frame() {
                                Ok(frame) => frame,
                                Err(_) => break,
                            }
                        }
                    };
                    if !send_bounded_grid_message(&send_tx, grid_text_message(frame)).await {
                        break;
                    }
                    if let Some(end_sequence) = snapshot.history_end_sequence {
                        last_emitted_sequence = Some(end_sequence);
                    }
                    next_emit = tokio::time::Instant::now() + frame_interval;
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });

    let session_backend = Arc::clone(&state.session_backend);
    let session_id_clone = session_id.clone();
    let can_control = device.permission == DevicePermission::Control;
    let recv_mirror = Arc::clone(&mirror);
    let recv_tx = outbound_tx.clone();
    let recv_recovery_state = Arc::clone(&recovery_state);
    let input_marks = Arc::clone(&state.agent_events);
    let read_state = Arc::clone(&state);
    // Input fencing (todo 12): this socket types as its paired device; one clone drives the
    // writes, the other releases the right when this socket closes.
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
                            if !send_bounded_grid_message(
                                &recv_tx,
                                simple_input_ack_message(binary_input_seq),
                            )
                            .await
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
                                    if !send_bounded_grid_message(&recv_tx, answer).await {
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
                            if let ClientControlMessage::RemoteResize { cols, rows, .. } = ctrl {
                                if ok {
                                    resized.store(true, std::sync::atomic::Ordering::Release);
                                    if let Some((cols, rows)) = validated_grid_geometry(cols, rows)
                                    {
                                        if !enqueue_grid_operation(
                                            &recv_mirror,
                                            &recv_tx,
                                            |mirror| mirror.resize(cols, rows),
                                        )
                                        .await
                                        {
                                            break;
                                        }
                                    }
                                }
                            }
                            if matches!(ctrl, ClientControlMessage::InputTakeover) {
                                if can_control {
                                    let answer =
                                        crate::remote::server::input_writes::input_takeover_message(
                                            &input_device,
                                            &session_id_clone,
                                        );
                                    if !send_bounded_grid_message(&recv_tx, answer).await {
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
                                if !send_bounded_grid_message(&recv_tx, answer).await {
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
                                    if !enqueue_grid_operation(&recv_mirror, &recv_tx, |mirror| {
                                        mirror.resize(cols, rows)
                                    })
                                    .await
                                    {
                                        break;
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
                                    if !send_bounded_grid_message(&recv_tx, answer).await {
                                        break;
                                    }
                                }
                            }
                            ClientControlMessage::Search {
                                id,
                                query,
                                case_sensitive,
                            } => {
                                // A private parser has no search; its frames never offer it.
                                let answer = recv_mirror
                                    .lock()
                                    .shared_mut()
                                    .map(|mirror| mirror.search(&query, case_sensitive));
                                let message = match answer {
                                    Some(Ok(found)) => {
                                        Message::Text(search_result_text(id, &found).into())
                                    }
                                    Some(Err(error)) => {
                                        tracing::warn!(session_id = session_id_clone, %error, "terminal search failed");
                                        input_error_message("SEARCH_FAILED")
                                    }
                                    None => input_error_message("SEARCH_UNAVAILABLE"),
                                };
                                if !send_bounded_grid_message(&recv_tx, message).await {
                                    break;
                                }
                            }
                            ClientControlMessage::SearchJump { row, text } => {
                                let jumped = recv_mirror.lock().shared_mut().map(|mirror| {
                                    mirror.search_jump(row.map(|row| (row, text.as_str())))
                                });
                                let messages = match jumped {
                                    Some(Ok((frame, viewport_row))) => vec![
                                        grid_text_message(frame),
                                        Message::Text(search_view_text(row, viewport_row).into()),
                                    ],
                                    Some(Err(error)) => {
                                        tracing::warn!(session_id = session_id_clone, %error, "terminal search jump failed");
                                        vec![input_error_message("SEARCH_FAILED")]
                                    }
                                    None => vec![input_error_message("SEARCH_UNAVAILABLE")],
                                };
                                let mut open = true;
                                for message in messages {
                                    open =
                                        open && send_bounded_grid_message(&recv_tx, message).await;
                                }
                                if !open {
                                    break;
                                }
                            }
                            ClientControlMessage::Scroll { rows } => {
                                let clamped_rows = rows.clamp(-50, 50);
                                if clamped_rows != 0
                                    && !enqueue_grid_operation(
                                        &recv_mirror,
                                        &recv_tx,
                                        move |mirror| mirror.scroll(clamped_rows),
                                    )
                                    .await
                                {
                                    break;
                                }
                            }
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
                            let bytes = envelope.data.as_bytes();
                            let valid_target = !is_ssh
                                || envelope
                                    .generation
                                    .as_deref()
                                    .is_some_and(|g| g.parse::<u64>().is_ok());
                            if valid_target {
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
                            }
                            let ack = write_simple_input_envelope(
                                &session_backend,
                                &session_id_clone,
                                &envelope,
                                can_control,
                                is_ssh,
                                is_outage,
                            )
                            .await;
                            if !is_ssh && ack.is_some() {
                                reference_chat_runtime().input.note_raw_input(
                                    &session_id_clone,
                                    reference_input::SystemReferenceClock.now_ms(),
                                );
                            }
                            if let Some(ack) = ack {
                                if !send_bounded_grid_message(&recv_tx, ack).await {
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
    // selection, never the desktop's. A desktop focus change or a sibling device's move
    // therefore never closes it; it closes only when this device selects a different
    // session. The watcher drives off `changed()` and never parks on `pending()`, so a
    // socket bound before the device has selected still closes on the first later
    // selection rather than leaking (the rust-remote.md leak class).
    let device_selection_rx = state.device_selection_watch_rx(&device.id);
    let target_session_id = session_id.clone();
    let mut focus_watcher = std::pin::pin!(async move {
        watch_device_session_focus(device_selection_rx, &target_session_id, || ()).await;
    });

    drop(outbound_tx);
    tokio::select! {
        _ = &mut focus_watcher => {},
        _ = &mut send_task => {},
        _ = &mut recv_task => {},
        _ = &mut writer_task => {},
        _ = &mut status_task => {},
        _ = &mut outcome_task => {},
    };
    // Socket closed (disconnect, focus move, revocation): release this device's input right so
    // a held session does not stay fenced after the phone is gone (todo 12).
    crate::remote::input_fence::input_fence()
        .lock()
        .release(&session_id, &release_device);
}

/// Per-device focus watcher (todo 11). Closes the socket only when *this device's own*
/// selection names a different session. A cleared selection (`None`, or a selection
/// with no session id) is NOT "focus moved away": the upgrade gate admits a device
/// before it has selected, so treating an empty selection as a mismatch would close the
/// socket immediately after a successful upgrade. Exit only once the device's selection
/// names a DIFFERENT session. Drives off `changed()` only — never parks — so a device
/// with no selection yet still closes on its first selection instead of leaking.
pub async fn watch_device_session_focus<F>(
    mut device_selection_rx: tokio::sync::watch::Receiver<
        Option<crate::remote::device_selection::DeviceSelection>,
    >,
    target_session_id: &str,
    mut on_close: F,
) where
    F: FnMut(),
{
    let moved_away = |current: &Option<crate::remote::device_selection::DeviceSelection>| {
        matches!(
            current.as_ref().and_then(|sel| sel.session_id.as_deref()),
            Some(current) if current != target_session_id
        )
    };
    if moved_away(&device_selection_rx.borrow()) {
        on_close();
        return;
    }
    while device_selection_rx.changed().await.is_ok() {
        if moved_away(&device_selection_rx.borrow()) {
            on_close();
            break;
        }
    }
}
