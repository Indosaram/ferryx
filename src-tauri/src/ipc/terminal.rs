// allow: SIZE_OK — IPC module bundling desktop terminal commands, output batching, and pump tests
#[cfg(feature = "desktop")]
use crate::daemon::client::DaemonAttachment;
#[cfg(any(
    feature = "desktop",
    all(feature = "local-split-qa", feature = "native-terminal")
))]
use crate::daemon::client::DaemonClient;
#[cfg(feature = "desktop")]
use crate::daemon::protocol::{DaemonStreamMessage, TerminalStartup};
#[cfg(feature = "desktop")]
use crate::ipc::{run_blocking, IpcError, IpcErrorCode};
#[cfg(feature = "desktop")]
use crate::worktree::WorkspaceRegistry;
#[cfg(feature = "desktop")]
use base64::{engine::general_purpose::STANDARD, Engine as _};
use parking_lot::Mutex;
use std::collections::HashMap;
#[cfg(any(
    feature = "desktop",
    all(feature = "local-split-qa", feature = "native-terminal")
))]
use std::sync::Arc;
#[cfg(feature = "desktop")]
use std::time::Duration;
#[cfg(feature = "desktop")]
use tauri::ipc::{Channel, Response};
#[cfg(feature = "desktop")]
use tauri::{AppHandle, Emitter, Manager, Runtime, State};

pub use ferryx_core::framing::{
    encode_terminal_output_frame, TerminalReplayGapFields, TERMINAL_OUTPUT_FRAME_FIXED_BYTES,
    TERMINAL_OUTPUT_FRAME_GAP_BYTES, TERMINAL_OUTPUT_FRAME_HAS_DAEMON_EPOCH,
    TERMINAL_OUTPUT_FRAME_HAS_GAP, TERMINAL_OUTPUT_FRAME_HAS_SEQUENCE,
    TERMINAL_OUTPUT_FRAME_VERSION, TERMINAL_OUTPUT_FRAME_VERSION_V2,
};
pub(crate) use ferryx_daemon_client::ipc::terminal::remote_control_result;
pub use ferryx_daemon_client::ipc::terminal::SpawnTerminalRequest;
pub use ferryx_foundation::util::process_cwd;
#[allow(unused_imports)]
pub(crate) use ferryx_paired_host_runtime::client_error_map::map_client_error;
#[allow(unused_imports)]
pub(crate) use ferryx_terminal_runtime::ipc_terminal::{
    apply_recovered_paired_workspace_id, effective_paired_repo_root, get_terminal_cwd,
    infer_worktree_slug, inherited_split_cwd, is_paired_remote_absolute_path,
    is_plausible_absolute_cwd, is_plausible_session_cwd_text, is_retryable_paired_transport_error,
    is_usable_terminal_cwd, is_windows_remote_path, list_terminal_sessions,
    map_remote_agent_launch_error, paired_remote_startup, paired_resume_startup,
    paired_spawn_epoch, paired_spawn_needs_preflight_projects, profile_shell_startup,
    qa_pinned_shell, register_pending_create, require_agent_launch, require_setup_command,
    require_shell_env, require_terminal_continue, resolve_paired_spawn_target, resolve_spawn_cwd,
    select_requested_cwd, send_paired_create_session, should_attempt_paired_workspace_recovery,
    should_reconcile_create_error, spawn_dimension, spawn_epoch, split_stage_deadline,
    split_wire_epoch, strip_paired_remote_prefix, terminal_agent_launch_to_machine_startup,
    DEFAULT_SPAWN_COLS, DEFAULT_SPAWN_ROWS,
};
pub use ferryx_terminal_runtime::ipc_terminal::{
    cancel_pending_create, clear_exhausted_cleanups_for_test, clear_pending_cleanups_for_test,
    clear_pending_creates_for_test, execute_cleanup_close, get_cached_cwd, get_exhausted_cleanups,
    get_pending_cleanups, get_pending_create, get_pending_creates, invalidate_cached_cwd,
    reap_cleanup_unknowns, reconcile_ambiguous_create, start_cleanup_reaper,
    start_pending_create_reaper, update_cached_cwd, AttachTerminalResponse, CleanupOutcome,
    CleanupRecord, PendingCreateRecord, PendingCreateStatus, SpawnTerminalBatchEntry,
    SpawnTerminalBatchRequest, SpawnTerminalResponse, TerminalCellMetricsResponse,
    TerminalCwdResponse, TerminalLifecyclePayload, TerminalLifecycleState, TerminalReplayGap,
    TerminalSessionInventory, TerminalSessionSummary, TerminalSignalRequest,
    TERMINAL_LIFECYCLE_EVENT,
};

#[cfg(feature = "desktop")]
const BATCH_FLUSH_INTERVAL: Duration = Duration::from_millis(10);
#[cfg(feature = "desktop")]
const BATCH_MAX_BYTES: usize = 32 * 1024;
#[cfg(feature = "desktop")]
static TERMINAL_OUTPUT_CHANNEL: Mutex<Option<Channel<Response>>> = Mutex::new(None);

struct PumpHandle {
    token: PumpToken,
    task: tokio::task::JoinHandle<()>,
    stream_task: tokio::task::JoinHandle<()>,
    /// The daemon was asked for a control-only stream: exit, status, gaps and agent state, no bytes.
    #[cfg(feature = "desktop")]
    control_only: bool,
    /// History end the attach answered with. A control-only stream never advances past it, so it
    /// is the cursor an output listener resumes from when the pump switches to carrying bytes.
    #[cfg(feature = "desktop")]
    resume_after: Option<u64>,
}

/// Sessions a JS output listener consumes (compatibility panes, transports). Only these get a
/// byte-carrying managed pump; a native pane renders from its own surface attach, so its managed
/// pump only delivers exit, status and gap events.
#[cfg(feature = "desktop")]
static OUTPUT_LISTENERS: Mutex<Option<std::collections::HashSet<String>>> = Mutex::new(None);

#[cfg(feature = "desktop")]
fn session_wants_output(session_id: &str) -> bool {
    OUTPUT_LISTENERS
        .lock()
        .as_ref()
        .is_some_and(|set| set.contains(session_id))
}

/// The running managed pump's mode and resume cursor, if the session has one.
#[cfg(feature = "desktop")]
fn managed_pump_mode(session_id: &str) -> Option<(bool, Option<u64>)> {
    ACTIVE_PUMPS
        .lock()
        .as_ref()
        .and_then(|map| map.get(session_id))
        .map(|pump| (pump.control_only, pump.resume_after))
}

/// Whether the managed pump for this session should ask the daemon for a control-only stream.
/// A daemon without [`crate::daemon::protocol::CONTROL_STREAM_CAPABILITY`] keeps the byte pump.
#[cfg(feature = "desktop")]
async fn managed_pump_control_only(daemon_client: &DaemonClient, session_id: &str) -> bool {
    !session_wants_output(session_id) && daemon_client.supports_control_stream().await
}

static ACTIVE_PUMPS: Mutex<Option<HashMap<String, PumpHandle>>> = Mutex::new(None);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PumpToken(u64);
static NEXT_PUMP_TOKEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
static PUMP_BINDINGS: Mutex<Option<HashMap<String, PumpToken>>> = Mutex::new(None);

/// Validates a pump token without holding `PUMP_BINDINGS` across the batch drain, frame encoding,
/// `TERMINAL_OUTPUT_CHANNEL`, or `app.emit`. Those can take milliseconds, and every other pump,
/// attach and stop would queue behind them on one global mutex.
#[cfg(feature = "desktop")]
fn pump_binding_is_current(session_id: &str, token: PumpToken) -> bool {
    let bindings = PUMP_BINDINGS.lock();
    bindings
        .as_ref()
        .and_then(|map| map.get(session_id))
        .copied()
        == Some(token)
}

pub fn reserve_managed_pump(session_id: &str) -> PumpToken {
    let mut pumps = ACTIVE_PUMPS.lock();
    let mut bindings = PUMP_BINDINGS.lock();
    let token = PumpToken(NEXT_PUMP_TOKEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
    bindings
        .get_or_insert_with(HashMap::new)
        .insert(session_id.into(), token);
    if let Some(previous) = pumps.as_mut().and_then(|map| map.remove(session_id)) {
        previous.task.abort();
        previous.stream_task.abort();
    }
    token
}

pub fn stop_managed_pump_token(session_id: &str, token: PumpToken) {
    let mut pumps = ACTIVE_PUMPS.lock();
    let mut bindings = PUMP_BINDINGS.lock();
    if bindings
        .as_ref()
        .and_then(|map| map.get(session_id))
        .copied()
        != Some(token)
    {
        return;
    }
    bindings.as_mut().map(|map| map.remove(session_id));
    if let Some(pump) = pumps.as_mut().and_then(|map| map.remove(session_id)) {
        pump.task.abort();
        pump.stream_task.abort();
    }
}

pub fn stop_managed_pump(session_id: &str) {
    let mut guard = ACTIVE_PUMPS.lock();
    if let Some(bindings) = PUMP_BINDINGS.lock().as_mut() {
        bindings.remove(session_id);
    }
    if let Some(map) = guard.as_mut() {
        if let Some(pump) = map.remove(session_id) {
            pump.task.abort();
            pump.stream_task.abort();
        }
    }
    crate::terminal::metrics::clear_pending_batch_read(session_id);
}

#[cfg(feature = "desktop")]
pub fn start_managed_pump<R: Runtime>(
    session_id: String,
    app_handle: AppHandle<R>,
    attachment: DaemonAttachment,
    control_only: bool,
) {
    let token = reserve_managed_pump(&session_id);
    start_managed_pump_token(session_id, app_handle, attachment, token, control_only);
}

/// Brings the session's managed pump in line with its output listeners: a byte-carrying stream
/// while a JS listener consumes output, a control-only stream otherwise. A session without a pump
/// is left alone; its next attach picks the mode. On failure the current pump keeps running.
#[cfg(feature = "desktop")]
async fn reconcile_managed_pump<R: Runtime>(
    app: &AppHandle<R>,
    daemon_client: &DaemonClient,
    session_id: &str,
) -> Result<(), IpcError> {
    let wants_output = session_wants_output(session_id);
    let Some((control_only, resume_after)) = managed_pump_mode(session_id) else {
        return Ok(());
    };
    if wants_output != control_only {
        return Ok(());
    }
    if !wants_output && !daemon_client.supports_control_stream().await {
        return Ok(());
    }
    let attachment = daemon_client
        .attach_stream(
            session_id,
            if wants_output { resume_after } else { None },
            !wants_output,
        )
        .await?;
    let token = reserve_managed_pump(session_id);
    if wants_output {
        // The control-only stream never delivered the bytes after `resume_after`; hand them to the
        // listener before the live stream continues from the end of this history.
        let epoch = attachment.epoch;
        if let Some(gap) = attachment.gap.as_ref() {
            emit_terminal_replay_gap(
                session_id,
                TerminalReplayGapParams {
                    requested_after_sequence: gap.requested_after_sequence,
                    available_from_sequence: gap.available_from_sequence,
                    start_sequence: attachment.start_sequence,
                    end_sequence: attachment.end_sequence,
                    history: &attachment.history,
                },
                Some(&epoch.to_string()),
            );
        } else {
            let mut history = attachment.history.to_vec();
            flush_terminal_output(
                session_id,
                &mut history,
                attachment.end_sequence,
                Some(epoch),
            );
        }
    }
    start_managed_pump_token(
        session_id.to_owned(),
        app.clone(),
        attachment,
        token,
        !wants_output,
    );
    Ok(())
}

/// Registers whether a JS output listener consumes this session's bytes and switches its managed
/// pump between a byte-carrying and a control-only daemon stream accordingly.
#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_terminal_output_listen<R: Runtime>(
    app: AppHandle<R>,
    daemon_client: State<'_, Arc<DaemonClient>>,
    session_id: String,
    listening: bool,
) -> Result<(), IpcError> {
    {
        let mut listeners = OUTPUT_LISTENERS.lock();
        let set = listeners.get_or_insert_with(Default::default);
        if listening {
            set.insert(session_id.clone());
        } else {
            set.remove(&session_id);
        }
    }
    reconcile_managed_pump(&app, &daemon_client, &session_id).await
}

