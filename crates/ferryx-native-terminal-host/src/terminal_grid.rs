//! Local grid stream for the DOM compatibility renderer.
//!
//! When the native renderer is unavailable (no GPU adapter), the pane renders the same JSON grid
//! frames the remote client consumes (`ui/src/remote/terminalGridProtocol.ts`). A daemon that
//! advertises `gridFramesV1` produces them from its shared screen mirror (`SubscribeGrid`). An
//! older daemon does not: the daemon survives app updates, so a new GUI routinely runs against the
//! previous daemon, and then a headless [`LocalGridMirror`] here parses the attachment stream
//! instead. The session itself is not touched: detaching a stream only stops this subscriber.

use ferryx_daemon_client::daemon::client::{DaemonClient, DaemonLifecycle};
use ferryx_daemon_client::daemon::protocol::DaemonStreamMessage;
use ferryx_daemon_client::remote::protocol::RemoteGridFrame;
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use ferryx_native_vt::NativeTerminalError;
use ferryx_terminal::output_hub::HistorySegment;
use parking_lot::Mutex;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use tauri::ipc::Channel;
use tokio::sync::mpsc;

const GRID_MAX_COLS: u16 = 512;
const GRID_MAX_ROWS: u16 = 256;

/// Headless fallback parser plugged in when the daemon predates `gridFramesV1`.
///
/// Keeps `ferryx-native-terminal-host` free of `ferryx-reference-chat`: `src-tauri` supplies the
/// concrete `RemoteTerminalMirror` adapter.
pub trait LocalGridMirror: Send + 'static {
    fn new_mirror(cols: u16, rows: u16) -> Result<Self, NativeTerminalError>
    where
        Self: Sized;
    fn feed_segments(&mut self, segments: &[HistorySegment]) -> Result<(), NativeTerminalError>;
    fn feed(&mut self, bytes: &[u8]) -> Result<RemoteGridFrame, NativeTerminalError>;
    fn dimensions(&self) -> Result<(u16, u16), NativeTerminalError>;
    fn resize(&mut self, cols: u16, rows: u16) -> Result<RemoteGridFrame, NativeTerminalError>;
    fn full_frame(&mut self) -> Result<RemoteGridFrame, NativeTerminalError>;
    fn mark_activity(&mut self, now: std::time::Instant);
    fn compression_wakeup(&self, now: std::time::Instant) -> Option<std::time::Duration>;
    fn run_due_compression(
        &mut self,
        now: std::time::Instant,
        enabled: bool,
    ) -> Result<(), NativeTerminalError>;
}

enum GridCommand {
    Resize {
        cols: u16,
        rows: u16,
        /// Optional output sequence fence at which this resize takes effect.
        /// `None` applies immediately as the latest committed geometry; `Some(seq)` defers until
        /// stream output reaches `seq` so pre-resize bytes are parsed at the previous width.
        after_sequence: Option<u64>,
    },
}

struct GridStream {
    commands: mpsc::UnboundedSender<GridCommand>,
    task: tokio::task::JoinHandle<()>,
    /// Set by the task just before it prunes its own entry, so `Drop` does not abort a task that
    /// is already unwinding its way out.
    exited: Arc<std::sync::atomic::AtomicBool>,
}

impl Drop for GridStream {
    fn drop(&mut self) {
        if !self.exited.load(std::sync::atomic::Ordering::Acquire) {
            self.task.abort();
        }
    }
}

