use std::sync::Arc;
use tauri::{AppHandle, Runtime, State};

use crate::daemon::client::ServerLifecycle;
use crate::daemon::DaemonClient;
use crate::ipc::IpcError;
use crate::native_terminal::surface_host::NativeTerminalSurfaceHostState;
use crate::native_terminal::{MouseEvent, NativeTerminalInput};

#[allow(unused_imports)]
pub(crate) use ferryx_native_terminal_host::ipc_native_terminal::{
    authoritative_mouse_event, bracket_completion, is_paste_interrupting_control,
    write_control_past_pending_paste, write_native_paste, write_native_paste_chunked, ActivePaste,
    ActivePasteGuard, PendingPasteGuard, NATIVE_PASTE_CHUNK_BYTES,
};
pub use ferryx_native_terminal_host::ipc_native_terminal::{
    classify_clipboard_content, classify_linux_clipboard, classify_windows_clipboard,
    copy_attached_native_selection, cursor_for_attached_native_terminal,
    decode_linux_clipboard_descriptors, decode_linux_clipboard_text,
    decode_windows_clipboard_utf16, dispatch_native_terminal_receipt, encode_attached_native_input,
    encode_attached_native_mouse, encode_attached_native_paste, encode_windows_clipboard_utf16,
    is_image_locator_text, is_linux_image_clipboard_type, is_windows_image_or_file_format,
    line_text_attached_native_terminal, linux_clipboard_advertises_text,
    memory_for_attached_native_terminal, mouse_tracking_enabled_for_attached_session,
    native_mouse_routes, native_scroll_outcome, scroll_attached_native_terminal,
    scrollbar_for_attached_native_terminal, search_attached_native_terminal,
    select_attached_native_terminal, select_attached_native_terminal_with_mouse,
    select_linux_clipboard_backend, send_native_terminal_input_with_stage_logging,
    send_native_terminal_input_with_writer, write_linux_clipboard_with_runner,
    LinuxClipboardBackend, NativeTerminalAttachReceipt, NativeTerminalBoundsReceipt,
    NativeTerminalClipboardContent, NativeTerminalCursorReceipt, NativeTerminalLineReceipt,
    NativeTerminalLogicalRect, NativeTerminalMemoryReceipt, NativeTerminalMouseReceipt,
    NativeTerminalScrollBehavior, NativeTerminalScrollbarReceipt, NativeTerminalSearchMatch,
    NativeTerminalSearchResult, NativeTerminalSelectMode, NativeTerminalSelectionRange,
    NativeTerminalSelectionReceipt, NativeTerminalViewerReceipt, NativeTerminalWheelContext,
    CF_BITMAP_ID, CF_DIBV5_ID, CF_DIB_ID, CF_HDROP_ID, CF_TEXT_ID, CF_UNICODETEXT_ID,
    NATIVE_TERMINAL_INPUT_RECEIPT_EVENT, NATIVE_TERMINAL_PRESENTATION_RECEIPT_EVENT,
    NATIVE_TERMINAL_PRESENTATION_WAIT, NATIVE_TERMINAL_RECEIPT_TIMEOUT,
};

