use std::sync::Arc;
use tauri::{AppHandle, Runtime, State};

use crate::daemon::client::ServerLifecycle;
use crate::daemon::DaemonClient;
use crate::ipc::IpcError;
use crate::native_terminal::surface_host::NativeTerminalSurfaceHostState;
use crate::native_terminal::{MouseEvent, NativeTerminalInput};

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
    select_linux_clipboard_backend, send_native_terminal_input_with_writer,
    write_linux_clipboard_with_runner, LinuxClipboardBackend, NativeTerminalAttachReceipt,
    NativeTerminalBoundsReceipt, NativeTerminalClipboardContent, NativeTerminalCursorReceipt,
    NativeTerminalLineReceipt, NativeTerminalLogicalRect, NativeTerminalMemoryReceipt,
    NativeTerminalMouseReceipt, NativeTerminalScrollBehavior, NativeTerminalScrollbarReceipt,
    NativeTerminalSearchMatch, NativeTerminalSearchResult, NativeTerminalSelectMode,
    NativeTerminalSelectionRange, NativeTerminalSelectionReceipt, NativeTerminalViewerReceipt,
    NativeTerminalWheelContext, CF_BITMAP_ID, CF_DIBV5_ID, CF_DIB_ID, CF_HDROP_ID, CF_TEXT_ID,
    CF_UNICODETEXT_ID, NATIVE_TERMINAL_INPUT_RECEIPT_EVENT,
    NATIVE_TERMINAL_PRESENTATION_RECEIPT_EVENT, NATIVE_TERMINAL_PRESENTATION_WAIT,
    NATIVE_TERMINAL_RECEIPT_TIMEOUT,
};
#[allow(unused_imports)]
pub(crate) use ferryx_native_terminal_host::ipc_native_terminal::{
    authoritative_mouse_event, bracket_completion, is_paste_interrupting_control,
    write_control_past_pending_paste, write_native_paste, write_native_paste_chunked, ActivePaste,
    ActivePasteGuard, PendingPasteGuard, NATIVE_PASTE_CHUNK_BYTES,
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
        remaining_ms,
        |app, sid| crate::window_registry::release_owner(app, sid),
        |app, sid, label| crate::window_registry::record_viewer(app, sid, label),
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

pub async fn send_native_terminal_input_with_stage_logging<R: Runtime, F, Fut>(
    app: &AppHandle<R>,
    state: &NativeTerminalSurfaceHostState,
    session_id: &str,
    input: &NativeTerminalInput,
    generation: Option<u64>,
    request_id: Option<String>,
    write_op: F,
) -> Result<(), IpcError>
where
    F: FnOnce(Vec<u8>) -> Fut,
    Fut: std::future::Future<Output = Result<(), IpcError>>,
{
    let start_instant = std::time::Instant::now();
    // Per-keystroke: a release build without the opt-in must not even build the JSON tree the
    // sink would drop. The scoped-sink tests run in debug builds, where this is always true.
    let switch_debug = crate::ipc::debug::high_frequency_switch_debug_enabled();
    let op_id = request_id.clone();
    if switch_debug {
        let started_at_unix_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .map(|d| d.as_secs_f64() * 1000.0);
        crate::ipc::debug::log_native_switch_debug(serde_json::json!({
            "event": "terminal.surface.input.stage.backend_write_start",
            "details": {
                "operationId": op_id,
                "sessionId": session_id,
                "generation": generation,
                "startedAt": started_at_unix_ms,
            }
        }));
    }
    // Task 3 (local-split-qa): private QA barrier hook on the REAL write
    // stage. The channel exists only when the pane-liveness runner installed
    // a task-owned barrier dir through the inherited env; default builds and
    // normal runs never reach this code.
    #[cfg(feature = "local-split-qa")]
    let qa_write_release_outcome = match crate::ipc::qa_barrier::active_channel() {
        Some(channel) => {
            crate::ipc::qa_barrier::hold_backend_write_barrier(
                &channel,
                state,
                session_id,
                request_id.as_deref(),
            )
            .await
        }
        None => None,
    };
    let write_result =
        send_native_terminal_input_with_writer(app, state, session_id, input, write_op).await;
    let duration_ms = start_instant.elapsed().as_secs_f64() * 1000.0;
    if switch_debug {
        match &write_result {
            Ok(()) => {
                crate::ipc::debug::log_native_switch_debug(serde_json::json!({
                    "event": "terminal.surface.input.stage.backend_write",
                    "details": {
                        "operationId": op_id,
                        "sessionId": session_id,
                        "durationMs": duration_ms,
                        "success": true,
                        "errorCode": None::<String>,
                    }
                }));
            }
            Err(err) => {
                let code_str = serde_json::to_value(&err.code)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_else(|| format!("{:?}", err.code));
                crate::ipc::debug::log_native_switch_debug(serde_json::json!({
                    "event": "terminal.surface.input.stage.backend_write",
                    "details": {
                        "operationId": op_id,
                        "sessionId": session_id,
                        "durationMs": duration_ms,
                        "success": false,
                        "errorCode": Some(crate::ipc::debug::normalize_error_code(&code_str)),
                    }
                }));
            }
        }
    }
    // Task 3 (local-split-qa): settle with a FRESH real collector snapshot
    // plus actual stage-progress evidence. The verdict is never forced - an
    // Unknown recovery reports evidenceMissing with the missing-field list.
    #[cfg(feature = "local-split-qa")]
    if let Some(channel) = crate::ipc::qa_barrier::active_channel() {
        crate::ipc::qa_barrier::settle_backend_write_barrier(
            &channel,
            state,
            session_id,
            request_id.as_deref(),
            qa_write_release_outcome,
            write_result.is_ok(),
            duration_ms,
        )
        .await;
    }
    write_result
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
    ferryx_native_terminal_host::ipc_native_terminal::native_terminal_clipboard_content(window).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tauri::Manager;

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

    #[tokio::test]
    async fn pane_liveness_diagnostics_prearmed_producer_write_barrier() {
        let app = tauri::test::mock_builder()
            .manage(NativeTerminalSurfaceHostState::default())
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let state = app.state::<NativeTerminalSurfaceHostState>();

        // Attach an active session to surface host state so encode_attached_input succeeds
        // and establishes a real blocked producer on the write barrier.
        let (_output_tx, messages) = tokio::sync::mpsc::channel(1);
        let stream_task = tokio::spawn(std::future::pending());
        state
            .attach_daemon_attachment_with_bounds::<tauri::AppHandle<tauri::test::MockRuntime>>(
                "session-test-barrier",
                crate::daemon::DaemonAttachment {
                    session_id: "session-test-barrier".into(),
                    epoch: 1,
                    start_sequence: Some(1),
                    end_sequence: Some(1),
                    gap: None,
                    history: bytes::Bytes::new(),
                    history_segments: Vec::new(),
                    pty_cols: Some(80),
                    pty_rows: Some(24),
                    remote_generation: None,
                    vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
                    messages,
                    stream_task,
                },
                Some(app.handle().clone()),
                None,
            )
            .unwrap();

        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let input = NativeTerminalInput::Text {
            text: "test input".into(),
        };

        let recorded_entries = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink_entries = std::sync::Arc::clone(&recorded_entries);

        let _sink_guard =
            crate::ipc::debug::set_scoped_sink_for_operation("req-barrier-1", move |entry| {
                if entry.event.starts_with("terminal.surface.input.stage.") {
                    sink_entries.lock().unwrap().push(entry.clone());
                }
            });

        let write_fut = send_native_terminal_input_with_stage_logging(
            app.handle(),
            &state,
            "session-test-barrier",
            &input,
            Some(1),
            Some("req-barrier-1".into()),
            |_bytes| async move {
                let _ = started_tx.send(());
                let _ = release_rx.await;
                Ok(())
            },
        );

        tokio::pin!(write_fut);

        tokio::select! {
            _ = &mut write_fut => panic!("write_fut completed before release"),
            res = started_rx => {
                assert!(res.is_ok(), "writer entered write_op and signaled barrier");
                let entries = recorded_entries.lock().unwrap();
                assert_eq!(entries.len(), 1, "backend_write_start must be emitted before write_op");
                assert_eq!(entries[0].event, "terminal.surface.input.stage.backend_write_start");
                assert_eq!(entries[0].details.get("operationId").and_then(|v| v.as_str()), Some("req-barrier-1"));
                assert_eq!(entries[0].details.get("sessionId").and_then(|v| v.as_str()), Some("session-test-barrier"));
                drop(entries);
                let _ = release_tx.send(());
            }
        }

        let result = write_fut.await;
        assert!(
            result.is_ok(),
            "production write pipeline settled successfully"
        );

        let entries = recorded_entries.lock().unwrap();
        assert_eq!(
            entries.len(),
            2,
            "both backend_write_start and backend_write must be emitted"
        );
        assert_eq!(
            entries[1].event,
            "terminal.surface.input.stage.backend_write"
        );
        assert_eq!(
            entries[1]
                .details
                .get("operationId")
                .and_then(|v| v.as_str()),
            Some("req-barrier-1")
        );
        assert_eq!(
            entries[1].details.get("success").and_then(|v| v.as_bool()),
            Some(true)
        );

        state.teardown();
    }

    // Task 3 (local-split-qa): the private barrier channel drives the REAL
    // write-stage producer through the production pipeline, without windows.
    #[cfg(feature = "local-split-qa")]
    mod qa_barrier_writer_tests {
        use super::*;
        use crate::ipc::qa_barrier::{
            active_channel, deactivate, install, QaBarrierChannel, PRODUCER_ID, WRITE_BARRIER,
        };

        const RUN_ID: &str = "qa-run-writer";
        const OPERATION_ID: &str = "qa-op-writer";

        struct ChannelGuard;
        impl Drop for ChannelGuard {
            fn drop(&mut self) {
                deactivate();
            }
        }

        fn arm_backend_write(dir: &std::path::Path) {
            std::fs::write(
                dir.join(format!("{WRITE_BARRIER}.arm.json")),
                serde_json::to_string(&serde_json::json!({
                    "name": WRITE_BARRIER,
                    "runId": RUN_ID,
                    "operationId": OPERATION_ID,
                    "deadlineMs": 5_000,
                }))
                .unwrap(),
            )
            .unwrap();
        }

        fn release_backend_write(dir: &std::path::Path) {
            std::fs::write(
                dir.join(format!("{WRITE_BARRIER}.release.json")),
                serde_json::to_string(&serde_json::json!({
                    "name": WRITE_BARRIER,
                    "runId": RUN_ID,
                    "operationId": OPERATION_ID,
                    "releasedAt": "2026-10-03T00:00:01.000Z",
                }))
                .unwrap(),
            )
            .unwrap();
        }

        #[tokio::test(start_paused = true)]
        async fn real_write_stage_holds_and_recovers_through_private_barrier() {
            let root = tempfile::tempdir().unwrap();
            let dir = root.path().join("barriers");
            std::fs::create_dir_all(&dir).unwrap();
            // The runner arms BEFORE launch: startup scan must ack it.
            arm_backend_write(&dir);
            install(QaBarrierChannel::new(dir.clone(), RUN_ID.to_string()));
            let channel = active_channel().expect("channel installed");
            let _guard = ChannelGuard;
            let (acked, rejected) = channel.scan_and_ack_arms();
            assert_eq!(acked, vec![WRITE_BARRIER.to_string()]);
            assert!(rejected.is_empty());

            // Prearm exact event subscribers BEFORE driving the write pipeline
            let mut held_rx = channel.subscribe_held();
            let mut receipt_rx = channel.subscribe_receipts();

            let app = tauri::test::mock_builder()
                .manage(NativeTerminalSurfaceHostState::default())
                .build(tauri::test::mock_context(tauri::test::noop_assets()))
                .unwrap();
            let state = app.state::<NativeTerminalSurfaceHostState>();
            let (_output_tx, messages) = tokio::sync::mpsc::channel(1);
            let stream_task = tokio::spawn(std::future::pending());
            state
                .attach_daemon_attachment_with_bounds::<tauri::AppHandle<tauri::test::MockRuntime>>(
                    "session-qa-writer",
                    crate::daemon::DaemonAttachment {
                        session_id: "session-qa-writer".into(),
                        epoch: 1,
                        start_sequence: Some(1),
                        end_sequence: Some(1),
                        gap: None,
                        history: bytes::Bytes::new(),
                        history_segments: Vec::new(),
                        pty_cols: Some(80),
                        pty_rows: Some(24),
                        remote_generation: None,
                        vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
                        messages,
                        stream_task,
                    },
                    Some(app.handle().clone()),
                    None,
                )
                .unwrap();

            let input = NativeTerminalInput::Text {
                text: "qa probe".into(),
            };
            let write_fut = send_native_terminal_input_with_stage_logging(
                &app.handle(),
                &state,
                "session-qa-writer",
                &input,
                Some(1),
                Some(OPERATION_ID.into()),
                |_bytes| async { Ok(()) },
            );
            tokio::pin!(write_fut);

            // Await prearmed exact held event from the REAL parked producer
            let held_event = tokio::select! {
                event = QaBarrierChannel::await_held_event(&mut held_rx, WRITE_BARRIER) => event,
                _ = &mut write_fut => panic!("write settled before held event"),
            };
            let held = held_event.payload;
            assert_eq!(held["runId"], serde_json::json!(RUN_ID));
            assert_eq!(held["operationId"], serde_json::json!(OPERATION_ID));
            assert_eq!(held["producer"], serde_json::json!(PRODUCER_ID));
            assert!(held["producerPid"].as_u64().is_some());
            assert_eq!(held["sessionId"], serde_json::json!("session-qa-writer"));
            assert_eq!(
                held["classifierVerdict"],
                serde_json::json!("BlockedInIpcWrite")
            );
            assert!(
                held["writePendingMs"].as_u64().unwrap() > 250,
                "held verdict must rest on measured pending age past the classifier threshold"
            );
            assert!(dir.join(format!("{WRITE_BARRIER}.held.json")).exists());

            // Await prearmed exact receipt event (line 1: held)
            let held_receipt = tokio::select! {
                receipt = QaBarrierChannel::await_receipt_event(&mut receipt_rx, WRITE_BARRIER, 1) => receipt,
                _ = &mut write_fut => panic!("write settled before held receipt"),
            };
            assert_eq!(
                held_receipt["classifierVerdict"],
                serde_json::json!("BlockedInIpcWrite")
            );
            assert_eq!(held_receipt["operationId"], serde_json::json!(OPERATION_ID));
            assert!(held_receipt["snapshot"]["writePendingMs"].as_u64().unwrap() > 250);

            // The write stays parked until the correlated release.
            tokio::select! {
                _ = &mut write_fut => panic!("write settled before release"),
                _ = tokio::time::sleep(std::time::Duration::from_millis(500)) => {}
            }
            release_backend_write(&dir);
            write_fut.await.expect("production write pipeline settled");

            // Await prearmed exact receipt event (line 2: settled)
            // Recovery receipt: fresh truthful classification plus actual
            // stage-progress evidence; Idle is never forced.
            let settled =
                QaBarrierChannel::await_receipt_event(&mut receipt_rx, WRITE_BARRIER, 2).await;
            assert_eq!(settled["stage"], serde_json::json!("backend_write_settled"));
            assert_eq!(
                settled["stageProgress"]["backendWriteCompleted"],
                serde_json::json!(true)
            );
            assert_eq!(settled["stageProgress"]["success"], serde_json::json!(true));
            assert_eq!(
                settled["stageProgress"]["releaseOutcome"],
                serde_json::json!("released")
            );
            let verdict = settled["classifierVerdict"].as_str().unwrap();
            match verdict {
                "Idle" => assert_eq!(settled["evidenceMissing"], serde_json::json!(false)),
                "Unknown" => {
                    assert_eq!(settled["evidenceMissing"], serde_json::json!(true));
                    assert!(!settled["evidenceMissingFields"]
                        .as_array()
                        .unwrap()
                        .is_empty());
                }
                other => panic!("unexpected recovery verdict {other}"),
            }

            state.teardown();
        }

        #[tokio::test(start_paused = true)]
        async fn wrong_operation_request_id_never_holds_the_barrier() {
            let root = tempfile::tempdir().unwrap();
            let dir = root.path().join("barriers");
            std::fs::create_dir_all(&dir).unwrap();
            arm_backend_write(&dir);
            install(QaBarrierChannel::new(dir.clone(), RUN_ID.to_string()));
            let channel = active_channel().expect("channel installed");
            let _guard = ChannelGuard;
            channel.scan_and_ack_arms();

            let app = tauri::test::mock_builder()
                .manage(NativeTerminalSurfaceHostState::default())
                .build(tauri::test::mock_context(tauri::test::noop_assets()))
                .unwrap();
            let state = app.state::<NativeTerminalSurfaceHostState>();
            let (_output_tx, messages) = tokio::sync::mpsc::channel(1);
            let stream_task = tokio::spawn(std::future::pending());
            state
                .attach_daemon_attachment_with_bounds::<tauri::AppHandle<tauri::test::MockRuntime>>(
                    "session-qa-wrong-op",
                    crate::daemon::DaemonAttachment {
                        session_id: "session-qa-wrong-op".into(),
                        epoch: 1,
                        start_sequence: Some(1),
                        end_sequence: Some(1),
                        gap: None,
                        history: bytes::Bytes::new(),
                        history_segments: Vec::new(),
                        pty_cols: Some(80),
                        pty_rows: Some(24),
                        remote_generation: None,
                        vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
                        messages,
                        stream_task,
                    },
                    Some(app.handle().clone()),
                    None,
                )
                .unwrap();
            let input = NativeTerminalInput::Text {
                text: "qa probe".into(),
            };
            // A request id that is NOT the runner's operation nonce must not
            // hold the barrier or fabricate any emission.
            tokio::time::timeout(
                std::time::Duration::from_secs(2),
                send_native_terminal_input_with_stage_logging(
                    &app.handle(),
                    &state,
                    "session-qa-wrong-op",
                    &input,
                    Some(1),
                    Some("req-unrelated".into()),
                    |_bytes| async { Ok(()) },
                ),
            )
            .await
            .expect("unrelated write must not park")
            .expect("unrelated write must succeed");
            assert!(!dir.join(format!("{WRITE_BARRIER}.held.json")).exists());
            assert!(!dir.join(format!("{WRITE_BARRIER}.receipt.jsonl")).exists());
            state.teardown();
        }

        #[tokio::test]
        async fn no_channel_installed_write_pipeline_is_unchanged() {
            deactivate();
            let root = tempfile::tempdir().unwrap();
            let untouched = root.path().join("would-be-barriers");
            std::fs::create_dir_all(&untouched).unwrap();

            let app = tauri::test::mock_builder()
                .manage(NativeTerminalSurfaceHostState::default())
                .build(tauri::test::mock_context(tauri::test::noop_assets()))
                .unwrap();
            let state = app.state::<NativeTerminalSurfaceHostState>();
            let (_output_tx, messages) = tokio::sync::mpsc::channel(1);
            let stream_task = tokio::spawn(std::future::pending());
            state
                .attach_daemon_attachment_with_bounds::<tauri::AppHandle<tauri::test::MockRuntime>>(
                    "session-qa-no-channel",
                    crate::daemon::DaemonAttachment {
                        session_id: "session-qa-no-channel".into(),
                        epoch: 1,
                        start_sequence: Some(1),
                        end_sequence: Some(1),
                        gap: None,
                        history: bytes::Bytes::new(),
                        history_segments: Vec::new(),
                        pty_cols: Some(80),
                        pty_rows: Some(24),
                        remote_generation: None,
                        vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
                        messages,
                        stream_task,
                    },
                    Some(app.handle().clone()),
                    None,
                )
                .unwrap();
            let input = NativeTerminalInput::Text {
                text: "qa probe".into(),
            };
            send_native_terminal_input_with_stage_logging(
                &app.handle(),
                &state,
                "session-qa-no-channel",
                &input,
                Some(1),
                Some(OPERATION_ID.into()),
                |_bytes| async { Ok(()) },
            )
            .await
            .expect("write pipeline without the QA channel must behave as today");
            assert!(
                std::fs::read_dir(&untouched).unwrap().next().is_none(),
                "no QA control/receipt file may be written without the channel"
            );
            state.teardown();
        }
    }
}