#[derive(Default, Clone)]
pub struct TerminalGridStreams {
    streams: Arc<Mutex<HashMap<String, GridStream>>>,
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Where a stream's frames come from.
enum GridUpstream<M: LocalGridMirror> {
    /// `gridFramesV1`: the daemon diffs its shared mirror; resizes go back on the same socket.
    Daemon {
        frames: mpsc::Receiver<RemoteGridFrame>,
        resize: mpsc::Sender<(u16, u16)>,
    },
    /// A daemon without `gridFramesV1`: a local parser fed from the session attachment.
    Local {
        mirror: Box<M>,
        messages: mpsc::Receiver<DaemonStreamMessage<'static>>,
        last_sequence: u64,
        committed_geometry: (u16, u16),
        _attachment: AbortOnDrop,
    },
}

pub fn grid_text(frame: &RemoteGridFrame) -> Option<String> {
    serde_json::to_string(frame).ok()
}

pub fn clamp_geometry(cols: u16, rows: u16) -> (u16, u16) {
    (cols.clamp(1, GRID_MAX_COLS), rows.clamp(1, GRID_MAX_ROWS))
}

fn mirror_error(error: NativeTerminalError) -> IpcError {
    IpcError::internal(error.to_string())
}

/// Opens the frame source for `session_id`, with the initial full frame when it is built here
/// (the daemon path sends its own as the first message).
async fn open_grid_upstream<L: DaemonLifecycle, M: LocalGridMirror>(
    daemon_client: &DaemonClient<L>,
    session_id: &str,
) -> Result<(GridUpstream<M>, Option<RemoteGridFrame>), IpcError> {
    if let Some((frames, resize)) = daemon_client
        .subscribe_grid(session_id, GRID_MAX_COLS, GRID_MAX_ROWS)
        .await?
    {
        return Ok((GridUpstream::Daemon { frames, resize }, None));
    }
    let attachment = daemon_client.attach(session_id, None).await?;
    let attached = AbortOnDrop(attachment.stream_task);
    let (cols, rows) = clamp_geometry(
        attachment.pty_cols.unwrap_or(80),
        attachment.pty_rows.unwrap_or(24),
    );
    let mut mirror = M::new_mirror(cols, rows).map_err(mirror_error)?;
    if !attachment.history_segments.is_empty() {
        mirror
            .feed_segments(&attachment.history_segments)
            .map_err(mirror_error)?;
    } else if !attachment.history.is_empty() {
        mirror.feed(&attachment.history).map_err(mirror_error)?;
    }
    if mirror.dimensions().ok() != Some((cols, rows)) {
        mirror.resize(cols, rows).map_err(mirror_error)?;
    }
    let initial = mirror.full_frame().map_err(mirror_error)?;
    Ok((
        GridUpstream::Local {
            mirror: Box::new(mirror),
            messages: attachment.messages,
            last_sequence: attachment.end_sequence.unwrap_or(0),
            committed_geometry: (cols, rows),
            _attachment: attached,
        },
        Some(initial),
    ))
}

/// Forwards frames until the upstream ends, the subscriber detaches (`commands` closes) or
/// `send` refuses a frame.
async fn pump_grid_stream<M: LocalGridMirror>(
    upstream: GridUpstream<M>,
    mut commands: mpsc::UnboundedReceiver<GridCommand>,
    mut send: impl FnMut(String) -> bool,
) {
    match upstream {
        GridUpstream::Daemon { mut frames, resize } => loop {
            tokio::select! {
                command = commands.recv() => match command {
                    Some(GridCommand::Resize { cols, rows, .. }) => {
                        let (cols, rows) = clamp_geometry(cols, rows);
                        if resize.send((cols, rows)).await.is_err() { break; }
                    }
                    None => break,
                },
                frame = frames.recv() => {
                    let Some(frame) = frame else { break };
                    let Some(text) = grid_text(&frame) else { break };
                    if !send(text) { break; }
                }
            }
        },
        GridUpstream::Local {
            mirror,
            mut messages,
            mut last_sequence,
            mut committed_geometry,
            _attachment,
        } => {
            let mut mirror = *mirror;
            let mut pending_resizes: BTreeMap<u64, (u16, u16)> = BTreeMap::new();
            // Idle scrollback compression of the mirror: output restarts the idle delay and a
            // third select arm runs one bounded step when the scheduler's deadline passes. The
            // task owns the mirror, so steps are serialized with every other mirror access.
            mirror.mark_activity(std::time::Instant::now());
            loop {
                let compression_deadline = mirror
                    .compression_wakeup(std::time::Instant::now())
                    .map(|wait| tokio::time::Instant::now() + wait);
                let frame = tokio::select! {
                    biased;
                    command = commands.recv() => match command {
                        Some(GridCommand::Resize { cols, rows, after_sequence }) => {
                            let (cols, rows) = clamp_geometry(cols, rows);
                            if let Some(seq) = after_sequence.filter(|&seq| seq > last_sequence) {
                                pending_resizes.insert(seq, (cols, rows));
                                continue;
                            }
                            pending_resizes.retain(|&seq, _| seq > last_sequence);
                            committed_geometry = (cols, rows);
                            mirror.mark_activity(std::time::Instant::now());
                            mirror.resize(cols, rows)
                        }
                        None => break,
                    },
                    message = messages.recv() => match message {
                        Some(DaemonStreamMessage::Output { sequence, data, .. }) => {
                            if sequence <= last_sequence {
                                continue;
                            }
                            let due_seqs: Vec<u64> = pending_resizes
                                .range(..=sequence)
                                .map(|(&seq, _)| seq)
                                .collect();
                            let mut resize_failed = false;
                            for seq in due_seqs {
                                if let Some((cols, rows)) = pending_resizes.remove(&seq) {
                                    committed_geometry = (cols, rows);
                                    if mirror.resize(cols, rows).is_err() {
                                        resize_failed = true;
                                        break;
                                    }
                                }
                            }
                            if resize_failed {
                                break;
                            }
                            last_sequence = sequence;
                            mirror.mark_activity(std::time::Instant::now());
                            mirror.feed(&data)
                        }
                        Some(DaemonStreamMessage::Lagged {
                            history,
                            segments,
                            start_sequence,
                            end_sequence,
                            replay_is_delta,
                            ..
                        }) => {
                            // Ignore stale replays that predate what the mirror already consumed.
                            if let Some(end_seq) = end_sequence {
                                if end_seq < last_sequence
                                    || (replay_is_delta == Some(true) && end_seq <= last_sequence)
                                {
                                    continue;
                                }
                            }
                            let effective_seq = end_sequence
                                .unwrap_or(last_sequence)
                                .max(last_sequence);
                            // Drain any already-queued resize commands so rebuild geometry reflects
                            // the latest committed size rather than a stale pre-lag dimension.
                            let mut detached = false;
                            loop {
                                match commands.try_recv() {
                                    Ok(GridCommand::Resize { cols, rows, after_sequence }) => {
                                        let (cols, rows) = clamp_geometry(cols, rows);
                                        if let Some(seq) = after_sequence.filter(|&seq| seq > effective_seq) {
                                            pending_resizes.insert(seq, (cols, rows));
                                        } else {
                                            committed_geometry = (cols, rows);
                                        }
                                    }
                                    Err(mpsc::error::TryRecvError::Empty) => break,
                                    Err(mpsc::error::TryRecvError::Disconnected) => {
                                        detached = true;
                                        break;
                                    }
                                }
                            }
                            if detached {
                                break;
                            }
                            // Apply any sequenced resizes covered by this replay window.
                            let covered_seqs: Vec<u64> = pending_resizes
                                .range(..=effective_seq)
                                .map(|(&seq, _)| seq)
                                .collect();
                            for seq in covered_seqs {
                                if let Some((cols, rows)) = pending_resizes.remove(&seq) {
                                    committed_geometry = (cols, rows);
                                }
                            }
                            let segments: Vec<_> = segments
                                .into_iter()
                                .map(|s| HistorySegment {
                                    cols: s.cols,
                                    rows: s.rows,
                                    bytes: s.bytes.to_vec(),
                                })
                                .collect();
                            let is_continuous_delta = replay_is_delta == Some(true)
                                && start_sequence.is_none_or(|start| start > last_sequence);
                            if is_continuous_delta {
                                let fed = if segments.is_empty() {
                                    mirror.feed(&history).map(|_| ())
                                } else {
                                    mirror.feed_segments(&segments)
                                };
                                if fed.is_err() {
                                    break;
                                }
                                if mirror.dimensions().ok() != Some(committed_geometry)
                                    && mirror
                                        .resize(committed_geometry.0, committed_geometry.1)
                                        .is_err()
                                {
                                    break;
                                }
                                last_sequence = effective_seq;
                                mirror.mark_activity(std::time::Instant::now());
                                mirror.full_frame()
                            } else {
                                // Full replay replaces the screen: start at the first segment's
                                // geometry (if provided) so segmented reflow matches the daemon,
                                // then converge on the latest committed geometry.
                                let (init_cols, init_rows) = segments
                                    .first()
                                    .and_then(|s| Some(clamp_geometry(s.cols?, s.rows?)))
                                    .unwrap_or(committed_geometry);
                                let Ok(mut replacement) = M::new_mirror(init_cols, init_rows) else {
                                    break;
                                };
                                let fed = if segments.is_empty() {
                                    replacement.feed(&history).map(|_| ())
                                } else {
                                    replacement.feed_segments(&segments)
                                };
                                if fed.is_err() {
                                    break;
                                }
                                let (cols, rows) = committed_geometry;
                                if replacement.dimensions().ok() != Some((cols, rows))
                                    && replacement.resize(cols, rows).is_err()
                                {
                                    break;
                                }
                                last_sequence = effective_seq;
                                mirror = replacement;
                                mirror.mark_activity(std::time::Instant::now());
                                mirror.full_frame()
                            }
                        }
                        Some(DaemonStreamMessage::Exit { .. }) | None => break,
                        Some(_) => continue,
                    },
                    _ = async {
                        match compression_deadline {
                            Some(deadline) => tokio::time::sleep_until(deadline).await,
                            None => std::future::pending::<()>().await,
                        }
                    } => {
                        let enabled = ferryx_terminal::cached_terminal_preferences().scrollback_compression;
                        if let Err(error) = mirror.run_due_compression(std::time::Instant::now(), enabled) {
                            tracing::warn!(%error, "grid mirror scrollback compression step failed");
                        }
                        // Compression changes no visible cell, so no frame is sent.
                        continue;
                    }
                };
                let Ok(frame) = frame else { break };
                let Some(text) = grid_text(&frame) else { break };
                if !send(text) {
                    break;
                }
            }
        }
    }
}

/// Subscribes `channel` to grid frames for `session_id` and returns the stream id used to resize
/// and detach. The first frame is a full `grid` snapshot of the replayed history.
pub async fn terminal_grid_attach<L: DaemonLifecycle, M: LocalGridMirror>(
    daemon_client: &DaemonClient<L>,
    streams: &TerminalGridStreams,
    session_id: String,
    channel: Channel<String>,
) -> Result<String, IpcError> {
    let (upstream, initial) = open_grid_upstream::<L, M>(daemon_client, &session_id).await?;
    if let Some(text) = initial.as_ref().and_then(grid_text) {
        channel
            .send(text)
            .map_err(|e| IpcError::new(IpcErrorCode::ChannelError, e.to_string()))?;
    }

    let stream_id = uuid::Uuid::new_v4().to_string();
    let (command_tx, command_rx) = mpsc::unbounded_channel();
    // The task prunes its own entry on the way out: without this, every exited session's stream
    // (and its command sender) stays in the map until an explicit detach that may never come.
    let registry = Arc::clone(&streams.streams);
    let owned_stream_id = stream_id.clone();
    let exited = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let task_exited = Arc::clone(&exited);
    let task = ferryx_foundation::task::spawn(async move {
        pump_grid_stream(upstream, command_rx, |text| channel.send(text).is_ok()).await;
        task_exited.store(true, std::sync::atomic::Ordering::Release);
        registry.lock().remove(&owned_stream_id);
    });
    {
        let mut map = streams.streams.lock();
        map.insert(
            stream_id.clone(),
            GridStream {
                commands: command_tx,
                task,
                exited: Arc::clone(&exited),
            },
        );
        // The task can finish (immediately failed send, instant exit) before this insert runs; its
        // own prune then found nothing to remove, so the freshly inserted dead entry is dropped
        // here instead of lingering forever.
        if exited.load(std::sync::atomic::Ordering::Acquire) {
            map.remove(&stream_id);
        }
    }
    Ok(stream_id)
}

/// Resizes the PTY and the stream's mirror so frames match the DOM grid geometry.
pub async fn terminal_grid_resize<L: DaemonLifecycle>(
    daemon_client: &DaemonClient<L>,
    streams: &TerminalGridStreams,
    stream_id: String,
    session_id: String,
    cols: u16,
    rows: u16,
) -> Result<(), IpcError> {
    let (cols, rows) = clamp_geometry(cols, rows);
    daemon_client
        .resize_terminal(&session_id, cols, rows)
        .await?;
    if let Some(stream) = streams.streams.lock().get(&stream_id) {
        let _ = stream.commands.send(GridCommand::Resize {
            cols,
            rows,
            after_sequence: None,
        });
    }
    Ok(())
}

/// Stops one grid subscriber. The PTY session keeps running.
pub fn terminal_grid_detach(
    streams: &TerminalGridStreams,
    stream_id: &str,
) -> Result<(), IpcError> {
    streams.streams.lock().remove(stream_id);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    use ferryx_daemon_client::remote::protocol::{
        RemoteGridCursor, RemoteGridCursorVisualStyle, RemoteGridLine, RemoteGridRun,
    };

    #[cfg(unix)]
    struct TestGridMirror {
        cols: u16,
        rows: u16,
        text: String,
    }

    #[cfg(unix)]
    impl TestGridMirror {
        fn snapshot(&self) -> RemoteGridFrame {
            RemoteGridFrame::Grid {
                cols: self.cols,
                rows: self.rows,
                cursor: RemoteGridCursor {
                    x: 0,
                    y: 0,
                    visible: true,
                    blinking: false,
                    wide_tail: false,
                    visual_style: RemoteGridCursorVisualStyle::Block,
                },
                lines: vec![RemoteGridLine {
                    index: 0,
                    runs: vec![RemoteGridRun {
                        text: self.text.clone(),
                        fg: None,
                        bg: None,
                        attrs: 0,
                        cells: u16::try_from(self.text.len()).unwrap_or(u16::MAX),
                    }],
                    wrapped: false,
                }],
                bracketed_paste: None,
                search: None,
            }
        }
    }

    #[cfg(unix)]
    impl LocalGridMirror for TestGridMirror {
        fn new_mirror(cols: u16, rows: u16) -> Result<Self, NativeTerminalError> {
            Ok(Self {
                cols,
                rows,
                text: String::new(),
            })
        }

        fn feed_segments(
            &mut self,
            segments: &[HistorySegment],
        ) -> Result<(), NativeTerminalError> {
            for seg in segments {
                if let (Some(c), Some(r)) = (seg.cols, seg.rows) {
                    self.cols = c;
                    self.rows = r;
                }
                self.text.push_str(&String::from_utf8_lossy(&seg.bytes));
            }
            Ok(())
        }

        fn feed(&mut self, bytes: &[u8]) -> Result<RemoteGridFrame, NativeTerminalError> {
            self.text.push_str(&String::from_utf8_lossy(bytes));
            Ok(self.snapshot())
        }

        fn dimensions(&self) -> Result<(u16, u16), NativeTerminalError> {
            Ok((self.cols, self.rows))
        }

        fn resize(&mut self, cols: u16, rows: u16) -> Result<RemoteGridFrame, NativeTerminalError> {
            self.cols = cols;
            self.rows = rows;
            Ok(self.snapshot())
        }

        fn full_frame(&mut self) -> Result<RemoteGridFrame, NativeTerminalError> {
            Ok(self.snapshot())
        }

        fn mark_activity(&mut self, _now: std::time::Instant) {}

        fn compression_wakeup(&self, _now: std::time::Instant) -> Option<std::time::Duration> {
            None
        }

        fn run_due_compression(
            &mut self,
            _now: std::time::Instant,
            _enabled: bool,
        ) -> Result<(), NativeTerminalError> {
            Ok(())
        }
    }

    #[test]
    fn grid_geometry_is_clamped_to_the_dom_renderer_bounds() {
        assert_eq!(clamp_geometry(0, 0), (1, 1));
        assert_eq!(clamp_geometry(9999, 9999), (GRID_MAX_COLS, GRID_MAX_ROWS));
        assert_eq!(clamp_geometry(80, 24), (80, 24));
    }

    /// The daemon that survived an app update predates `gridFramesV1`: the new GUI must not send
    /// it `SubscribeGrid`, and must serve the DOM grid from a local parse of the attachment.
    #[cfg(unix)]
    #[tokio::test]
    async fn daemon_without_grid_frames_capability_falls_back_to_a_local_parse() {
        use ferryx_daemon_client::daemon::client::RegisteredLifecycle;
        use ferryx_daemon_client::daemon::protocol::{
            encode_daemon_stream_message, DaemonRequest, DaemonResponse, VtQueryOwnership,
            DAEMON_PROTOCOL_VERSION,
        };
        use std::time::Duration;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let root = tempfile::tempdir().expect("socket directory");
        let socket = root.path().join("n-1.sock");
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind predecessor daemon");
        let predecessor = tokio::spawn(async move {
            let mut requests = Vec::new();
            for _ in 0..2 {
                let (stream, _) = listener.accept().await.expect("connect");
                let (reader, mut writer) = stream.into_split();
                let mut reader = BufReader::new(reader);
                let mut line = String::new();
                reader.read_line(&mut line).await.expect("handshake");
                assert!(matches!(
                    serde_json::from_str::<DaemonRequest>(&line).expect("handshake request"),
                    DaemonRequest::Handshake { .. }
                ));
                writer.write_all(format!("{{\"type\":\"handshakeOk\",\"version\":{DAEMON_PROTOCOL_VERSION},\"pid\":1,\"epoch\":1}}\n").as_bytes()).await.expect("handshake reply");
                line.clear();
                reader.read_line(&mut line).await.expect("request");
                let request: DaemonRequest = serde_json::from_str(&line).expect("request frame");
                let mut wire = Vec::new();
                match &request {
                    DaemonRequest::GetCapabilities => {
                        let caps = DaemonResponse::CapabilitiesOk {
                            capabilities: vec!["binaryStreamV1".into()],
                        };
                        serde_json::to_writer(&mut wire, &caps).expect("capabilities");
                        wire.push(b'\n');
                        writer.write_all(&wire).await.expect("capability reply");
                        line.clear();
                        let next = reader
                            .read_line(&mut line)
                            .await
                            .expect("next request or EOF");
                        assert_eq!(
                            next, 0,
                            "a predecessor must never receive SubscribeGrid: {line}"
                        );
                    }
                    DaemonRequest::Attach { session_id, .. } => {
                        assert_eq!(session_id, "s1");
                        let attached = DaemonResponse::AttachOk {
                            epoch: 1,
                            session_id: "s1".into(),
                            start_sequence: Some(1),
                            end_sequence: Some(1),
                            gap: None,
                            history: bytes::Bytes::from_static(b"OLD_DAEMON_HISTORY"),
                            pty_cols: Some(40),
                            pty_rows: Some(4),
                            history_segments: Vec::new(),
                            remote_generation: None,
                            binary_output: false,
                            vt_query_ownership: VtQueryOwnership::Client,
                        };
                        serde_json::to_writer(&mut wire, &attached).expect("attach reply");
                        wire.push(b'\n');
                        let output = DaemonStreamMessage::Output {
                            session_id: "s1".into(),
                            sequence: 2,
                            data: bytes::Bytes::from_static(b"\r\nLIVE_OUTPUT"),
                            metrics_read_unix_micros: None,
                        };
                        encode_daemon_stream_message(&output, false, &mut wire)
                            .expect("output frame");
                        writer.write_all(&wire).await.expect("attach stream");
                        // Hold the stream open until the subscriber detaches.
                        line.clear();
                        let _ = reader.read_line(&mut line).await;
                    }
                    other => panic!("unexpected request to the predecessor: {other:?}"),
                }
                requests.push(request);
            }
            requests
        });

        let client = DaemonClient::<RegisteredLifecycle>::new_with_socket(socket);
        let (upstream, initial) = tokio::time::timeout(
            Duration::from_secs(5),
            open_grid_upstream::<RegisteredLifecycle, TestGridMirror>(&client, "s1"),
        )
        .await
        .expect("bounded open")
        .expect("fallback opens");
        assert!(
            matches!(upstream, GridUpstream::Local { .. }),
            "capability absent must select the local parser"
        );
        let initial = grid_text(&initial.expect("local initial frame")).unwrap();
        assert!(
            initial.contains("OLD_DAEMON_HISTORY") && initial.contains("\"type\":\"grid\""),
            "{initial}"
        );

        let (frames_tx, mut frames_rx) = mpsc::unbounded_channel();
        let (commands, command_rx) = mpsc::unbounded_channel();
        let pump = tokio::spawn(pump_grid_stream(upstream, command_rx, move |text| {
            frames_tx.send(text).is_ok()
        }));
        let live = tokio::time::timeout(Duration::from_secs(5), frames_rx.recv())
            .await
            .expect("live frame within bound")
            .expect("stream open");
        assert!(live.contains("LIVE_OUTPUT"), "{live}");
        commands
            .send(GridCommand::Resize {
                cols: 20,
                rows: 2,
                after_sequence: None,
            })
            .unwrap();
        let resized = tokio::time::timeout(Duration::from_secs(5), frames_rx.recv())
            .await
            .expect("resize frame within bound")
            .expect("stream open");
        let resized: serde_json::Value = serde_json::from_str(&resized).unwrap();
        assert_eq!(
            (resized["cols"].as_u64(), resized["rows"].as_u64()),
            (Some(20), Some(2))
        );
        drop(commands);
        tokio::time::timeout(Duration::from_secs(5), pump)
            .await
            .expect("detach ends the pump")
            .unwrap();
        let requests = tokio::time::timeout(Duration::from_secs(5), predecessor)
            .await
            .expect("predecessor done")
            .unwrap();
        assert!(
            matches!(
                requests.as_slice(),
                [DaemonRequest::GetCapabilities, DaemonRequest::Attach { .. }]
            ),
            "{requests:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_grid_mirror_synchronizes_out_of_order_resize_and_deduplicates_output() {
        use std::time::Duration;

        let (msg_tx, msg_rx) = mpsc::channel(32);
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (frames_tx, mut frames_rx) = mpsc::unbounded_channel();
        let mirror = TestGridMirror::new_mirror(40, 10).unwrap();
        let upstream = GridUpstream::Local {
            mirror: Box::new(mirror),
            messages: msg_rx,
            last_sequence: 1,
            committed_geometry: (40, 10),
            _attachment: AbortOnDrop(tokio::spawn(std::future::pending())),
        };
        let pump = tokio::spawn(pump_grid_stream(upstream, cmd_rx, move |text| {
            frames_tx.send(text).is_ok()
        }));

        // Out-of-order sequenced resize arrives BEFORE Output seq=2 and seq=3.
        cmd_tx
            .send(GridCommand::Resize {
                cols: 100,
                rows: 30,
                after_sequence: Some(3),
            })
            .unwrap();
        msg_tx
            .send(DaemonStreamMessage::Output {
                session_id: "s1".into(),
                sequence: 2,
                data: bytes::Bytes::from_static(b"OLD_WIDTH|"),
                metrics_read_unix_micros: None,
            })
            .await
            .unwrap();
        // Duplicate/stale sequence 2 must be dropped (0 duplicated cells).
        msg_tx
            .send(DaemonStreamMessage::Output {
                session_id: "s1".into(),
                sequence: 2,
                data: bytes::Bytes::from_static(b"DUPLICATE|"),
                metrics_read_unix_micros: None,
            })
            .await
            .unwrap();
        msg_tx
            .send(DaemonStreamMessage::Output {
                session_id: "s1".into(),
                sequence: 3,
                data: bytes::Bytes::from_static(b"NEW_WIDTH"),
                metrics_read_unix_micros: None,
            })
            .await
            .unwrap();

        let f1: serde_json::Value = serde_json::from_str(
            &tokio::time::timeout(Duration::from_secs(5), frames_rx.recv())
                .await
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            (f1["cols"].as_u64(), f1["rows"].as_u64()),
            (Some(40), Some(10)),
            "seq=2 output must still render at pre-resize geometry"
        );
        assert_eq!(
            f1["lines"][0]["runs"][0]["text"].as_str(),
            Some("OLD_WIDTH|")
        );

        let f2: serde_json::Value = serde_json::from_str(
            &tokio::time::timeout(Duration::from_secs(5), frames_rx.recv())
                .await
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            (f2["cols"].as_u64(), f2["rows"].as_u64()),
            (Some(100), Some(30)),
            "seq=3 output must apply deferred resize(100, 30) right before feeding"
        );
        assert_eq!(
            f2["lines"][0]["runs"][0]["text"].as_str(),
            Some("OLD_WIDTH|NEW_WIDTH"),
            "duplicate seq=2 output must never be fed"
        );

        drop(cmd_tx);
        tokio::time::timeout(Duration::from_secs(5), pump)
            .await
            .unwrap()
            .unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_grid_mirror_lagged_interleaved_with_resize_rebuilds_at_latest_committed_geometry(
    ) {
        use ferryx_daemon_client::daemon::protocol::HistorySegmentWire;
        use std::time::Duration;

        let (msg_tx, msg_rx) = mpsc::channel(32);
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (frames_tx, mut frames_rx) = mpsc::unbounded_channel();
        let mirror = TestGridMirror::new_mirror(80, 24).unwrap();
        let upstream = GridUpstream::Local {
            mirror: Box::new(mirror),
            messages: msg_rx,
            last_sequence: 5,
            committed_geometry: (80, 24),
            _attachment: AbortOnDrop(tokio::spawn(std::future::pending())),
        };
        let pump = tokio::spawn(pump_grid_stream(upstream, cmd_rx, move |text| {
            frames_tx.send(text).is_ok()
        }));

        // Interleave a Lagged rebuild (whose segments ended at 90x25) with a newer Resize(132, 40).
        cmd_tx
            .send(GridCommand::Resize {
                cols: 132,
                rows: 40,
                after_sequence: None,
            })
            .unwrap();
        msg_tx
            .send(DaemonStreamMessage::Lagged {
                session_id: "s1".into(),
                requested_after_sequence: 5,
                available_from_sequence: 10,
                start_sequence: Some(10),
                end_sequence: Some(20),
                history: bytes::Bytes::from_static(b"SEG_A|SEG_B"),
                segments: vec![
                    HistorySegmentWire {
                        cols: Some(80),
                        rows: Some(24),
                        bytes: bytes::Bytes::from_static(b"SEG_A|"),
                    },
                    HistorySegmentWire {
                        cols: Some(90),
                        rows: Some(25),
                        bytes: bytes::Bytes::from_static(b"SEG_B"),
                    },
                ],
                replay_is_delta: Some(false),
            })
            .await
            .unwrap();
        // Stale Lagged (end_sequence 15 < 20) must be ignored without regressing.
        msg_tx
            .send(DaemonStreamMessage::Lagged {
                session_id: "s1".into(),
                requested_after_sequence: 5,
                available_from_sequence: 8,
                start_sequence: Some(8),
                end_sequence: Some(15),
                history: bytes::Bytes::from_static(b"STALE"),
                segments: Vec::new(),
                replay_is_delta: Some(false),
            })
            .await
            .unwrap();
        // Continuous delta Lagged (replay_is_delta = Some(true), 21..=22) must append without wiping.
        msg_tx
            .send(DaemonStreamMessage::Lagged {
                session_id: "s1".into(),
                requested_after_sequence: 20,
                available_from_sequence: 21,
                start_sequence: Some(21),
                end_sequence: Some(22),
                history: bytes::Bytes::from_static(b"|DELTA"),
                segments: Vec::new(),
                replay_is_delta: Some(true),
            })
            .await
            .unwrap();
        // Follow-up output at seq=23.
        msg_tx
            .send(DaemonStreamMessage::Output {
                session_id: "s1".into(),
                sequence: 23,
                data: bytes::Bytes::from_static(b"|TAIL"),
                metrics_read_unix_micros: None,
            })
            .await
            .unwrap();

        let mut frames = Vec::new();
        while frames.len() < 4 {
            let raw = tokio::time::timeout(Duration::from_secs(5), frames_rx.recv())
                .await
                .unwrap()
                .unwrap();
            let val: serde_json::Value = serde_json::from_str(&raw).unwrap();
            let text = val["lines"][0]["runs"][0]["text"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            frames.push((
                val["cols"].as_u64().unwrap(),
                val["rows"].as_u64().unwrap(),
                text,
            ));
            if frames.last().is_some_and(|(_, _, t)| t.ends_with("|TAIL")) {
                break;
            }
        }
        let last = frames.last().expect("final frame");
        assert_eq!(
            (last.0, last.1),
            (132, 40),
            "rebuilt mirror must converge at latest committed geometry (132, 40)"
        );
        assert_eq!(
            last.2, "SEG_A|SEG_B|DELTA|TAIL",
            "rebuild + delta + tail must preserve all rows without stale regression"
        );

        drop(cmd_tx);
        tokio::time::timeout(Duration::from_secs(5), pump)
            .await
            .unwrap()
            .unwrap();
    }
}