#[tauri::command]
pub async fn cmd_native_terminal_attach<R: Runtime>(
    window: tauri::Window<R>,
    session_id: String,
    bounds: Option<NativeTerminalLogicalRect>,
    scale_factor: Option<f64>,
    after_sequence: Option<String>,
    attach_tuple: Option<crate::daemon::protocol::PaneAttachTuple>,
    remaining_ms: Option<u64>,
) -> Result<NativeTerminalAttachReceipt, IpcError> {
    #[cfg(feature = "desktop")]
    crate::native_terminal::window_router::ensure_installed();
    crate::daemon::client::ensure_server_lifecycle_registered();
    ferryx_native_terminal_host::ipc_native_terminal::native_terminal_attach_command::<
        R,
        ServerLifecycle,
        _,
        _,
    >(
        window,
        session_id,
        bounds,
        scale_factor,
        after_sequence,
        attach_tuple,
        deadline,
    } = params;
    let rollback_app = app.clone();
    install_pty_resize_dispatcher(state.inner(), Arc::clone(daemon_client.inner()));
    let logical_bounds = match (bounds, scale_factor) {
        (Some(rect), Some(scale)) if scale.is_finite() && scale > 0.0 => Some(LogicalBounds {
            x: rect.x,
            y: rect.y,
            width: rect.width,
            height: rect.height,
            scale_factor: scale,
        }),
        _ => None,
    };
    if state
        .reattach_existing_session_with_bounds_and_tuple(
            &session_id,
            logical_bounds,
            attach_tuple.as_ref(),
        )
        .map_err(|error| IpcError::internal(error.to_string()))?
    {
        return Ok(());
    }

    // Fence the old pump and capture the replay cursor in one transaction BEFORE awaiting the
    // daemon. Reading the cursor first and awaiting afterwards lets the old pump keep applying
    // output across the await, so the response would be a delta against a cursor the grid has
    // already passed — which classifies as an overlap and destroys resident scrollback.
    if attach_tuple
        .as_ref()
        .is_some_and(|tuple| tuple.backend_session_id != session_id)
    {
        return Err(IpcError::from(NativeTerminalError::SessionDetached(
            session_id,
        )));
    }
    let is_new_reservation =
        attach_tuple.is_some() && state.session_attempt_generation(&session_id).is_none();
    if is_new_reservation {
        // Reserve a resident VT before awaiting the daemon, so even the first two concurrent
        // attaches have a generation and binding against which their completions are checked.
        let bounds = logical_bounds.unwrap_or(LogicalBounds {
            x: 0.0,
            y: 0.0,
            width: 800.0,
            height: 480.0,
            scale_factor: 1.0,
        });
        state
            .prepare_session_layout(
                NativeTerminalBoundsRequest {
                    session_id: session_id.clone(),
                    bounds,
                },
                font_metrics_for_bounds(bounds),
            )
            .map_err(IpcError::from)?;
    }

    let initial_attach_tuple = attach_tuple.clone();

    let attach_body = async {
        let token = state.begin_replay_request_with_tuple(&session_id, attach_tuple.clone());
        if token.is_none()
            && (attach_tuple.is_some() || state.session_attach_tuple(&session_id).is_some())
        {
            return Err(IpcError::from(NativeTerminalError::SessionDetached(
                session_id.clone(),
            )));
        }
        let after_seq = replay_request_cursor(
            token.as_ref().map(|token| token.last_sequence),
            after_sequence,
        );
        let mut attachment = match daemon_client.attach_native(&session_id, after_seq).await {
            Ok(attachment) => attachment,
            // The fence already aborted the old stream, so a failed request must not leave the pane
            // stranded: fall back to a full replay, which needs no cursor to be correct.
            Err(err) if after_seq.is_some() => {
                tracing::warn!(
                    session_id,
                    %err,
                    "tail attach failed after fencing the resident stream; retrying with full history"
                );
                daemon_client.attach_native(&session_id, None).await?
            }
            Err(err) => return Err(err),
        };
        // A restarted daemon numbers sequences from scratch, so a cursor minted under the previous
        // epoch selects an arbitrary point in a foreign sequence space: the tail it returns can be
        // empty while carrying no gap, which would leave the pane blank. Re-request the full history
        // once the response reveals the epoch actually served.
        // A handover successor serves a new epoch but keeps the PTY lifetime and its sequence
        // space, so a cursor from the same incarnation still addresses the same bytes.
        if let Some(token) = token.as_ref() {
            if after_seq.is_some()
                && attachment.epoch != token.epoch
                && !token.continues_pty_lifetime()
            {
                attachment.stream_task.abort();
                attachment = daemon_client.attach_native(&session_id, None).await?;
            }
        }
        // A pane binding and the attach answer can carry epochs from two different domains, and
        // both are legitimate: `attachment.epoch` is the epoch of the daemon that served this
        // attach (the sequence space the resident grid will live in), while a paired proxy binding
        // carries the paired machine's daemon epoch, which is the value `retry_owned`, the remote
        // status payload and the host's own target validation all speak. Comparing the binding
        // against the served epoch alone rejected every paired pane, because its binding can never
        // hold the local value. The guard stays a guard: a binding must match one of the two epochs
        // it could honestly have been minted with, so a binding from an unrelated daemon or PTY
        // lifetime is still refused.
        if let Some(tuple) = attach_tuple.as_ref() {
            let served_epoch = attachment.epoch.to_string();
            let paired_epoch = if session_id.starts_with("daemon-session:") {
                let descriptor = daemon_client
                    .paired_terminal_descriptor(session_id.clone())
                    .await
                    .ok()
                    .flatten();
                // A banner click then finds this pane's window without asking the daemon.
                if let (Some(descriptor), Some(actor)) = (
                    &descriptor,
                    app.try_state::<crate::notification::DesktopNotificationActor>(),
                ) {
                    actor.learn_paired_owner(&session_id, descriptor);
                }
                descriptor.map(|descriptor| descriptor.target.daemon_epoch.0.to_string())
            } else {
                None
            };
            if !binding_epoch_is_honest(&tuple.daemon_epoch, &served_epoch, paired_epoch.as_deref())
            {
                attachment.stream_task.abort();
                tracing::warn!(
                    session_id,
                    bound_epoch = %tuple.daemon_epoch,
                    served_epoch = %served_epoch,
                    paired_epoch = ?paired_epoch,
                    "native terminal attach rejected: bound epoch matches neither the serving daemon nor the paired target"
                );
                return Err(IpcError::from(NativeTerminalError::SessionDetached(
                    session_id.clone(),
                )));
            }
            if tuple.daemon_epoch != served_epoch {
                tracing::debug!(
                    session_id,
                    bound_epoch = %tuple.daemon_epoch,
                    served_epoch = %served_epoch,
                    "paired pane binding keeps its target epoch; the resident grid adopts the served one"
                );
            }
        }
        if let Err(err) = state.attach_daemon_attachment_with_bounds_client_and_token(
            &session_id,
            attachment,
            Some(app),
            logical_bounds,
            Some(daemon_client.inner().clone()),
            token,
        ) {
            return Err(IpcError::internal(err.to_string()));
        }
        Ok(())
    };

    // Keep timeout cancellation inside the reservation owner so rollback still runs.
    let result = tokio::time::timeout_at(deadline, attach_body)
        .await
        .unwrap_or_else(|_| {
            Err(IpcError::new(
                IpcErrorCode::Timeout,
                "Terminal attachment timed out. Retry reconnecting this pane.",
            )
            .with_details(serde_json::json!({ "sessionId": session_id, "phase": "attach" })))
        });
    if result.is_err() && is_new_reservation {
        let active = state.session_attach_tuple(&session_id);
        if (active == initial_attach_tuple || active.is_none())
            && state.close_session_fenced(&session_id, active.as_ref())
        {
            crate::window_registry::release_owner(&rollback_app, &session_id);
        }
    }
    result
}