#[cfg(feature = "desktop")]
pub fn start_managed_pump_token<R: Runtime>(
    session_id: String,
    app_handle: AppHandle<R>,
    attachment: DaemonAttachment,
    token: PumpToken,
    control_only: bool,
) {
    let mut guard = ACTIVE_PUMPS.lock();
    let bindings = PUMP_BINDINGS.lock();
    if bindings
        .as_ref()
        .and_then(|map| map.get(&session_id))
        .copied()
        != Some(token)
    {
        attachment.stream_task.abort();
        return;
    }
    drop(bindings);
    let map = guard.get_or_insert_with(HashMap::new);

    if let Some(old_pump) = map.remove(&session_id) {
        old_pump.task.abort();
        old_pump.stream_task.abort();
    }
    crate::terminal::metrics::clear_pending_batch_read(&session_id);

    let stream_task = attachment.stream_task;
    let epoch = attachment.epoch;
    let resume_after = attachment.end_sequence;
    let mut messages = attachment.messages;
    let session_id_clone = session_id.clone();
    let app = app_handle.clone();

    let task = ferryx_foundation::task::spawn(async move {
        let epoch_str = epoch.to_string();
        let mut buffer = Vec::with_capacity(BATCH_MAX_BYTES);
        let mut last_seq: Option<u64> = None;
        // One per stream task: a new pump (reattach) always emits its first remote status.
        let mut remote_status = crate::terminal::remote_status_key::RemoteStatusDedup::default();
        // Fixed per batch: armed when the batch receives its first bytes, never pushed out by
        // later messages, so a steady trickle cannot postpone the 10 ms flush.
        let mut flush_deadline = tokio::time::Instant::now();
        // A small first chunk after an idle period (typically one keystroke's echo) is flushed at
        // once instead of waiting out the batch window; bursts still coalesce on the 10 ms / 32 KB rule.
        const IDLE_FLUSH_MAX_BYTES: usize = 1024;

        loop {
            let (next, idle_wake) = if buffer.is_empty() {
                let idle_since = tokio::time::Instant::now();
                let msg = messages.recv().await;
                let now = tokio::time::Instant::now();
                flush_deadline = now + BATCH_FLUSH_INTERVAL;
                (msg, now.duration_since(idle_since) >= BATCH_FLUSH_INTERVAL)
            } else {
                let msg = tokio::select! {
                    msg = messages.recv() => msg,
                    _ = tokio::time::sleep_until(flush_deadline) => {
                        if !pump_binding_is_current(&session_id_clone, token) {
                            return;
                        }
                        flush_terminal_output(
                            &session_id_clone,
                            &mut buffer,
                            last_seq.take(),
                            Some(epoch),
                        );
                        continue;
                    }
                };
                (msg, false)
            };

            if !pump_binding_is_current(&session_id_clone, token) {
                return;
            }
            match next {
                Some(DaemonStreamMessage::Output {
                    sequence,
                    data,
                    metrics_read_unix_micros,
                    ..
                }) => {
                    crate::terminal::metrics::note_batch_read_timestamp(
                        &session_id_clone,
                        metrics_read_unix_micros,
                    );
                    buffer.extend_from_slice(&data);
                    last_seq = Some(sequence);
                    while buffer.len() < BATCH_MAX_BYTES {
                        match messages.try_recv() {
                            Ok(DaemonStreamMessage::Output {
                                sequence,
                                data,
                                metrics_read_unix_micros,
                                ..
                            }) => {
                                crate::terminal::metrics::note_batch_read_timestamp(
                                    &session_id_clone,
                                    metrics_read_unix_micros,
                                );
                                buffer.extend_from_slice(&data);
                                last_seq = Some(sequence);
                            }
                            Ok(DaemonStreamMessage::Lagged {
                                requested_after_sequence,
                                available_from_sequence,
                                start_sequence,
                                end_sequence,
                                history,
                                ..
                            }) => {
                                flush_terminal_output(
                                    &session_id_clone,
                                    &mut buffer,
                                    last_seq.take(),
                                    Some(epoch),
                                );
                                emit_terminal_replay_gap(
                                    &session_id_clone,
                                    TerminalReplayGapParams {
                                        requested_after_sequence,
                                        available_from_sequence,
                                        start_sequence,
                                        end_sequence,
                                        history: &history,
                                    },
                                    Some(&epoch_str),
                                );
                            }
                            Ok(DaemonStreamMessage::Gap {
                                requested_after_sequence,
                                available_from_sequence,
                                ..
                            }) => {
                                flush_terminal_output(
                                    &session_id_clone,
                                    &mut buffer,
                                    last_seq.take(),
                                    Some(epoch),
                                );
                                emit_terminal_replay_gap(
                                    &session_id_clone,
                                    TerminalReplayGapParams {
                                        requested_after_sequence,
                                        available_from_sequence,
                                        start_sequence: None,
                                        end_sequence: None,
                                        history: &[],
                                    },
                                    Some(&epoch_str),
                                );
                            }
                            Ok(DaemonStreamMessage::RemoteStatus {
                                state,
                                generation,
                                failure,
                                replay_gap,
                                descriptor,
                                ..
                            }) => {
                                let key =
                                    crate::terminal::remote_status_key::RemoteStatusKey::from_parts(
                                        &state,
                                        generation,
                                        &failure,
                                        &replay_gap,
                                        &descriptor,
                                    );
                                if remote_status.should_emit(&session_id_clone, key) {
                                    let payload = serde_json::json!({"sessionId":session_id_clone,"state":state,"generation":generation,"failure":failure,"replayGap":replay_gap,"descriptor":descriptor});
                                    crate::ipc::debug::record_webview_emit(
                                        "terminal_remote_status",
                                        &payload,
                                    );
                                    let _ = app.emit("terminal_remote_status", payload);
                                }
                            }
                            Ok(DaemonStreamMessage::AgentState { .. })
                            | Ok(DaemonStreamMessage::AgentScreen { .. })
                            | Ok(DaemonStreamMessage::DagRunUpdated { .. })
                            | Ok(DaemonStreamMessage::DagInventory { .. })
                            | Ok(DaemonStreamMessage::Mail { .. }) => {}
                            Ok(DaemonStreamMessage::Exit {
                                exit_code,
                                exit_reason,
                                incarnation,
                                ..
                            }) => {
                                flush_terminal_output(
                                    &session_id_clone,
                                    &mut buffer,
                                    last_seq.take(),
                                    Some(epoch),
                                );
                                emit_terminal_exit(
                                    &app,
                                    &session_id_clone,
                                    exit_code,
                                    exit_reason,
                                    incarnation.map(|value| value.into_owned()),
                                    Some(epoch.to_string()),
                                );
                                return;
                            }
                            Err(_) => break,
                        }
                    }
                    // The drain stopped short of the cap only when the channel was momentarily empty.
                    if buffer.len() >= BATCH_MAX_BYTES
                        || (idle_wake && buffer.len() <= IDLE_FLUSH_MAX_BYTES)
                    {
                        flush_terminal_output(
                            &session_id_clone,
                            &mut buffer,
                            last_seq.take(),
                            Some(epoch),
                        );
                    }
                }
                Some(DaemonStreamMessage::Lagged {
                    requested_after_sequence,
                    available_from_sequence,
                    start_sequence,
                    end_sequence,
                    history,
                    ..
                }) => {
                    flush_terminal_output(
                        &session_id_clone,
                        &mut buffer,
                        last_seq.take(),
                        Some(epoch),
                    );
                    emit_terminal_replay_gap(
                        &session_id_clone,
                        TerminalReplayGapParams {
                            requested_after_sequence,
                            available_from_sequence,
                            start_sequence,
                            end_sequence,
                            history: &history,
                        },
                        Some(&epoch_str),
                    );
                }
                Some(DaemonStreamMessage::Gap {
                    requested_after_sequence,
                    available_from_sequence,
                    ..
                }) => {
                    flush_terminal_output(
                        &session_id_clone,
                        &mut buffer,
                        last_seq.take(),
                        Some(epoch),
                    );
                    emit_terminal_replay_gap(
                        &session_id_clone,
                        TerminalReplayGapParams {
                            requested_after_sequence,
                            available_from_sequence,
                            start_sequence: None,
                            end_sequence: None,
                            history: &[],
                        },
                        Some(&epoch_str),
                    );
                }
                Some(DaemonStreamMessage::RemoteStatus {
                    state,
                    generation,
                    failure,
                    replay_gap,
                    descriptor,
                    ..
                }) => {
                    let key = crate::terminal::remote_status_key::RemoteStatusKey::from_parts(
                        &state,
                        generation,
                        &failure,
                        &replay_gap,
                        &descriptor,
                    );
                    if remote_status.should_emit(&session_id_clone, key) {
                        let payload = serde_json::json!({"sessionId":session_id_clone,"state":state,"generation":generation,"failure":failure,"replayGap":replay_gap,"descriptor":descriptor});
                        crate::ipc::debug::record_webview_emit("terminal_remote_status", &payload);
                        let _ = app.emit("terminal_remote_status", payload);
                    }
                }
                Some(DaemonStreamMessage::AgentState { .. })
                | Some(DaemonStreamMessage::AgentScreen { .. })
                | Some(DaemonStreamMessage::DagRunUpdated { .. })
                | Some(DaemonStreamMessage::DagInventory { .. })
                | Some(DaemonStreamMessage::Mail { .. }) => {}
                Some(DaemonStreamMessage::Exit {
                    exit_code,
                    exit_reason,
                    incarnation,
                    ..
                }) => {
                    flush_terminal_output(
                        &session_id_clone,
                        &mut buffer,
                        last_seq.take(),
                        Some(epoch),
                    );
                    emit_terminal_exit(
                        &app,
                        &session_id_clone,
                        exit_code,
                        exit_reason,
                        incarnation.map(|value| value.into_owned()),
                        Some(epoch.to_string()),
                    );
                    break;
                }
                None => break,
            }
        }

        let mut guard = ACTIVE_PUMPS.lock();
        let mut bindings = PUMP_BINDINGS.lock();
        if bindings
            .as_ref()
            .and_then(|map| map.get(&session_id_clone))
            .copied()
            != Some(token)
        {
            return;
        }
        if !buffer.is_empty() {
            flush_terminal_output(&session_id_clone, &mut buffer, last_seq.take(), Some(epoch));
        }
        crate::terminal::metrics::clear_pending_batch_read(&session_id_clone);
        if let Some(map) = bindings.as_mut() {
            map.remove(&session_id_clone);
        }
        drop(bindings);

        if let Some(map) = guard.as_mut() {
            if map
                .get(&session_id_clone)
                .is_some_and(|pump| pump.token == token)
            {
                map.remove(&session_id_clone);
            }
        }
        drop(guard);
        drop(messages);
    });

    map.insert(
        session_id,
        PumpHandle {
            token,
            task,
            stream_task,
            control_only,
            resume_after,
        },
    );
}

#[cfg(feature = "native-terminal")]
fn terminal_cell_metrics_for_scale(scale_factor: f64) -> TerminalCellMetricsResponse {
    let metrics = crate::native_terminal::renderer::font_manager::derived_cell_metrics_for_scale(
        scale_factor,
    );
    TerminalCellMetricsResponse {
        width_px: metrics.width_px,
        height_px: metrics.height_px,
    }
}

#[cfg(all(feature = "desktop", feature = "native-terminal"))]
#[tauri::command]
pub async fn cmd_terminal_cell_metrics(
    scale_factor: f64,
) -> Result<TerminalCellMetricsResponse, IpcError> {
    // The font manager may load terminal preferences, import the Ghostty config and build the
    // font system on first use; keep that off the main thread.
    run_blocking(move || Ok(terminal_cell_metrics_for_scale(scale_factor))).await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub fn cmd_terminal_output_channel(channel: Channel<Response>) {
    *TERMINAL_OUTPUT_CHANNEL.lock() = Some(channel);
}

#[cfg(feature = "desktop")]
fn flush_terminal_output(
    session_id: &str,
    buffer: &mut Vec<u8>,
    sequence: Option<u64>,
    daemon_epoch: Option<u64>,
) -> bool {
    if buffer.is_empty() {
        return true;
    }

    // A single large burst can leave a multi-megabyte allocation parked for the session's whole
    // lifetime. Give the memory back once the buffer has grown well past a normal batch.
    fn shrink_oversized_buffer(buffer: &mut Vec<u8>) {
        if buffer.capacity() > BATCH_MAX_BYTES * 4 {
            buffer.shrink_to(BATCH_MAX_BYTES);
        }
    }

    let channel = TERMINAL_OUTPUT_CHANNEL.lock().clone();
    if let Some(channel) = channel {
        if let Some(frame) =
            encode_terminal_output_frame(session_id, buffer, sequence, daemon_epoch, None)
        {
            match channel.send(Response::new(frame)) {
                Ok(()) => {
                    crate::terminal::metrics::record_channel_send_for_session(session_id);
                    buffer.clear();
                    shrink_oversized_buffer(buffer);
                    return true;
                }
                Err(error) => {
                    tracing::debug!("Failed to send terminal output channel frame: {error}");
                    let mut guard = TERMINAL_OUTPUT_CHANNEL.lock();
                    if guard
                        .as_ref()
                        .is_some_and(|current| current.id() == channel.id())
                    {
                        *guard = None;
                    }
                }
            }
        }
    }

    // Bytes only reach JS through the registered binary channel. A session is streamed here only
    // while a JS listener asked for its output (`cmd_terminal_output_listen`), and that listener
    // registers the channel first, so a missing channel means nobody can consume these bytes.
    buffer.clear();
    shrink_oversized_buffer(buffer);
    crate::terminal::metrics::clear_pending_batch_read(session_id);
    false
}

#[cfg(feature = "desktop")]
struct TerminalReplayGapParams<'a> {
    requested_after_sequence: u64,
    available_from_sequence: u64,
    start_sequence: Option<u64>,
    end_sequence: Option<u64>,
    history: &'a [u8],
}

#[cfg(feature = "desktop")]
fn emit_terminal_replay_gap(
    session_id: &str,
    gap: TerminalReplayGapParams<'_>,
    daemon_epoch: Option<&str>,
) -> bool {
    let TerminalReplayGapParams {
        requested_after_sequence,
        available_from_sequence,
        start_sequence,
        end_sequence,
        history,
    } = gap;
    let channel = TERMINAL_OUTPUT_CHANNEL.lock().clone();
    if let Some(channel) = channel {
        let epoch_u64 = daemon_epoch.and_then(|s| s.parse::<u64>().ok());
        let gap_fields = TerminalReplayGapFields {
            requested_after_sequence,
            available_from_sequence,
            start_sequence: start_sequence.unwrap_or_default(),
            end_sequence: end_sequence.unwrap_or_default(),
        };
        if let Some(frame) = encode_terminal_output_frame(
            session_id,
            history,
            end_sequence,
            epoch_u64,
            Some(gap_fields),
        ) {
            match channel.send(Response::new(frame)) {
                Ok(()) => {
                    crate::terminal::metrics::record_channel_send_for_session(session_id);
                    return true;
                }
                Err(error) => {
                    tracing::debug!("Failed to send terminal replay gap channel frame: {error}");
                    let mut guard = TERMINAL_OUTPUT_CHANNEL.lock();
                    if guard
                        .as_ref()
                        .is_some_and(|current| current.id() == channel.id())
                    {
                        *guard = None;
                    }
                }
            }
        }
    }

    // Like output, a gap only matters to a JS output listener, which reaches it on the channel.
    false
}

#[cfg(feature = "desktop")]
fn emit_terminal_exit<R: Runtime>(
    app: &AppHandle<R>,
    session_id: &str,
    exit_code: Option<i32>,
    exit_reason: Option<crate::terminal::ExitReason>,
    incarnation: Option<String>,
    daemon_epoch: Option<String>,
) {
    let _ = app.emit(
        TERMINAL_LIFECYCLE_EVENT,
        TerminalLifecyclePayload {
            session_id: session_id.to_string(),
            state: TerminalLifecycleState::Exited,
            exit_code,
            exit_reason,
            reason: None,
            incarnation,
            daemon_epoch,
        },
    );
}