fn replay_request_cursor(resident: Option<Option<u64>>, explicit: Option<String>) -> Option<u64> {
    match resident {
        Some(cursor) => cursor,
        None => explicit.and_then(|value| value.parse().ok()),
    }
}

fn font_metrics_for_bounds(bounds: LogicalBounds) -> CellMetrics {
    crate::native_terminal::renderer::font_manager::derived_cell_metrics_for_scale(
        bounds.scale_factor,
    )
    .await
}

#[tauri::command]
pub async fn cmd_native_terminal_detach<R: Runtime>(
    window: tauri::Window<R>,
    state: State<'_, NativeTerminalSurfaceHostState>,
    session_id: String,
    attach_tuple: Option<crate::daemon::protocol::PaneAttachTuple>,
) -> Result<(), IpcError> {
    ferryx_native_terminal_host::ipc_native_terminal::native_terminal_detach::<
        R,
        ServerLifecycle,
        _,
    >(
        window,
        state.inner(),
        session_id,
        attach_tuple,
        |app, sid, label| crate::window_registry::forget_viewer(app, sid, label),
    )
    .await
}

#[tauri::command]
pub async fn cmd_native_terminal_attach_viewer<R: Runtime>(
    window: tauri::Window<R>,
    state: State<'_, NativeTerminalSurfaceHostState>,
    session_id: String,
    bounds: Option<NativeTerminalLogicalRect>,
    scale_factor: Option<f64>,
) -> Result<NativeTerminalViewerReceipt, IpcError> {
    ferryx_native_terminal_host::ipc_native_terminal::native_terminal_attach_viewer::<
        R,
        ServerLifecycle,
    >(window, state.inner(), session_id, bounds, scale_factor)
    .await
}