/// Boot entry for the GUI-lane QA watchers (cancel acknowledgement and the real
/// handover trigger). Does nothing without the runner's private barrier env.
#[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
pub fn start_qa_split_watchers(daemon_client: Arc<DaemonClient>) {
    // The caller is the app's main thread, which is outside the runtime the watchers spawn on.
    let runtime = tauri::async_runtime::handle();
    let _entered = runtime.inner().enter();
    ferryx_daemon::daemon::qa_split_producers::start_watchers(daemon_client);
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_terminal_spawn_operation(
    daemon_client: State<'_, Arc<DaemonClient>>,
    registry: State<'_, WorkspaceRegistry>,
    request: crate::daemon::protocol::SplitOperationRequest,
) -> Result<crate::daemon::protocol::SplitOperationResponse, IpcError> {
    use crate::daemon::protocol::*;
    match request {
        SplitOperationRequest::Prepare {
            request_id,
            request,
            remaining_ms,
        } => {
            let request = *request;
            #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
            eprintln!(
                "FERRYX_QA_SPLIT_OP_RECEIVED: variant=prepare request_id={request_id} workspace_id={}",
                request.workspace_id
            );
            if request_id.trim().is_empty()
                || request.startup.is_some()
                || crate::ssh::projects::is_remote(&request.workspace_id)
                || request.workspace_id.starts_with("daemon:")
            {
                #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
                eprintln!(
                    "FERRYX_QA_SPLIT_OP_REFUSED: request_id={request_id} workspace_id={} blank_request_id={} startup_present={} remote_workspace={} paired_workspace={}",
                    request.workspace_id,
                    request_id.trim().is_empty(),
                    request.startup.is_some(),
                    crate::ssh::projects::is_remote(&request.workspace_id),
                    request.workspace_id.starts_with("daemon:")
                );
                return Err(IpcError::new(
                    IpcErrorCode::InvalidArgument,
                    "Prepare requires a local shell workspace and request identity",
                ));
            }
            // Refuse before anything is prepared: a refusal at the create stage would leave a
            // prepared identity for the caller to reconcile.
            if profile_shell_startup()?.is_some() {
                require_shell_env(daemon_client.supports_shell_env().await)?;
            }
            let deadline = split_stage_deadline(remaining_ms, STAGE_CREATE_OR_STATUS_MAX_MS)?;
            let identity = daemon_client
                .prepare_local_split_until(&request_id, deadline)
                .await?;
            #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
            ferryx_daemon::daemon::qa_split_producers::record_prepared(&identity, &request);
            let inherited = match (&request.cwd, &request.inherit_from_session_id) {
                (None, Some(parent)) => {
                    let probe_deadline = deadline.min(
                        tokio::time::Instant::now() + Duration::from_millis(STAGE_CWD_PROBE_MAX_MS),
                    );
                    inherited_split_cwd(
                        daemon_client
                            .describe_session_until(parent, &identity, probe_deadline)
                            .await,
                    )?
                }
                _ => request.cwd.clone(),
            };
            let workspaces = (*registry).clone();
            let workspace = request.workspace_id.clone();
            let worktree = request.worktree.clone();
            let (repo_root, cwd, default_shell) = tokio::time::timeout_at(
                deadline,
                run_blocking(move || {
                    let (manager, root) = workspaces
                        .resolve_terminal_target(&workspace, worktree.as_ref())
                        .map_err(IpcError::from)?;
                    let cwd = resolve_spawn_cwd(inherited, root, |path| {
                        manager.canonical_allowed_path(path).map_err(IpcError::from)
                    })?;
                    Ok((
                        manager.repo_root().to_string_lossy().into_owned(),
                        cwd,
                        qa_pinned_shell().or_else(|| {
                            crate::terminal::cached_terminal_preferences()
                                .default_shell
                                .clone()
                        }),
                    ))
                }),
            )
            .await
            .map_err(|_| {
                IpcError::new(
                    IpcErrorCode::SpawnAttemptTimeout,
                    "Split preparation timed out",
                )
            })??;
            daemon_client
                .register_workspace_until(&request.workspace_id, &repo_root, &identity, deadline)
                .await?;
            #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
            eprintln!(
                "FERRYX_QA_SPLIT_OP_PREPARED: request_id={} origin_epoch={} workspace_id={} cwd={}",
                identity.request_id,
                identity.origin_epoch,
                request.workspace_id,
                cwd.display()
            );
            Ok(SplitOperationResponse::Prepare {
                prepared: PreparedLocalSplit {
                    identity,
                    workspace_id: request.workspace_id,
                    worktree: request.worktree,
                    cwd: cwd.to_string_lossy().into_owned(),
                    shell: request.shell.or(default_shell),
                    cols: spawn_dimension(
                        request.cols,
                        DEFAULT_SPAWN_COLS,
                        crate::terminal::protocol_dto::MAX_RESIZE_COLS,
                    ),
                    rows: spawn_dimension(
                        request.rows,
                        DEFAULT_SPAWN_ROWS,
                        crate::terminal::protocol_dto::MAX_RESIZE_ROWS,
                    ),
                },
            })
        }
        SplitOperationRequest::Status {
            identity,
            remaining_ms,
        } => {
            #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
            eprintln!(
                "FERRYX_QA_SPLIT_OP_RECEIVED: variant=status request_id={} origin_epoch={}",
                identity.request_id, identity.origin_epoch
            );
            let deadline = split_stage_deadline(remaining_ms, STAGE_CREATE_OR_STATUS_MAX_MS)?;
            Ok(SplitOperationResponse::Status {
                operation: split_wire_epoch(
                    daemon_client
                        .local_split_status_until(&identity, deadline)
                        .await?,
                ),
            })
        }
        SplitOperationRequest::Cancel {
            identity,
            remaining_ms,
        } => {
            #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
            eprintln!(
                "FERRYX_QA_SPLIT_OP_RECEIVED: variant=cancel request_id={} origin_epoch={}",
                identity.request_id, identity.origin_epoch
            );
            let deadline = split_stage_deadline(remaining_ms, CANCEL_ACK_MAX_MS)?;
            Ok(SplitOperationResponse::Cancel {
                operation: split_wire_epoch(
                    daemon_client
                        .cancel_local_split_until(&identity, deadline)
                        .await?,
                ),
            })
        }
    }
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_terminal_spawn<R: Runtime>(
    app: AppHandle<R>,
    daemon_client: State<'_, Arc<DaemonClient>>,
    registry: State<'_, WorkspaceRegistry>,
    request: SpawnTerminalRequest,
) -> Result<SpawnTerminalResponse, IpcError> {
    if request.create_only == Some(true) || request.prepared_local_split.is_some() {
        #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
        eprintln!(
            "FERRYX_QA_SPLIT_CREATE_RECEIVED: create_only={} prepared_local_split={} request_id={} workspace_id={}",
            request.create_only == Some(true),
            request.prepared_local_split.is_some(),
            request
                .prepared_local_split
                .as_ref()
                .map(|prepared| prepared.identity.request_id.as_str())
                .unwrap_or("-"),
            request.workspace_id
        );
        let prepared = request.prepared_local_split.as_ref().ok_or_else(|| {
            IpcError::new(
                IpcErrorCode::InvalidArgument,
                "Create-only requires preparedLocalSplit",
            )
        })?;
        if request.create_only != Some(true)
            || prepared.workspace_id != request.workspace_id
            || prepared.worktree != request.worktree
            || request.startup.is_some()
        {
            #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
            eprintln!(
                "FERRYX_QA_SPLIT_CREATE_REFUSED: request_id={} create_only_not_true={} workspace_mismatch={} worktree_mismatch={} startup_present={}",
                prepared.identity.request_id,
                request.create_only != Some(true),
                prepared.workspace_id != request.workspace_id,
                prepared.worktree != request.worktree,
                request.startup.is_some()
            );
            return Err(IpcError::new(
                IpcErrorCode::InvalidArgument,
                "Prepared split identity does not match create request",
            ));
        }
        let deadline = split_stage_deadline(
            request.remaining_ms.unwrap_or(0),
            crate::daemon::protocol::STAGE_CREATE_OR_STATUS_MAX_MS,
        )?;
        let result = daemon_client
            .create_local_split_with_startup_until(prepared, profile_shell_startup()?, deadline)
            .await?;
        #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
        ferryx_daemon::daemon::qa_split_producers::record_and_emit_split_create(
            prepared,
            &result.session_id,
            result.epoch,
            &result.session,
        )
        .await;
        #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
        eprintln!(
            "FERRYX_QA_SPLIT_CREATE_READY: request_id={} session_id={} daemon_epoch={}",
            prepared.identity.request_id, result.session_id, result.epoch
        );
        // The freshly created split shell emits its startup VT queries (Windows PowerShell sends a
        // DSR cursor-position query, `ESC[6n`, before its first prompt) and it BLOCKS until the
        // terminal answers. The native lane only preserves and answers those queries for a session
        // it knows is starting up, and the legacy spawn path marks that below; this path returns
        // before reaching it, so the split's query was discarded and the shell froze with no prompt
        // and therefore no output at all. Measured: the split session's only published chunk was
        // the 4-byte `ESC[6n`, while the pane session published its banner and prompt.
        #[cfg(feature = "native-terminal")]
        if let Some(host) =
            app.try_state::<crate::native_terminal::surface_host::NativeTerminalSurfaceHostState>()
        {
            host.mark_pending_startup(&result.session_id);
        }
        return Ok(SpawnTerminalResponse {
            session_id: result.session_id,
            daemon_epoch: result.epoch.to_string(),
            session: result.session,
        });
    }

    let is_remote_workspace = crate::ssh::projects::is_remote(&request.workspace_id);
    let is_paired_workspace = request.workspace_id.starts_with("daemon:")
        || matches!(request.startup, Some(TerminalStartup::PairedDaemon { .. }));
    let host_store_path = if is_remote_workspace {
        super::ssh::get_ssh_store_path(&app).ok()
    } else {
        None
    };
    let app_data_dir = if is_paired_workspace {
        app.path().app_data_dir().ok()
    } else {
        None
    };
    let spawn_result = ferryx_terminal_runtime::spawn_orchestrator::spawn_terminal_headless(
        daemon_client.inner(),
        registry.inner(),
        request,
        host_store_path,
        app_data_dir,
    )
    .await?;

    let session_id = spawn_result.session_id.clone();
    #[cfg(feature = "native-terminal")]
    if let Some(host) =
        app.try_state::<crate::native_terminal::surface_host::NativeTerminalSurfaceHostState>()
    {
        host.mark_pending_startup(&session_id);
    }
    let control_only = managed_pump_control_only(&daemon_client, &session_id).await;
    let attachment = match daemon_client
        .attach_stream(&session_id, None, control_only)
        .await
    {
        Ok(attachment) => attachment,
        Err(err) => {
            #[cfg(feature = "native-terminal")]
            if let Some(host) = app
                .try_state::<crate::native_terminal::surface_host::NativeTerminalSurfaceHostState>(
            ) {
                host.clear_pending_session(&session_id);
            }
            eprintln!(
                "[cmd_terminal_spawn] stage=daemon_attach failed code={:?}",
                err.code
            );
            return Err(err);
        }
    };
    start_managed_pump(session_id.clone(), app.clone(), attachment, control_only);

    let started = TerminalLifecyclePayload {
        session_id: session_id.clone(),
        state: TerminalLifecycleState::Started,
        exit_code: None,
        exit_reason: None,
        reason: None,
        incarnation: None,
        daemon_epoch: None,
    };
    if let Err(error) = app.emit(TERMINAL_LIFECYCLE_EVENT, started) {
        #[cfg(feature = "native-terminal")]
        if let Some(host) =
            app.try_state::<crate::native_terminal::surface_host::NativeTerminalSurfaceHostState>()
        {
            host.clear_pending_session(&session_id);
        }
        eprintln!("[cmd_terminal_spawn] stage=emit_lifecycle failed");
        let _ = daemon_client.close_terminal(&session_id).await;
        return Err(IpcError::internal(format!(
            "failed to emit terminal lifecycle event: {error}"
        )));
    }

    Ok(SpawnTerminalResponse {
        session_id,
        daemon_epoch: spawn_epoch(&spawn_result),
        session: spawn_result.session,
    })
}

#[cfg(feature = "desktop")]
/// Batch spawn for workspace restore/recovery: collapses N per-session spawn
/// invocations into one IPC round trip. Each entry spawns independently with
/// bounded concurrency and reports its own failure without aborting the rest of
/// the batch, returning entries strictly ordered by their original index.
#[tauri::command]
pub async fn cmd_terminal_spawn_batch<R: Runtime>(
    app: AppHandle<R>,
    daemon_client: State<'_, Arc<DaemonClient>>,
    registry: State<'_, WorkspaceRegistry>,
    request: SpawnTerminalBatchRequest,
) -> Result<Vec<SpawnTerminalBatchEntry>, IpcError> {
    use futures_util::stream::{self, StreamExt};
    const SPAWN_BATCH_CONCURRENCY: usize = 6;

    let mut entries: Vec<SpawnTerminalBatchEntry> =
        stream::iter(request.spawns.into_iter().enumerate())
            .map(|(index, spawn)| {
                let app = app.clone();
                let daemon_client = daemon_client.clone();
                let registry = registry.clone();
                async move {
                    match cmd_terminal_spawn(app, daemon_client, registry, spawn).await {
                        Ok(response) => SpawnTerminalBatchEntry {
                            index,
                            session_id: Some(response.session_id),
                            error: None,
                        },
                        Err(err) => SpawnTerminalBatchEntry {
                            index,
                            session_id: None,
                            error: Some(err.message),
                        },
                    }
                }
            })
            .buffer_unordered(SPAWN_BATCH_CONCURRENCY)
            .collect()
            .await;
    entries.sort_by_key(|entry| entry.index);
    Ok(entries)
}

#[cfg(feature = "desktop")]
fn hub_attach_retry_deadline() -> Duration {
    #[cfg(test)]
    {
        if let Ok(ms_str) = std::env::var("FERRYX_TEST_HUB_ATTACH_TIMEOUT_MS") {
            if let Ok(ms) = ms_str.parse::<u64>() {
                return Duration::from_millis(ms);
            }
        }
    }
    Duration::from_secs(10)
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_terminal_attach<R: Runtime>(
    app: AppHandle<R>,
    daemon_client: State<'_, Arc<DaemonClient>>,
    session_id: String,
    after_sequence: Option<String>,
    split_attempt: Option<crate::daemon::protocol::SplitAttachAttempt>,
    attach_tuple: Option<crate::daemon::protocol::PaneAttachTuple>,
) -> Result<AttachTerminalResponse, IpcError> {
    if let Some(binding) = attach_tuple {
        if binding.backend_session_id != session_id || binding.incarnation.is_none() {
            return Err(IpcError::new(
                IpcErrorCode::InvalidArgument,
                "Attach binding must identify the exact backend incarnation",
            ));
        }
        let remaining = split_attempt
            .as_ref()
            .map(|attempt| attempt.remaining_ms)
            .unwrap_or(crate::daemon::protocol::STAGE_ATTACH_OR_LISTENER_MAX_MS);
        let deadline = split_stage_deadline(
            remaining,
            crate::daemon::protocol::STAGE_ATTACH_OR_LISTENER_MAX_MS,
        )?;
        #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
        {
            if let Some(attempt) = split_attempt.as_ref() {
                match ferryx_daemon::daemon::qa_split_producers::hold_attach_handshake(
                    &daemon_client,
                    &session_id,
                    &binding,
                    attempt,
                )
                .await
                {
                    ferryx_daemon::daemon::qa_split_producers::AttachHold::Failed(error) => {
                        return Err(error)
                    }
                    ferryx_daemon::daemon::qa_split_producers::AttachHold::NotApplicable
                    | ferryx_daemon::daemon::qa_split_producers::AttachHold::Released => {}
                }
            }
        }
        let description = if let Some(attempt) = &split_attempt {
            if attempt.frontend_session_id != binding.frontend_session_id
                || attempt.generation != binding.attempt_generation
            {
                return Err(IpcError::spawn_request_conflict(
                    "Attach attempt differs from durable pane binding",
                ));
            }
            match daemon_client
                .local_split_status_until(&attempt.identity, deadline)
                .await?
            {
                crate::daemon::protocol::SplitOperationResult::Created {
                    session_id: owned,
                    session,
                    ..
                } if owned == session_id => *session,
                _ => {
                    return Err(IpcError::new(
                        IpcErrorCode::OperationOutcomeUnknown,
                        "Attach requires a journal-confirmed creation for this request",
                    ))
                }
            }
        } else {
            daemon_client
                .describe_session_bounded_until(&session_id, deadline)
                .await?
        };
        if description.incarnation != binding.incarnation {
            return Err(IpcError::spawn_request_conflict(
                "Attach incarnation differs from authoritative owner",
            ));
        }
        let control_only = managed_pump_control_only(&daemon_client, &session_id).await;
        let attachment = daemon_client
            .attach_until(
                &session_id,
                after_sequence
                    .as_deref()
                    .and_then(|value| value.parse().ok()),
                deadline,
                control_only,
            )
            .await?;
        let mut authoritative = binding;
        // The served epoch is what this daemon's sequence space is keyed by, so it is what the
        // response reports. A paired binding, however, carries its target's epoch: that is the
        // value `retry_owned`, the remote status payload and the host's target validation all
        // speak. Rewriting it to the local epoch is what left paired bindings unable to be proven
        // and made every recovery report a stale tuple.
        if !crate::terminal::paired_runtime::Runtime::owns(&session_id) {
            authoritative.daemon_epoch = attachment.epoch.to_string();
        }
        // `daemon_epoch` reports the sequence space this attach was actually served from, so the
        // pane's replay cursor is interpreted against the right counter. The binding may hold a
        // different (paired) epoch, which travels in `attach_tuple` instead.
        let served_epoch = attachment.epoch.to_string();
        let response = AttachTerminalResponse {
            session_id: attachment.session_id.clone(),
            daemon_epoch: Some(served_epoch),
            incarnation: description.incarnation,
            attach_tuple: Some(authoritative),
            history_start_sequence: attachment.start_sequence.map(|value| value.to_string()),
            history_end_sequence: attachment.end_sequence.map(|value| value.to_string()),
            history: STANDARD.encode(&attachment.history),
            gap: attachment.gap.as_ref().map(|gap| TerminalReplayGap {
                requested_after_sequence: gap.requested_after_sequence.to_string(),
                available_from_sequence: gap.available_from_sequence.to_string(),
            }),
        };
        let token = reserve_managed_pump(&session_id);
        start_managed_pump_token(
            session_id.clone(),
            app.clone(),
            attachment,
            token,
            control_only,
        );
        // An output listener registered while this attach was in flight finds the pump here.
        if let Err(error) = reconcile_managed_pump(&app, &daemon_client, &session_id).await {
            tracing::warn!(session_id = %session_id, code = ?error.code, "managed pump mode switch failed after attach");
        }
        return Ok(response);
    }
    if split_attempt.is_some() {
        return Err(IpcError::unsupported_capability("Split attach requires paneIdentity and bindingKey in attachTuple; upgrade the frontend binding request"));
    }
    tokio::time::timeout(
        Duration::from_secs(30),
        terminal_attach(app, daemon_client, session_id.clone(), after_sequence),
    )
    .await
    .map_err(|_| {
        IpcError::new(
            IpcErrorCode::Timeout,
            "Terminal attachment timed out. Retry reconnecting.",
        )
        .with_details(serde_json::json!({ "sessionId": session_id, "phase": "attach" }))
    })?
}

#[cfg(feature = "desktop")]
async fn terminal_attach<R: Runtime>(
    app: AppHandle<R>,
    daemon_client: State<'_, Arc<DaemonClient>>,
    session_id: String,
    after_sequence: Option<String>,
) -> Result<AttachTerminalResponse, IpcError> {
    let after_seq = after_sequence
        .as_deref()
        .and_then(|s| s.parse::<u64>().ok());
    let control_only = managed_pump_control_only(&daemon_client, &session_id).await;

    let (attachment, target_session_id) = if session_id.starts_with("daemon-session:") {
        match daemon_client
            .paired_terminal_descriptor(session_id.clone())
            .await
        {
            Ok(Some(descriptor)) => {
                // `descriptor.after_sequence` is a cursor in the paired machine's sequence space
                // and `after_seq` one in the local hub's, so neither may stand in for the other.
                let host_id = descriptor.host_id.clone();
                let generation = descriptor.generation;
                let owner_session_id = descriptor.target.session_id.clone();

                let (proxy_session_id, proxy_gen) = daemon_client
                    .paired_terminal_reattach(descriptor)
                    .await
                    .map_err(|client_err| {
                        map_client_error(&client_err, Some(&host_id), Some(generation))
                    })?;
                ferryx_terminal_runtime::ipc_terminal::forget_pending_cleanups(
                    &host_id,
                    &owner_session_id,
                )
                .await;

                let timeout_duration = hub_attach_retry_deadline();
                let attach_deadline = tokio::time::Instant::now() + timeout_duration;
                let mut poll_interval = Duration::from_millis(50);

                loop {
                    match daemon_client
                        .attach_stream(&proxy_session_id, after_seq, control_only)
                        .await
                    {
                        Ok(att) => break (att, proxy_session_id),
                        Err(err) if err.code == IpcErrorCode::SessionNotFound => {
                            if tokio::time::Instant::now() >= attach_deadline {
                                return Err(IpcError::new(
                                    IpcErrorCode::OperationOutcomeUnknown,
                                    format!("Local proxy attachment pending for paired session '{session_id}'"),
                                )
                                .with_details(serde_json::json!({
                                    "pairedProxyPending": true,
                                    "sessionId": session_id,
                                    "proxySessionId": proxy_session_id,
                                    "generation": proxy_gen,
                                    "hostId": host_id,
                                })));
                            }
                            tokio::time::sleep(poll_interval).await;
                            if poll_interval < Duration::from_millis(250) {
                                poll_interval = poll_interval.saturating_mul(2);
                            }
                        }
                        Err(err) => return Err(err),
                    }
                }
            }
            Ok(None) => {
                let att = daemon_client
                    .attach_stream(&session_id, after_seq, control_only)
                    .await?;
                (att, session_id.clone())
            }
            Err(e)
                if e.ambiguous
                    || matches!(e.code.as_str(), "TIMEOUT" | "OPERATION_OUTCOME_UNKNOWN") =>
            {
                return Err(map_client_error(&e, None, None));
            }
            Err(_) => {
                let att = daemon_client
                    .attach_stream(&session_id, after_seq, control_only)
                    .await?;
                (att, session_id.clone())
            }
        }
    } else {
        let att = daemon_client
            .attach_stream(&session_id, after_seq, control_only)
            .await?;
        (att, session_id.clone())
    };

    #[cfg(feature = "native-terminal")]
    let binding = app
        .try_state::<crate::native_terminal::surface_host::NativeTerminalSurfaceHostState>()
        .and_then(|state| state.session_attach_tuple(&target_session_id));
    #[cfg(not(feature = "native-terminal"))]
    let binding: Option<crate::daemon::protocol::PaneAttachTuple> = None;
    let Some(mut binding) = binding else {
        attachment.stream_task.abort();
        return Err(IpcError::unsupported_capability(
            "Attach requires the persisted seven-field pane binding; pass attachTuple",
        ));
    };
    let description = daemon_client.describe_session(&target_session_id).await?;
    if description.incarnation.is_none() || description.incarnation != binding.incarnation {
        attachment.stream_task.abort();
        return Err(IpcError::spawn_request_conflict(
            "Attach binding incarnation cannot be proven",
        ));
    }
    binding.daemon_epoch = if crate::terminal::paired_runtime::Runtime::owns(&target_session_id) {
        binding.daemon_epoch
    } else {
        attachment.epoch.to_string()
    };
    let resp = AttachTerminalResponse {
        session_id: attachment.session_id.clone(),
        incarnation: description.incarnation,
        attach_tuple: Some(binding),
        daemon_epoch: Some(attachment.epoch.to_string()),
        history_start_sequence: attachment.start_sequence.map(|s| s.to_string()),
        history_end_sequence: attachment.end_sequence.map(|s| s.to_string()),
        history: STANDARD.encode(&attachment.history),
        gap: attachment.gap.as_ref().map(|g| TerminalReplayGap {
            requested_after_sequence: g.requested_after_sequence.to_string(),
            available_from_sequence: g.available_from_sequence.to_string(),
        }),
    };

    if session_id != target_session_id {
        stop_managed_pump(&session_id);
    }
    let pump_token = reserve_managed_pump(&target_session_id);
    start_managed_pump_token(
        target_session_id.clone(),
        app.clone(),
        attachment,
        pump_token,
        control_only,
    );
    if let Err(error) = reconcile_managed_pump(&app, &daemon_client, &target_session_id).await {
        tracing::warn!(session_id = %target_session_id, code = ?error.code, "managed pump mode switch failed after attach");
    }

    Ok(resp)
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_terminal_history_snapshot(
    daemon_client: State<'_, Arc<DaemonClient>>,
    session_id: String,
) -> Result<String, IpcError> {
    let attachment = daemon_client.attach(&session_id, None).await?;
    let history = String::from_utf8_lossy(&attachment.history).into_owned();
    attachment.stream_task.abort();
    Ok(history)
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_terminal_describe(
    daemon_client: State<'_, Arc<DaemonClient>>,
    session_id: String,
) -> Result<crate::daemon::protocol::DaemonSessionDetails, IpcError> {
    daemon_client.describe_session(&session_id).await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_terminal_get_cwd(
    daemon_client: State<'_, Arc<DaemonClient>>,
    session_id: String,
) -> Result<TerminalCwdResponse, IpcError> {
    get_terminal_cwd(daemon_client.inner(), session_id).await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_terminal_write(
    daemon_client: State<'_, Arc<DaemonClient>>,
    session_id: String,
    data: String,
) -> Result<(), IpcError> {
    #[cfg(feature = "local-split-qa")]
    let mutation_id =
        crate::native_terminal::surface_host::record_gui_terminal_input_request(&session_id, &data);
    let result = daemon_client
        .write_terminal(&session_id, data.into_bytes())
        .await;
    #[cfg(feature = "local-split-qa")]
    if result.is_ok() {
        crate::native_terminal::surface_host::record_gui_terminal_write_delivery(
            &session_id,
            &mutation_id,
        );
    }
    result
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_terminal_resize(
    daemon_client: State<'_, Arc<DaemonClient>>,
    session_id: String,
    cols: u16,
    rows: u16,
) -> Result<(), IpcError> {
    daemon_client.resize_terminal(&session_id, cols, rows).await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_terminal_remote_write(
    daemon_client: State<'_, Arc<DaemonClient>>,
    session_id: String,
    generation: u64,
    data: String,
) -> Result<(), IpcError> {
    #[cfg(feature = "local-split-qa")]
    let mutation_id =
        crate::native_terminal::surface_host::record_gui_terminal_input_request(&session_id, &data);
    let result = daemon_client
        .write_terminal_at_generation(&session_id, Some(generation), data.into_bytes())
        .await;
    #[cfg(feature = "local-split-qa")]
    if result.is_ok() {
        crate::native_terminal::surface_host::record_gui_terminal_write_delivery(
            &session_id,
            &mutation_id,
        );
    }
    result
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_terminal_remote_resize(
    daemon_client: State<'_, Arc<DaemonClient>>,
    session_id: String,
    generation: u64,
    cols: u16,
    rows: u16,
) -> Result<(), IpcError> {
    daemon_client
        .resize_terminal_at_generation(&session_id, Some(generation), cols, rows)
        .await
}

/// Takes the session's input right for this desktop, from whichever device holds it.
#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_terminal_input_takeover(
    daemon_client: State<'_, Arc<DaemonClient>>,
    session_id: String,
) -> Result<(), IpcError> {
    daemon_client
        .input_ownership_takeover(&session_id)
        .await
        .map(drop)
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_terminal_signal(
    daemon_client: State<'_, Arc<DaemonClient>>,
    session_id: String,
    signal: TerminalSignalRequest,
) -> Result<(), IpcError> {
    daemon_client
        .signal_terminal(&session_id, signal.into())
        .await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_terminal_remote_status(
    daemon_client: State<'_, Arc<DaemonClient>>,
    session_id: String,
) -> Result<crate::daemon::protocol::DaemonResponse, IpcError> {
    daemon_client.remote_session_status(&session_id).await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_terminal_retry_pane_restore(
    daemon_client: State<'_, Arc<DaemonClient>>,
    session_id: String,
) -> Result<(), IpcError> {
    daemon_client.retry_pane_restore(&session_id).await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_terminal_remote_retry(
    daemon_client: State<'_, Arc<DaemonClient>>,
    session_id: String,
) -> Result<crate::daemon::protocol::DaemonResponse, IpcError> {
    daemon_client.retry_remote_session(&session_id).await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_terminal_detach(
    daemon_client: State<'_, Arc<DaemonClient>>,
    session_id: String,
) -> Result<(), IpcError> {
    invalidate_cached_cwd(&session_id);
    daemon_client.detach_terminal(&session_id).await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_terminal_close(
    daemon_client: State<'_, Arc<DaemonClient>>,
    session_id: String,
    remove_panes: Option<bool>,
) -> Result<(), IpcError> {
    invalidate_cached_cwd(&session_id);
    crate::ipc::remote_localhost_forward::reap_session_best_effort(session_id.clone());
    if remove_panes == Some(true) {
        daemon_client.close_terminal_everywhere(&session_id).await
    } else {
        daemon_client.close_terminal(&session_id).await
    }
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_terminal_hibernate(
    daemon_client: State<'_, Arc<DaemonClient>>,
    session_id: String,
) -> Result<(), IpcError> {
    invalidate_cached_cwd(&session_id);
    daemon_client.hibernate_terminal(&session_id).await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_terminal_suspend(
    daemon_client: State<'_, Arc<DaemonClient>>,
    session_id: String,
) -> Result<(), IpcError> {
    daemon_client.suspend_terminal(&session_id).await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_terminal_resume(
    daemon_client: State<'_, Arc<DaemonClient>>,
    session_id: String,
) -> Result<(), IpcError> {
    daemon_client.resume_terminal(&session_id).await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_terminal_list(
    daemon_client: State<'_, Arc<DaemonClient>>,
) -> Result<Vec<TerminalSessionSummary>, IpcError> {
    Ok(list_terminal_sessions(daemon_client.inner())
        .await?
        .sessions)
}

/// `cmd_terminal_list` with the `completeness` paired lists carry: in a partial answer a missing
/// session is unknown, not ended.
#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_terminal_inventory(
    daemon_client: State<'_, Arc<DaemonClient>>,
) -> Result<TerminalSessionInventory, IpcError> {
    list_terminal_sessions(daemon_client.inner()).await
}

#[cfg(all(test, feature = "desktop"))]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn pane_liveness_pump_generation_stale_teardown_preserves_new_binding() {
        let session = format!("pump-test-{}", uuid::Uuid::new_v4());
        let old = reserve_managed_pump(&session);
        let current = reserve_managed_pump(&session);
        stop_managed_pump_token(&session, old);
        assert_eq!(
            PUMP_BINDINGS.lock().as_ref().unwrap().get(&session),
            Some(&current)
        );
        stop_managed_pump_token(&session, current);
        assert!(!PUMP_BINDINGS
            .lock()
            .as_ref()
            .unwrap()
            .contains_key(&session));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn spawn_command_sends_requested_dimensions_to_daemon() {
        use crate::daemon::protocol::{DaemonRequest, DaemonResponse, DAEMON_PROTOCOL_VERSION};
        use tauri::Manager;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        assert!(std::process::Command::new("git")
            .args(["init", "--quiet"])
            .arg(&repo)
            .status()
            .unwrap()
            .success());
        let registry = WorkspaceRegistry::new();
        registry.register("geometry-command", &repo).unwrap();
        let socket = root.path().join("geometry.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let (size_tx, size_rx) = tokio::sync::oneshot::channel();
        let peer = tokio::spawn(async move {
            let mut size_tx = Some(size_tx);
            for _ in 0..2 {
                let (stream, _) = listener.accept().await.unwrap();
                let (read, mut write) = stream.into_split();
                let mut lines = BufReader::new(read).lines();
                while let Some(line) = lines.next_line().await.unwrap() {
                    let request: DaemonRequest = serde_json::from_str(&line).unwrap();
                    let registered = matches!(&request, DaemonRequest::RegisterWorkspace { .. });
                    let response = match request {
                        DaemonRequest::Handshake { .. } => DaemonResponse::HandshakeOk {
                            version: DAEMON_PROTOCOL_VERSION,
                            pid: std::process::id(),
                            epoch: 1,
                            binary_path: None,
                            binary_mtime_ms: None,
                            daemon_version: None,
                            capabilities: Vec::new(),
                            admission_time_unix_ms: None,
                        },
                        DaemonRequest::RegisterWorkspace { .. } => {
                            DaemonResponse::RegisterWorkspaceOk
                        }
                        DaemonRequest::Spawn { cols, rows, .. } => {
                            size_tx.take().unwrap().send((cols, rows)).unwrap();
                            DaemonResponse::Error {
                                code: Some("INVALID_VALUE".into()),
                                message: "fixture stops after observing spawn".into(),
                                details: None,
                            }
                        }
                        other => panic!("unexpected geometry command request: {other:?}"),
                    };
                    write
                        .write_all(
                            format!("{}\n", serde_json::to_string(&response).unwrap()).as_bytes(),
                        )
                        .await
                        .unwrap();
                    if registered || size_tx.is_none() {
                        break;
                    }
                }
            }
        });
        let app = tauri::test::mock_builder()
            .manage(Arc::new(DaemonClient::new_with_socket(socket)))
            .manage(registry)
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let request = serde_json::from_value(serde_json::json!({
            "workspaceId": "geometry-command", "worktree": null,
            "cols": 132, "rows": 40, "shell": "/bin/sh",
        }))
        .unwrap();
        let outcome = tokio::time::timeout(Duration::from_secs(10), async {
            let response =
                cmd_terminal_spawn(app.handle().clone(), app.state(), app.state(), request).await;
            let size = size_rx.await.unwrap();
            (response, size)
        })
        .await;
        peer.abort();
        let _ = peer.await;
        let (response, size) = outcome.expect("spawn command reaches private daemon");
        assert!(
            response.is_err(),
            "fixture deliberately refuses after observing spawn"
        );
        assert_eq!(size, (132, 40));
    }

    #[cfg(feature = "native-terminal")]
    #[test]
    fn terminal_cell_metrics_match_font_manager_and_serialize_camel_case() {
        let expected =
            crate::native_terminal::renderer::font_manager::derived_cell_metrics_for_scale(2.0);
        let response = terminal_cell_metrics_for_scale(2.0);
        assert_eq!(
            (response.width_px, response.height_px),
            (expected.width_px, expected.height_px)
        );
        assert!(response.width_px > 0 && response.height_px > 0);
        let json = serde_json::to_value(response).unwrap();
        assert_eq!(json["widthPx"], expected.width_px);
        assert_eq!(json["heightPx"], expected.height_px);
    }

    #[tokio::test]
    async fn owner_identity_terminal_list_preserves_owner_and_unknown_legacy() {
        use crate::daemon::protocol::{
            DaemonRequest, DaemonResponse, DaemonSessionDetails, SessionSummaryEntry,
            DAEMON_PROTOCOL_VERSION, LIST_SESSION_SUMMARIES_CAPABILITY,
        };
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        for batched in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("owner-list");
            #[cfg(unix)]
            let listener = tokio::net::UnixListener::bind(&path).unwrap();
            #[cfg(not(unix))]
            let listener = {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                std::fs::write(&path, listener.local_addr().unwrap().port().to_string()).unwrap();
                // The daemon publishes daemon.token beside its port, and a client bound to this
                // endpoint presents the token found beside it (read_transport_token_for). This fake
                // daemon does not check it, but without one the client refuses the pair as stale.
                std::fs::write(
                    path.with_file_name("daemon.token"),
                    "fixture-transport-token",
                )
                .unwrap();
                listener
            };
            let peer = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let (read, mut write) = stream.into_split();
                let mut lines = BufReader::new(read).lines();
                for step in 0..if batched { 2 } else { 4 } {
                    let request: DaemonRequest =
                        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                    let mut details = DaemonSessionDetails::new(
                        crate::daemon::protocol::DaemonSessionDetailsParams {
                            session_id: "owned".into(),
                            workspace_id: None,
                            worktree: None,
                            cwd: None,
                            cols: 80,
                            rows: 24,
                            running: true,
                            start_sequence: None,
                            end_sequence: None,
                            last_output_age_ms: None,
                            suspended: false,
                        },
                    );
                    details.incarnation = Some("owner-incarnation".into());
                    details.target_epoch = Some("5".into());
                    let response = match (step, request) {
                        (0, DaemonRequest::Handshake { .. }) => DaemonResponse::HandshakeOk {
                            version: DAEMON_PROTOCOL_VERSION,
                            pid: std::process::id(),
                            epoch: 41,
                            binary_path: None,
                            binary_mtime_ms: None,
                            daemon_version: None,
                            capabilities: if batched {
                                vec![LIST_SESSION_SUMMARIES_CAPABILITY.into()]
                            } else {
                                Vec::new()
                            },
                            admission_time_unix_ms: None,
                        },
                        (1, DaemonRequest::ListSessionSummaries) if batched => {
                            DaemonResponse::ListSessionSummariesOk {
                                epoch: 41,
                                completeness:
                                    ferryx_daemon_client::remote::machine_protocol::Completeness::Complete,
                                sessions: vec![
                                    SessionSummaryEntry {
                                        session_id: "owned".into(),
                                        cwd: Some("/workspace".into()),
                                        running: true,
                                        daemon_epoch: Some("9007199254740993".into()),
                                        incarnation: Some("owner-incarnation".into()),
                                        target_epoch: Some("5".into()),
                                        continuity: None,
                                    },
                                    SessionSummaryEntry {
                                        session_id: "legacy".into(),
                                        cwd: None,
                                        running: false,
                                        daemon_epoch: None,
                                        incarnation: Some("legacy-incarnation".into()),
                                        target_epoch: None,
                                        continuity: None,
                                    },
                                ],
                            }
                        }
                        (1, DaemonRequest::ListSessions) => DaemonResponse::ListSessionsOk {
                            epoch: 41,
                            sessions: vec!["owned".into(), "legacy".into()],
                        },
                        (2, DaemonRequest::DescribeSession { session_id })
                            if session_id == "owned" =>
                        {
                            DaemonResponse::DescribeSessionOk {
                                session: details,
                                daemon_epoch: Some("9007199254740993".into()),
                            }
                        }
                        (3, DaemonRequest::DescribeSession { session_id })
                            if session_id == "legacy" =>
                        {
                            details.session_id = session_id;
                            details.incarnation = Some("legacy-incarnation".into());
                            details.target_epoch = None;
                            DaemonResponse::DescribeSessionOk {
                                session: details,
                                daemon_epoch: None,
                            }
                        }
                        other => panic!("unexpected exchange: {other:?}"),
                    };
                    write
                        .write_all(
                            format!("{}\n", serde_json::to_string(&response).unwrap()).as_bytes(),
                        )
                        .await
                        .unwrap();
                }
            });
            let app = tauri::test::mock_builder()
                .manage(Arc::new(DaemonClient::new_with_socket(path)))
                .build(tauri::test::mock_context(tauri::test::noop_assets()))
                .unwrap();
            let summaries = tokio::time::timeout(
                Duration::from_secs(10),
                cmd_terminal_list(app.state::<Arc<DaemonClient>>()),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(summaries[0].target_epoch.as_deref(), Some("5"));
            assert_eq!(summaries[1].target_epoch, None);
            assert_eq!(
                summaries[0].daemon_epoch.as_deref(),
                Some("9007199254740993")
            );
            assert_eq!(
                summaries[0].incarnation.as_deref(),
                Some("owner-incarnation")
            );
            assert_eq!(summaries[1].daemon_epoch, None);
            assert_eq!(
                summaries[1].incarnation.as_deref(),
                Some("legacy-incarnation")
            );
            assert_eq!(
                serde_json::to_value(&summaries).unwrap()[0]["daemonEpoch"],
                "9007199254740993"
            );
            assert_eq!(summaries[0].session_id, "owned");
            assert!(summaries[0].running);
            if batched {
                assert_eq!(
                    summaries[0].worktree_path,
                    Some(PathBuf::from("/workspace"))
                );
                assert!(!summaries[1].running);
                assert_eq!(summaries[1].worktree_path, None);
            }
            peer.await.unwrap();
        }
    }

    #[tokio::test]
    async fn spawn_batch_runs_independently_and_preserves_index_order() {
        let root = tempfile::tempdir().unwrap();
        let app = tauri::test::mock_builder()
            .manage(Arc::new(DaemonClient::new_with_socket(
                root.path().join("unused.sock"),
            )))
            .manage(WorkspaceRegistry::new())
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let spawns: Vec<SpawnTerminalRequest> = (0..8)
            .map(|i| {
                if i % 2 == 0 {
                    serde_json::from_value(serde_json::json!({
                        "workspaceId": format!("ws-{i}"),
                        "worktree": null,
                        "createOnly": true,
                    }))
                    .unwrap()
                } else {
                    serde_json::from_value(serde_json::json!({
                        "workspaceId": format!("unregistered-ws-{i}"),
                        "worktree": null,
                    }))
                    .unwrap()
                }
            })
            .collect();
        let entries = cmd_terminal_spawn_batch(
            app.handle().clone(),
            app.state(),
            app.state(),
            SpawnTerminalBatchRequest { spawns },
        )
        .await
        .unwrap();
        assert_eq!(entries.len(), 8);
        for (i, entry) in entries.iter().enumerate() {
            assert_eq!(entry.index, i);
            assert!(entry.session_id.is_none());
            let err = entry
                .error
                .as_deref()
                .expect("each invalid entry reports its own error");
            if i % 2 == 0 {
                assert_eq!(err, "Create-only requires preparedLocalSplit");
            } else {
                assert!(
                    err.contains(&format!("unregistered-ws-{i}")),
                    "expected workspace id in error for index {i}, got: {err}"
                );
            }
        }
    }

    #[tokio::test]
    async fn pane_liveness_pump_generation_old_teardown_preserves_new_stream_atomically() {
        let session = format!("pump-teardown-{}", uuid::Uuid::new_v4());
        let old = reserve_managed_pump(&session);
        let current = reserve_managed_pump(&session);
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let (sender, messages) = tokio::sync::mpsc::channel(1);
        let stream_task = tokio::spawn(std::future::pending::<()>());
        let closed = sender.closed();
        tokio::pin!(closed);
        start_managed_pump_token(
            session.clone(),
            app.handle().clone(),
            DaemonAttachment {
                session_id: session.clone(),
                epoch: 1,
                start_sequence: None,
                end_sequence: None,
                gap: None,
                history: bytes::Bytes::new(),
                history_segments: Vec::new(),
                pty_cols: None,
                pty_rows: None,
                remote_generation: None,
                vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
                messages,
                stream_task,
            },
            current,
            true,
        );
        stop_managed_pump_token(&session, old);
        assert_eq!(
            PUMP_BINDINGS.lock().as_ref().unwrap().get(&session),
            Some(&current)
        );
        assert_eq!(
            ACTIVE_PUMPS
                .lock()
                .as_ref()
                .unwrap()
                .get(&session)
                .unwrap()
                .token,
            current
        );
        assert!(
            ACTIVE_PUMPS
                .lock()
                .as_ref()
                .unwrap()
                .get(&session)
                .unwrap()
                .control_only,
            "a stale teardown must leave the current pump's control-only mode intact"
        );
        stop_managed_pump_token(&session, current);
        tokio::time::timeout(Duration::from_secs(1), closed)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn pane_liveness_pump_generation_old_completion_cannot_install_new_stream() {
        let session = format!("pump-install-{}", uuid::Uuid::new_v4());
        let old = reserve_managed_pump(&session);
        let current = reserve_managed_pump(&session);
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let (sender, messages) = tokio::sync::mpsc::channel(1);
        let stream_task = tokio::spawn(std::future::pending::<()>());
        let closed = sender.closed();
        tokio::pin!(closed);
        start_managed_pump_token(
            session.clone(),
            app.handle().clone(),
            DaemonAttachment {
                session_id: session.clone(),
                epoch: 1,
                start_sequence: None,
                end_sequence: None,
                gap: None,
                history: bytes::Bytes::new(),
                history_segments: Vec::new(),
                pty_cols: None,
                pty_rows: None,
                remote_generation: None,
                vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
                messages,
                stream_task,
            },
            old,
            true,
        );
        tokio::time::timeout(Duration::from_secs(1), closed)
            .await
            .unwrap();
        assert_eq!(
            PUMP_BINDINGS.lock().as_ref().unwrap().get(&session),
            Some(&current)
        );
        assert!(!ACTIVE_PUMPS
            .lock()
            .as_ref()
            .is_some_and(|map| map.contains_key(&session)));
        stop_managed_pump_token(&session, current);
    }

    #[tokio::test]
    async fn cmd_terminal_attach_preserves_active_pump_on_attach_failure() {
        use tauri::Manager;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let session = format!("attach-preserve-{}", uuid::Uuid::new_v4());
        let initial_token = reserve_managed_pump(&session);

        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("mock-daemon.sock");
        #[cfg(unix)]
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        #[cfg(not(unix))]
        let listener = {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            std::fs::write(&path, listener.local_addr().unwrap().port().to_string()).unwrap();
            // The daemon publishes daemon.token beside its port, and a client bound to this
            // endpoint presents the token found beside it (read_transport_token_for). This fake
            // daemon does not check it, but without one the client refuses the pair as stale.
            std::fs::write(
                path.with_file_name("daemon.token"),
                "fixture-transport-token",
            )
            .unwrap();
            listener
        };

        let session_for_peer = session.clone();
        let peer = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut lines = BufReader::new(read).lines();
            for step in 0..2 {
                let line = match lines.next_line().await {
                    Ok(Some(l)) => l,
                    _ => break,
                };
                let request: crate::daemon::protocol::DaemonRequest =
                    serde_json::from_str(&line).unwrap();
                let response = match (step, request) {
                    (0, crate::daemon::protocol::DaemonRequest::Handshake { .. }) => {
                        crate::daemon::protocol::DaemonResponse::HandshakeOk {
                            version: crate::daemon::protocol::DAEMON_PROTOCOL_VERSION,
                            pid: std::process::id(),
                            epoch: 41,
                            binary_path: None,
                            binary_mtime_ms: None,
                            daemon_version: None,
                            capabilities: Vec::new(),
                            admission_time_unix_ms: None,
                        }
                    }
                    (1, crate::daemon::protocol::DaemonRequest::DescribeSession { session_id })
                        if session_id == session_for_peer =>
                    {
                        let mut details = crate::daemon::protocol::DaemonSessionDetails::new(
                            crate::daemon::protocol::DaemonSessionDetailsParams {
                                session_id: session_for_peer.clone(),
                                workspace_id: None,
                                worktree: None,
                                cwd: None,
                                cols: 80,
                                rows: 24,
                                running: true,
                                start_sequence: None,
                                end_sequence: None,
                                last_output_age_ms: None,
                                suspended: false,
                            },
                        );
                        details.incarnation = Some("daemon-incarnation-mismatch".into());
                        crate::daemon::protocol::DaemonResponse::DescribeSessionOk {
                            session: details,
                            daemon_epoch: Some("41".into()),
                        }
                    }
                    other => panic!("unexpected exchange: {other:?}"),
                };
                write
                    .write_all(
                        format!("{}\n", serde_json::to_string(&response).unwrap()).as_bytes(),
                    )
                    .await
                    .unwrap();
            }
        });

        let client = Arc::new(DaemonClient::new_with_socket(path));
        let app = tauri::test::mock_builder()
            .manage(client.clone())
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();

        let (sender, messages) = tokio::sync::mpsc::channel(1);
        let stream_task = tokio::spawn(std::future::pending::<()>());
        let closed = sender.closed();
        tokio::pin!(closed);

        start_managed_pump_token(
            session.clone(),
            app.handle().clone(),
            DaemonAttachment {
                session_id: session.clone(),
                epoch: 1,
                start_sequence: None,
                end_sequence: None,
                gap: None,
                history: bytes::Bytes::new(),
                history_segments: Vec::new(),
                pty_cols: None,
                pty_rows: None,
                remote_generation: None,
                vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
                messages,
                stream_task,
            },
            initial_token,
            true,
        );

        let tuple = crate::daemon::protocol::PaneAttachTuple {
            backend_session_id: session.clone(),
            frontend_session_id: "frontend-1".into(),
            pane_identity: "pane-1".into(),
            binding_key: "binding-1".into(),
            attempt_generation: 1,
            daemon_epoch: "1".into(),
            incarnation: Some("caller-expected-incarnation".into()),
        };

        let result = cmd_terminal_attach(
            app.handle().clone(),
            app.state::<Arc<DaemonClient>>(),
            session.clone(),
            None,
            None,
            Some(tuple),
        )
        .await;

        let err = result.expect_err("attach must fail on incarnation conflict");
        assert_eq!(err.code, IpcErrorCode::SpawnRequestConflict);

        assert_eq!(
            PUMP_BINDINGS
                .lock()
                .as_ref()
                .and_then(|m| m.get(&session))
                .copied(),
            Some(initial_token),
            "existing pump binding must remain active on attach failure"
        );
        assert_eq!(
            ACTIVE_PUMPS
                .lock()
                .as_ref()
                .and_then(|m| m.get(&session))
                .map(|p| p.token),
            Some(initial_token),
            "existing pump in ACTIVE_PUMPS must not be aborted on attach failure"
        );

        stop_managed_pump_token(&session, initial_token);
        tokio::time::timeout(Duration::from_secs(1), closed)
            .await
            .unwrap();
        peer.await.unwrap();
    }

    #[tokio::test]
    async fn managed_pump_normal_exit_cleans_up_pump_bindings() {
        let session = format!("pump-exit-{}", uuid::Uuid::new_v4());
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let (sender, messages) = tokio::sync::mpsc::channel(1);
        let stream_task = tokio::spawn(std::future::pending::<()>());
        let token = reserve_managed_pump(&session);
        let closed = sender.closed();
        tokio::pin!(closed);

        start_managed_pump_token(
            session.clone(),
            app.handle().clone(),
            DaemonAttachment {
                session_id: session.clone(),
                epoch: 1,
                start_sequence: None,
                end_sequence: None,
                gap: None,
                history: bytes::Bytes::new(),
                history_segments: Vec::new(),
                pty_cols: None,
                pty_rows: None,
                remote_generation: None,
                vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
                messages,
                stream_task,
            },
            token,
            true,
        );

        assert_eq!(
            PUMP_BINDINGS
                .lock()
                .as_ref()
                .and_then(|m| m.get(&session))
                .copied(),
            Some(token)
        );
        assert!(ACTIVE_PUMPS
            .lock()
            .as_ref()
            .is_some_and(|m| m.contains_key(&session)));

        sender
            .send(DaemonStreamMessage::Exit {
                session_id: std::borrow::Cow::Owned(session.clone()),
                exit_code: Some(0),
                exit_reason: None,
                incarnation: None,
            })
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(1), closed)
            .await
            .unwrap();

        assert!(
            !PUMP_BINDINGS
                .lock()
                .as_ref()
                .is_some_and(|map| map.contains_key(&session)),
            "PUMP_BINDINGS must not leak session ID on normal pump task exit"
        );
        assert!(
            !ACTIVE_PUMPS
                .lock()
                .as_ref()
                .is_some_and(|map| map.contains_key(&session)),
            "ACTIVE_PUMPS must not retain session on exit"
        );
    }

    #[tokio::test]
    async fn managed_pump_exit_event_carries_the_daemon_incarnation() {
        use tauri::Listener;

        let session = format!("pump-exit-incarnation-{}", uuid::Uuid::new_v4());
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let (lifecycle_tx, mut lifecycle_rx) = tokio::sync::mpsc::unbounded_channel();
        let watched = session.clone();
        app.listen(TERMINAL_LIFECYCLE_EVENT, move |event: tauri::Event| {
            let payload: TerminalLifecyclePayload = serde_json::from_str(event.payload()).unwrap();
            if payload.session_id == watched {
                let _ = lifecycle_tx.send(payload);
            }
        });
        let (sender, messages) = tokio::sync::mpsc::channel(1);
        let token = reserve_managed_pump(&session);
        start_managed_pump_token(
            session.clone(),
            app.handle().clone(),
            DaemonAttachment {
                session_id: session.clone(),
                epoch: 7,
                start_sequence: None,
                end_sequence: None,
                gap: None,
                history: bytes::Bytes::new(),
                history_segments: Vec::new(),
                pty_cols: None,
                pty_rows: None,
                remote_generation: None,
                vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
                messages,
                stream_task: tokio::spawn(std::future::pending::<()>()),
            },
            token,
            true,
        );

        sender
            .send(DaemonStreamMessage::Exit {
                session_id: std::borrow::Cow::Owned(session.clone()),
                exit_code: Some(0),
                exit_reason: None,
                incarnation: Some(std::borrow::Cow::Borrowed("incarnation-under-test")),
            })
            .await
            .unwrap();

        let exited = tokio::time::timeout(Duration::from_secs(1), lifecycle_rx.recv())
            .await
            .expect("exit lifecycle event")
            .expect("lifecycle channel open");
        assert_eq!(exited.state, TerminalLifecycleState::Exited);
        assert_eq!(
            exited.incarnation.as_deref(),
            Some("incarnation-under-test")
        );
        assert_eq!(exited.daemon_epoch.as_deref(), Some("7"));
    }

    #[tokio::test(start_paused = true)]
    async fn reconnect_attach_settles_when_daemon_never_answers_handshake() {
        use tauri::Manager;
        use tokio::io::{AsyncBufReadExt, BufReader};

        // Given an isolated daemon endpoint which accepts but never responds.
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("silent-attach");
        #[cfg(unix)]
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        #[cfg(not(unix))]
        let listener = {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            std::fs::write(&path, listener.local_addr().unwrap().port().to_string()).unwrap();
            // The daemon publishes daemon.token beside its port, and a client bound to this
            // endpoint presents the token found beside it (read_transport_token_for). This fake
            // daemon does not check it, but without one the client refuses the pair as stale.
            std::fs::write(
                path.with_file_name("daemon.token"),
                "fixture-transport-token",
            )
            .unwrap();
            listener
        };
        let client = Arc::new(DaemonClient::new_with_socket(path));
        let app = tauri::test::mock_builder()
            .manage(client)
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let (observed, handshake) = tokio::sync::oneshot::channel();
        let peer = async {
            let (stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            assert!(reader.read_line(&mut line).await.unwrap() > 0);
            observed.send(()).unwrap();
            line.clear();
            // Cancellation must release this connection, not send PTY Close.
            assert_eq!(reader.read_line(&mut line).await.unwrap(), 0);
        };
        let action = async {
            // When the real IPC entry point attempts the reconnect attachment.
            let result = tokio::time::timeout(
                Duration::from_secs(120),
                cmd_terminal_attach(
                    app.handle().clone(),
                    app.state::<Arc<DaemonClient>>(),
                    "qa-existing-session".into(),
                    None,
                    None,
                    None,
                ),
            )
            .await;
            // Then the command itself must settle, not this test's safety bound.
            assert!(
                result.is_ok(),
                "reconnect attach exceeded its bounded-error contract"
            );
            let error = result.unwrap().expect_err("attachment must fail");
            assert_eq!(error.code, IpcErrorCode::Timeout);
            assert_eq!(error.details.unwrap()["phase"], "attach");
        };
        let clock = async {
            handshake.await.unwrap();
            tokio::time::advance(Duration::from_secs(60)).await;
        };
        tokio::join!(peer, action, clock);
    }
}