#[tauri::command]
pub async fn cmd_native_terminal_close<R: Runtime>(
    app: AppHandle<R>,
    state: State<'_, NativeTerminalSurfaceHostState>,
    session_id: String,
    attach_tuple: Option<crate::daemon::protocol::PaneAttachTuple>,
) -> Result<(), IpcError> {
    ferryx_native_terminal_host::ipc_native_terminal::native_terminal_close::<
        R,
        ServerLifecycle,
        _,
    >(app, state.inner(), session_id, attach_tuple, |app, sid| {
        crate::window_registry::release_owner(app, sid);
    })
    .await
}

#[tauri::command]
pub async fn cmd_native_terminal_set_bounds<R: Runtime>(
    window: tauri::Window<R>,
    state: State<'_, NativeTerminalSurfaceHostState>,
    session_id: String,
    bounds: NativeTerminalLogicalRect,
    scale_factor: f64,
    remaining_ms: Option<u64>,
    attach_tuple: Option<crate::daemon::protocol::PaneAttachTuple>,
) -> Result<NativeTerminalBoundsReceipt, IpcError> {
    ferryx_native_terminal_host::ipc_native_terminal::native_terminal_set_bounds(
        window,
        state.inner(),
        session_id,
        bounds,
        scale_factor,
        remaining_ms,
        attach_tuple,
    )
    .await
}

#[tauri::command]
pub async fn cmd_native_terminal_set_focus<R: Runtime>(
    window: tauri::Window<R>,
    state: State<'_, NativeTerminalSurfaceHostState>,
    session_id: String,
    focused: bool,
) -> Result<NativeTerminalBoundsReceipt, IpcError> {
    ferryx_native_terminal_host::ipc_native_terminal::native_terminal_set_focus::<
        R,
        ServerLifecycle,
    >(window, state.inner(), session_id, focused)
    .await
}

#[tauri::command]
pub async fn cmd_native_terminal_set_preedit<R: Runtime>(
    window: tauri::Window<R>,
    state: State<'_, NativeTerminalSurfaceHostState>,
    session_id: String,
    preedit: Option<String>,
) -> Result<NativeTerminalBoundsReceipt, IpcError> {
    ferryx_native_terminal_host::ipc_native_terminal::native_terminal_set_preedit(
        window,
        state.inner(),
        session_id,
        preedit,
    )
    .await
}

#[tauri::command]
pub async fn cmd_native_terminal_send_input<R: Runtime>(
    app: AppHandle<R>,
    daemon_client: State<'_, Arc<DaemonClient>>,
    state: State<'_, NativeTerminalSurfaceHostState>,
    session_id: String,
    input: NativeTerminalInput,
    generation: Option<u64>,
    request_id: Option<String>,
) -> Result<(), IpcError> {
    let write_session_id = session_id.clone();
    send_native_terminal_input_with_stage_logging(
        &app,
        state.inner(),
        &session_id,
        &input,
        generation,
        request_id,
        |bytes| async move {
            if generation.is_none() && is_paste_interrupting_control(&bytes) {
                let cancel_client = Arc::clone(daemon_client.inner());
                let write_client = Arc::clone(daemon_client.inner());
                let cancel_session = write_session_id.clone();
                return write_control_past_pending_paste(
                    &write_session_id,
                    bytes,
                    |paste_id| async move {
                        cancel_client.cancel_paste(&cancel_session, &paste_id).await
                    },
                    |bytes| {
                        let session_id = write_session_id.clone();
                        async move { write_client.write_terminal(&session_id, bytes).await }
                    },
                )
                .await;
            }
            daemon_client
                .write_terminal_at_generation(&write_session_id, generation, bytes)
                .await
        },
    )
    .await
}

#[tauri::command]
pub fn cmd_native_terminal_pane_liveness(
    state: State<'_, NativeTerminalSurfaceHostState>,
    session_id: String,
) -> Result<Option<crate::ipc::debug::PaneLivenessSnapshot>, IpcError> {
    Ok(state.session_liveness_observation(&session_id))
}

#[tauri::command]
pub async fn cmd_native_terminal_scroll<R: Runtime>(
    window: tauri::Window<R>,
    state: State<'_, NativeTerminalSurfaceHostState>,
    daemon_client: State<'_, Arc<DaemonClient>>,
    session_id: String,
    behavior: NativeTerminalScrollBehavior,
    wheel: Option<NativeTerminalWheelContext>,
    generation: Option<u64>,
) -> Result<NativeTerminalBoundsReceipt, IpcError> {
    ferryx_native_terminal_host::ipc_native_terminal::native_terminal_scroll(
        window,
        state.inner(),
        daemon_client.inner(),
        session_id,
        behavior,
        wheel,
        generation,
    )
    .await
}

#[tauri::command]
pub async fn cmd_native_terminal_scrollbar(
    state: State<'_, NativeTerminalSurfaceHostState>,
    session_id: String,
) -> Result<NativeTerminalScrollbarReceipt, IpcError> {
    scrollbar_for_attached_native_terminal(state.inner(), &session_id)
        .map_err(|error| IpcError::internal(error.to_string()))
}

#[tauri::command]
pub async fn cmd_native_terminal_set_scrollbar_overlay<R: Runtime>(
    window: tauri::Window<R>,
    state: State<'_, NativeTerminalSurfaceHostState>,
    session_id: String,
    visible: bool,
) -> Result<(), IpcError> {
    ferryx_native_terminal_host::ipc_native_terminal::native_terminal_set_scrollbar_overlay(
        window,
        state.inner(),
        session_id,
        visible,
    )
    .await
}

#[tauri::command]
pub async fn cmd_native_terminal_set_dom_overlay_input(
    state: State<'_, NativeTerminalSurfaceHostState>,
    active: bool,
) -> Result<(), IpcError> {
    state.set_dom_overlay_owns_input(active);
    Ok(())
}

#[tauri::command]
pub async fn cmd_native_terminal_set_attention_frame<R: Runtime>(
    window: tauri::Window<R>,
    state: State<'_, NativeTerminalSurfaceHostState>,
    session_id: String,
    attention: bool,
) -> Result<(), IpcError> {
    ferryx_native_terminal_host::ipc_native_terminal::native_terminal_set_attention_frame(
        window,
        state.inner(),
        session_id,
        attention,
    )
    .await
}

#[tauri::command]
pub async fn cmd_native_terminal_select<R: Runtime>(
    window: tauri::Window<R>,
    state: State<'_, NativeTerminalSurfaceHostState>,
    session_id: String,
    mode: NativeTerminalSelectMode,
) -> Result<NativeTerminalSelectionReceipt, IpcError> {
    ferryx_native_terminal_host::ipc_native_terminal::native_terminal_select(
        window,
        state.inner(),
        session_id,
        mode,
    )
    .await
}

#[tauri::command]
pub async fn cmd_native_terminal_cursor(
    state: State<'_, NativeTerminalSurfaceHostState>,
    session_id: String,
) -> Result<NativeTerminalCursorReceipt, IpcError> {
    cursor_for_attached_native_terminal(state.inner(), &session_id)
        .map_err(|err| IpcError::internal(err.to_string()))
}

#[tauri::command]
pub async fn cmd_native_terminal_copy_selection<R: Runtime>(
    app: AppHandle<R>,
    state: State<'_, NativeTerminalSurfaceHostState>,
    session_id: String,
) -> Result<String, IpcError> {
    ferryx_native_terminal_host::ipc_native_terminal::native_terminal_copy_selection(
        app,
        state.inner(),
        session_id,
    )
    .await
}

/// Writes arbitrary UI text (toast errors, file paths, debug info) to the system clipboard.
///
/// WebView clipboard APIs refuse writes while a native terminal child view holds first
/// responder, so desktop copy actions go through the same native writer the terminal uses.
#[tauri::command]
pub async fn cmd_clipboard_write_text<R: Runtime>(
    app: AppHandle<R>,
    text: String,
) -> Result<(), IpcError> {
    ferryx_native_terminal_host::ipc_native_terminal::clipboard_write_text(app, text).await
}

#[tauri::command]
pub async fn cmd_native_terminal_paste<R: Runtime>(
    app: AppHandle<R>,
    daemon_client: State<'_, Arc<DaemonClient>>,
    state: State<'_, NativeTerminalSurfaceHostState>,
    session_id: String,
    text: String,
    generation: Option<u64>,
) -> Result<(), IpcError> {
    ferryx_native_terminal_host::ipc_native_terminal::native_terminal_paste(
        app,
        daemon_client.inner(),
        state.inner(),
        session_id,
        text,
        generation,
    )
    .await
}

#[tauri::command]
pub async fn cmd_native_terminal_mouse<R: Runtime>(
    window: tauri::Window<R>,
    daemon_client: State<'_, Arc<DaemonClient>>,
    state: State<'_, NativeTerminalSurfaceHostState>,
    session_id: String,
    event: MouseEvent,
    generation: Option<u64>,
) -> Result<NativeTerminalMouseReceipt, IpcError> {
    ferryx_native_terminal_host::ipc_native_terminal::native_terminal_mouse(
        window,
        daemon_client.inner(),
        state.inner(),
        session_id,
        event,
        generation,
    )
    .await
}

#[tauri::command]
pub async fn cmd_native_terminal_search<R: Runtime>(
    _app: AppHandle<R>,
    state: State<'_, NativeTerminalSurfaceHostState>,
    session_id: String,
    query: String,
    case_sensitive: bool,
) -> Result<NativeTerminalSearchResult, IpcError> {
    search_attached_native_terminal(state.inner(), &session_id, &query, case_sensitive)
        .map_err(|err| IpcError::internal(err.to_string()))
}

#[tauri::command]
pub async fn cmd_native_terminal_line_at<R: Runtime>(
    _app: AppHandle<R>,
    state: State<'_, NativeTerminalSurfaceHostState>,
    session_id: String,
    col: u16,
    row: u16,
) -> Result<NativeTerminalLineReceipt, IpcError> {
    line_text_attached_native_terminal(state.inner(), &session_id, col, row)
        .map_err(|err| IpcError::internal(err.to_string()))
}

#[tauri::command]
pub async fn cmd_native_terminal_clipboard_content<R: Runtime>(
    window: tauri::Window<R>,
) -> Result<NativeTerminalClipboardContent, IpcError> {
    ferryx_native_terminal_host::ipc_native_terminal::native_terminal_clipboard_content(window)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_reconnect_safety_desktop_native_command_generation_contract() {
        // Compile-time contract: every PTY-producing native command accepts the
        // generation captured by the producer, independently of platform modules.
        let _ = cmd_native_terminal_send_input::<tauri::test::MockRuntime>;
        let source = include_str!("native_terminal.rs");
        for name in ["send_input", "paste", "mouse", "scroll"] {
            let signature = source
                .split(&format!("pub async fn cmd_native_terminal_{name}<"))
                .nth(1)
                .unwrap()
                .split(") ->")
                .next()
                .unwrap();
            assert!(
                signature.contains("generation: Option<u64>"),
                "{name} must accept captured generation"
            );
        }
    }
}
