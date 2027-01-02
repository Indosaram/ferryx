//! Sequenced attach stream pumping and viewer accounting.

use super::*;

/// The session output a stream pump forwards: its id, live broadcast and backing hub.
pub struct SequencedStream {
    pub session_id: String,
    pub rx: broadcast::Receiver<crate::terminal::output_hub::OutputChunk>,
    pub hub: Arc<TerminalOutputHub>,
}

/// What one attach stream asked for: no output frames, binary instead of JSON framing, and
/// replays without their flat history.
#[derive(Clone, Copy)]
pub struct StreamMode {
    pub control_only: bool,
    pub binary_output: bool,
    pub history_as_segments: bool,
}

/// Whether `ranges` cover `[0, len)` end to end, so the segments sliced from them carry every byte
/// of the flat history they were cut from.
pub(super) fn ranges_tile(
    ranges: &[crate::terminal::output_hub::HistoryRange],
    len: usize,
) -> bool {
    let mut next = 0;
    for range in ranges {
        if range.start != next || range.end < range.start {
            return false;
        }
        next = range.end;
    }
    next == len
}

/// What `pump_sequenced_stream_inner` streams besides the session output itself.
pub struct StreamOptions {
    /// Carried by the exit frame; captured before streaming because the PTY leaves the registry
    /// as soon as it exits.
    pub incarnation: Option<String>,
    pub exit_status: Option<crate::terminal::output_hub::ExitStatusSlot>,
    pub status_source: Option<StreamStatusSource>,
    /// Stream every non-output frame (status, agent state, gaps, exit) and drop output chunks and
    /// lag replays, so a subscriber that renders the bytes elsewhere costs no output encoding.
    pub control_only: bool,
    /// Write binary frames instead of JSON lines; set only for an attach whose `AttachOk` said so.
    pub binary_output: bool,
    /// Leave a lag replay's flat history out when its segments tile it (see
    /// `Attach::history_as_segments`).
    pub history_as_segments: bool,
    /// Screen readings for a pane that renders the stream (see [`ScreenReadings`]).
    pub screen: Option<ScreenReadings>,
}

/// The daemon's agent screen detection for one attach stream that renders the session.
///
/// The GUI runs no detection of its own: every reading the agent observer publishes for the
/// session (debounced output, its quiet timer, heartbeats) wakes this stream, which reads the
/// verdict from the daemon's screen mirror and sends it as an `AgentScreen` frame. The pane drops
/// repeats and any reading while the agent reports its own state, as it did for its own detection.
pub struct ScreenReadings {
    pub(super) readings: broadcast::Receiver<crate::agent_control::events::AgentObservation>,
    /// The last detected activity, the detector's hysteresis input.
    pub(super) last: Option<crate::agent_detect::AgentActivity>,
}

impl ScreenReadings {
    pub(super) fn new(
        readings: broadcast::Receiver<crate::agent_control::events::AgentObservation>,
    ) -> Self {
        Self {
            readings,
            last: None,
        }
    }

    pub(super) fn detect(
        &self,
        hub: &TerminalOutputHub,
        session_id: &str,
    ) -> Option<crate::agent_detect::Detection> {
        let screen = hub.visible_screen_text(session_id)?;
        let input = crate::agent_detect::ScreenInput {
            rows: screen.text.lines().map(str::to_string).collect(),
            title: screen.title,
        };
        crate::agent_detect::default_engine().detect(&input, self.last)
    }

    /// The screen's activity and agent now, or `None` when no agent rule matches the screen.
    pub(super) fn reading<'s>(
        &mut self,
        hub: &TerminalOutputHub,
        session_id: &'s str,
    ) -> Option<DaemonStreamMessage<'s>> {
        let found = self.detect(hub, session_id)?;
        self.last = Some(found.state);
        Some(DaemonStreamMessage::AgentScreen {
            session_id: Cow::Borrowed(session_id),
            state: Some(Cow::Borrowed(found.state.as_str())),
            agent: Some(Cow::Owned(found.manifest_id)),
            rule_id: Some(Cow::Owned(found.rule_id)),
        })
    }

    /// The agent the screen names, sent ahead of a report whose own agent is an engine or absent,
    /// so the pane resolves the identity from the screen as of this report.
    pub(super) fn identity<'s>(
        &self,
        hub: &TerminalOutputHub,
        session_id: &'s str,
        reported_agent: Option<&str>,
    ) -> Option<DaemonStreamMessage<'s>> {
        if !reported_agent.is_none_or(crate::agent_detect::is_engine_owned_identity) {
            return None;
        }
        Some(DaemonStreamMessage::AgentScreen {
            session_id: Cow::Borrowed(session_id),
            state: None,
            agent: self
                .detect(hub, session_id)
                .map(|found| Cow::Owned(found.manifest_id)),
            rule_id: None,
        })
    }
}

#[derive(Default)]
pub(super) struct StreamAttachmentState {
    pub(super) counts: HashMap<String, crate::daemon::protocol::StreamAttachmentCounts>,
    pub(super) grid_viewers: HashMap<String, usize>,
    /// Sessions whose desktop native surface is currently background-detached (hidden) while
    /// keeping its daemon `Attach` stream alive for instant tab-switch reattach.
    pub(super) desktop_hidden: HashSet<String>,
}

/// Live local attach streams per session, split by whether they carry output. `DescribeSession`
/// reports it so a client can prove how many output-carrying streams a session really has.
#[derive(Default)]
pub(super) struct StreamAttachmentRegistry(pub(super) Mutex<StreamAttachmentState>);

impl StreamAttachmentRegistry {
    pub(super) fn track<'a>(
        &'a self,
        server: &'a DaemonServer,
        session_id: &str,
        control_only: bool,
    ) -> StreamAttachmentGuard<'a> {
        {
            let mut state = self.0.lock();
            let entry = state.counts.entry(session_id.to_owned()).or_default();
            if control_only {
                entry.control += 1;
            } else {
                entry.output += 1;
            }
        }
        if !control_only {
            server.sync_remote_output_demand(session_id);
        }
        StreamAttachmentGuard {
            server,
            session_id: session_id.to_owned(),
            control_only,
        }
    }

    pub(super) fn track_grid<'a>(
        &'a self,
        server: &'a DaemonServer,
        session_id: &str,
    ) -> GridViewerGuard<'a> {
        {
            let mut state = self.0.lock();
            *state.grid_viewers.entry(session_id.to_owned()).or_insert(0) += 1;
        }
        server.sync_remote_output_demand(session_id);
        GridViewerGuard {
            server,
            session_id: session_id.to_owned(),
        }
    }

    pub(super) fn set_desktop_visibility(&self, session_id: &str, visible: bool) {
        let mut state = self.0.lock();
        if visible {
            state.desktop_hidden.remove(session_id);
        } else {
            state.desktop_hidden.insert(session_id.to_owned());
        }
    }

    pub(super) fn clear_session(&self, session_id: &str) {
        self.0.lock().desktop_hidden.remove(session_id);
    }

    pub(super) fn has_active_viewer(
        &self,
        session_id: &str,
        active_selection: Option<&str>,
    ) -> bool {
        if active_selection == Some(session_id) {
            return true;
        }
        let state = self.0.lock();
        if state.grid_viewers.get(session_id).copied().unwrap_or(0) > 0 {
            return true;
        }
        let output_streams = state.counts.get(session_id).map(|c| c.output).unwrap_or(0);
        if state.desktop_hidden.contains(session_id) {
            output_streams > 1
        } else {
            output_streams > 0
        }
    }

    pub(super) fn counts(
        &self,
        session_id: &str,
    ) -> crate::daemon::protocol::StreamAttachmentCounts {
        self.0
            .lock()
            .counts
            .get(session_id)
            .copied()
            .unwrap_or_default()
    }
}

/// Counts one attach stream for as long as its pump runs.
pub(super) struct StreamAttachmentGuard<'a> {
    pub(super) server: &'a DaemonServer,
    pub(super) session_id: String,
    pub(super) control_only: bool,
}

impl Drop for StreamAttachmentGuard<'_> {
    fn drop(&mut self) {
        {
            let mut state = self.server.stream_attachments.0.lock();
            if let Some(entry) = state.counts.get_mut(&self.session_id) {
                if self.control_only {
                    entry.control = entry.control.saturating_sub(1);
                } else {
                    entry.output = entry.output.saturating_sub(1);
                }
                if entry.output == 0 && entry.control == 0 {
                    state.counts.remove(&self.session_id);
                }
            }
        }
        if !self.control_only {
            self.server.sync_remote_output_demand(&self.session_id);
        }
    }
}

/// Counts one `SubscribeGrid` stream for as long as it runs.
pub(super) struct GridViewerGuard<'a> {
    pub(super) server: &'a DaemonServer,
    pub(super) session_id: String,
}

impl Drop for GridViewerGuard<'_> {
    fn drop(&mut self) {
        {
            let mut state = self.server.stream_attachments.0.lock();
            if let Some(count) = state.grid_viewers.get_mut(&self.session_id) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    state.grid_viewers.remove(&self.session_id);
                }
            }
        }
        self.server.sync_remote_output_demand(&self.session_id);
    }
}

/// Optional status watch stream interleaved directly inside `pump_sequenced_stream_inner`,
/// avoiding an intermediate `tokio::io::duplex` + `BufReader::lines()` wrapper per subscriber.
pub enum StreamStatusSource {
    Paired {
        updates:
            tokio::sync::watch::Receiver<crate::terminal::paired_runtime::PairedRecoveryOutcome>,
        descriptor: crate::terminal::paired_daemon::Descriptor,
        initial: Box<crate::terminal::paired_runtime::PairedRecoveryOutcome>,
        /// Encoded bytes of the last frame this stream wrote; a repeat is not sent again.
        last_frame: Vec<u8>,
    },
    Remote {
        updates: tokio::sync::watch::Receiver<crate::terminal::remote::RemoteSessionDetails>,
        /// Details behind the last frame this stream wrote; `None` until the first one.
        last_written: Option<Box<crate::terminal::remote::RemoteSessionDetails>>,
    },
}

impl StreamStatusSource {
    pub(super) async fn changed(&mut self) -> Result<(), tokio::sync::watch::error::RecvError> {
        match self {
            Self::Paired { updates, .. } => updates.changed().await,
            Self::Remote { updates, .. } => updates.changed().await,
        }
    }

    /// Encodes the current status into `buf`. False ends the stream; true with an empty `buf`
    /// means the status matches the last frame written (output cursor aside) and nothing is sent.
    pub fn write_current_frame(
        &mut self,
        session_id: &str,
        binary: bool,
        buf: &mut Vec<u8>,
    ) -> bool {
        buf.clear();
        match self {
            Self::Paired {
                updates,
                descriptor,
                initial,
                last_frame,
            } => {
                let outcome = updates.borrow_and_update().clone();
                if outcome.backend_session_id != initial.backend_session_id
                    || outcome.daemon_epoch != initial.daemon_epoch
                    || outcome.incarnation != initial.incarnation
                {
                    return false;
                }
                let (state, failure) = outcome.connection();
                if state == crate::terminal::remote::RemoteConnectionState::Connected
                    && outcome.generation.is_none()
                {
                    return false;
                }
                let status = DaemonStreamMessage::RemoteStatus {
                    session_id: Cow::Borrowed(session_id),
                    state,
                    generation: outcome.generation.unwrap_or(0),
                    failure,
                    replay_gap: None,
                    descriptor: Some(serde_json::json!({
                        "backendSessionId": outcome.backend_session_id,
                        "hostId": descriptor.host_id,
                        "target": descriptor.target,
                        "incarnation": outcome.incarnation,
                        "daemonEpoch": outcome.daemon_epoch,
                    })),
                };
                if crate::daemon::protocol::encode_daemon_stream_message(&status, binary, buf)
                    .is_err()
                {
                    return false;
                }
                if *buf == *last_frame {
                    buf.clear();
                    return true;
                }
                last_frame.clone_from(buf);
            }
            Self::Remote {
                updates,
                last_written,
            } => {
                let details = updates.borrow_and_update().clone();
                let unchanged = last_written.as_mut().is_some_and(|last| {
                    last.descriptor.remote_cursor = details.descriptor.remote_cursor;
                    last.state == details.state
                        && last.generation == details.generation
                        && last.failure == details.failure
                        && last.replay_gap == details.replay_gap
                        && last.descriptor == details.descriptor
                });
                if unchanged {
                    return true;
                }
                *last_written = Some(Box::new(details.clone()));
                let status = DaemonStreamMessage::RemoteStatus {
                    session_id: Cow::Borrowed(session_id),
                    state: details.state,
                    generation: details.generation,
                    failure: details.failure,
                    replay_gap: details.replay_gap,
                    descriptor: Some(serde_json::json!(details.descriptor)),
                };
                if crate::daemon::protocol::encode_daemon_stream_message(&status, binary, buf)
                    .is_err()
                {
                    return false;
                }
            }
        }
        true
    }
}

impl DaemonServer {
    pub async fn pump_sequenced_stream<W>(
        session_id: String,
        rx: broadcast::Receiver<crate::terminal::output_hub::OutputChunk>,
        hub: Arc<TerminalOutputHub>,
        writer: W,
    ) where
        W: tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        let exit_status = hub.exit_status(&session_id);
        Self::pump_sequenced_stream_with_agent_state(
            SequencedStream {
                session_id,
                rx,
                hub,
            },
            writer,
            None,
            None::<tokio::io::Empty>,
            None,
            exit_status,
        )
        .await
    }

    pub async fn pump_session_stream<W, R>(
        &self,
        stream: SequencedStream,
        writer: W,
        agent_rx: Option<AgentStateSubscription>,
        client_reader: Option<R>,
        exit_status: Option<crate::terminal::output_hub::ExitStatusSlot>,
        mode: StreamMode,
    ) where
        W: tokio::io::AsyncWrite + Unpin + Send + 'static,
        R: tokio::io::AsyncRead + Unpin + Send,
    {
        let SequencedStream {
            session_id,
            rx,
            hub,
        } = stream;
        // Captured before streaming: the PTY leaves the registry as soon as it exits, which is
        // exactly when the exit frame that must carry this incarnation is written.
        let incarnation = self
            .terminal_service
            .get_session(&session_id)
            .and_then(|session| session.incarnation().map(str::to_owned));
        let paired = self.terminal_service.paired();
        let status_source = if let Some(updates) = paired.subscribe_recovery_outcome(&session_id) {
            let Some(descriptor) = paired.descriptor(&session_id) else {
                return;
            };
            let initial = updates.borrow().clone();
            if descriptor.target.daemon_epoch.0.to_string() != initial.daemon_epoch {
                return;
            }
            Some(StreamStatusSource::Paired {
                updates,
                descriptor,
                initial: Box::new(initial),
                last_frame: Vec::new(),
            })
        } else if let Ok(updates) = self.terminal_service.remote().subscribe_status(&session_id) {
            Some(StreamStatusSource::Remote {
                updates,
                last_written: None,
            })
        } else {
            None
        };
        // Only a stream that renders the session carries screen readings: a control-only stream
        // feeds no terminal, and a stream without agent state is not a pane's.
        let screen = (agent_rx.is_some() && !mode.control_only)
            .then(|| ScreenReadings::new(self.remote_state.agent_events.subscribe()));
        Self::pump_sequenced_stream_inner(
            SequencedStream {
                session_id,
                rx,
                hub,
            },
            writer,
            agent_rx,
            client_reader,
            StreamOptions {
                incarnation,
                exit_status,
                status_source,
                control_only: mode.control_only,
                binary_output: mode.binary_output,
                history_as_segments: mode.history_as_segments,
                screen,
            },
        )
        .await;
    }

    pub async fn pump_sequenced_stream_with_agent_state<W, R>(
        stream: SequencedStream,
        writer: W,
        agent_state_rx: Option<AgentStateSubscription>,
        client_reader: Option<R>,
        incarnation: Option<String>,
        exit_status: Option<crate::terminal::output_hub::ExitStatusSlot>,
    ) where
        W: tokio::io::AsyncWrite + Unpin + Send + 'static,
        R: tokio::io::AsyncRead + Unpin + Send,
    {
        Self::pump_sequenced_stream_inner(
            stream,
            writer,
            agent_state_rx,
            client_reader,
            StreamOptions {
                incarnation,
                exit_status,
                status_source: None,
                control_only: false,
                binary_output: false,
                history_as_segments: false,
                screen: None,
            },
        )
        .await
    }

    pub async fn pump_sequenced_stream_inner<W, R>(
        stream: SequencedStream,
        writer: W,
        mut agent_state_rx: Option<AgentStateSubscription>,
        mut client_reader: Option<R>,
        options: StreamOptions,
    ) where
        W: tokio::io::AsyncWrite + Unpin + Send + 'static,
        R: tokio::io::AsyncRead + Unpin + Send,
    {
        use crate::daemon::protocol::encode_daemon_stream_message as encode_stream_message;
        let StreamOptions {
            incarnation,
            exit_status,
            mut status_source,
            control_only,
            binary_output,
            history_as_segments,
            mut screen,
        } = options;
        let SequencedStream {
            session_id,
            mut rx,
            hub,
        } = stream;
        // The drain below stops absorbing chunks once a batch reaches this many bytes.
        const BATCH_FLUSH_BUDGET_BYTES: usize = 64 * 1024;
        // A batch is at most the budget plus one more PTY read (16 KiB) and its binary frame
        // prefix. Sized for that, the whole batch leaves in one write; the default 8 KiB buffer
        // sent every chunk of 8 KiB or more as a header write plus a payload write and never
        // coalesced a burst. A control stream writes no output, so it keeps the small buffer.
        let writer_capacity = if control_only {
            8 * 1024
        } else {
            BATCH_FLUSH_BUDGET_BYTES
                + 16 * 1024
                + crate::daemon::protocol::BINARY_STREAM_HEADER_BYTES
                + 8
        };
        let mut writer = BufWriter::with_capacity(writer_capacity, writer);
        // Reused serialization buffer: one allocation serves the whole stream instead of a
        // fresh String per frame (audit H2: optimized payload encoding). Shrink back after a
        // large burst or lag-snapshot frame so one spike cannot pin megabytes per subscriber.
        let mut frame_buf = Vec::with_capacity(8 * 1024);
        #[inline]
        fn reset_frame_buf(buf: &mut Vec<u8>) {
            buf.clear();
            if buf.capacity() > 128 * 1024 {
                buf.shrink_to(64 * 1024);
            }
        }
        /// Buffers one output chunk: a JSON line, or a binary header followed by the chunk bytes
        /// copied straight from the shared chunk (never base64). Returns the wire bytes buffered.
        async fn write_output<W: tokio::io::AsyncWrite + Unpin>(
            writer: &mut BufWriter<W>,
            frame_buf: &mut Vec<u8>,
            session_id: &str,
            chunk: &crate::terminal::output_hub::OutputChunk,
            binary: bool,
        ) -> Option<usize> {
            frame_buf.clear();
            if binary {
                crate::daemon::protocol::encode_binary_output_prefix(
                    frame_buf,
                    chunk.sequence,
                    chunk.metrics_read_unix_micros,
                    chunk.bytes.len(),
                )
                .ok()?;
                writer.write_all(frame_buf).await.ok()?;
                writer.write_all(&chunk.bytes).await.ok()?;
                return Some(frame_buf.len() + chunk.bytes.len());
            }
            let msg = DaemonStreamMessage::Output {
                session_id: Cow::Borrowed(session_id),
                sequence: chunk.sequence,
                data: Bytes::copy_from_slice(&chunk.bytes),
                metrics_read_unix_micros: chunk.metrics_read_unix_micros,
            };
            encode_stream_message(&msg, false, frame_buf).ok()?;
            writer.write_all(frame_buf).await.ok()?;
            Some(frame_buf.len())
        }
        if let Some(source) = status_source.as_mut() {
            if !source.write_current_frame(&session_id, binary_output, &mut frame_buf) {
                return;
            }
            if writer.write_all(&frame_buf).await.is_err() || writer.flush().await.is_err() {
                return;
            }
            reset_frame_buf(&mut frame_buf);
        }
        /// Writes and flushes one non-output frame. False once the client is gone.
        async fn write_frame<W: tokio::io::AsyncWrite + Unpin>(
            writer: &mut BufWriter<W>,
            frame_buf: &mut Vec<u8>,
            msg: &DaemonStreamMessage<'_>,
            binary: bool,
        ) -> bool {
            frame_buf.clear();
            let written = encode_stream_message(msg, binary, frame_buf).is_ok()
                && writer.write_all(frame_buf).await.is_ok()
                && writer.flush().await.is_ok();
            reset_frame_buf(frame_buf);
            written
        }
        let snapshot_agent = agent_state_rx
            .as_ref()
            .and_then(|subscription| subscription.snapshot.as_ref())
            .map(|snapshot| snapshot.agent.as_deref());
        if let (Some(screen), Some(agent)) = (screen.as_ref(), snapshot_agent) {
            if let Some(msg) = screen.identity(&hub, &session_id, agent) {
                if !write_frame(&mut writer, &mut frame_buf, &msg, binary_output).await {
                    return;
                }
            }
        }
        if let Some(snapshot) = agent_state_rx
            .as_ref()
            .and_then(|subscription| subscription.snapshot.as_ref())
        {
            let (provider_session, state_source) = crate::daemon::agent_state::wire_identity(
                snapshot,
                agent_state_rx
                    .as_ref()
                    .is_some_and(|subscription| subscription.snapshot_launch_argv),
            );
            let msg = DaemonStreamMessage::AgentState {
                session_id: Cow::Borrowed(&snapshot.session_id),
                state: Cow::Borrowed(&snapshot.state),
                agent: snapshot.agent.as_deref().map(Cow::Borrowed),
                provider_session,
                detail: snapshot.detail.as_deref().map(Cow::Borrowed),
                is_snapshot: true,
                origin: snapshot.origin,
                state_source,
                outcome: snapshot.outcome,
                kind: snapshot.kind,
                last_action: agent_state_rx
                    .as_ref()
                    .and_then(|subscription| subscription.snapshot_last_action.as_deref())
                    .map(Cow::Borrowed),
            };
            if encode_stream_message(&msg, binary_output, &mut frame_buf).is_err() {
                return;
            }
            if writer.write_all(&frame_buf).await.is_err() || writer.flush().await.is_err() {
                return;
            }
            reset_frame_buf(&mut frame_buf);
        }
        // The screen as the pane attaches, so an agent already on screen is shown at once.
        if let Some(msg) = screen
            .as_mut()
            .and_then(|screen| screen.reading(&hub, &session_id))
        {
            if !write_frame(&mut writer, &mut frame_buf, &msg, binary_output).await {
                return;
            }
        }
        let mut last_seen_sequence: Option<u64> = None;
        // A signal drained from `rx` (lag or close) that must be processed by the main
        // loop on the next iteration instead of inside the batch drain.
        let mut pending: Option<
            Result<crate::terminal::output_hub::OutputChunk, broadcast::error::RecvError>,
        > = None;

        let mut disconnect_buf = [0u8; 1];

        loop {
            let received = match pending.take() {
                Some(received) => received,
                None => {
                    tokio::select! {
                        biased;
                        disconnect = async {
                            match client_reader.as_mut() {
                                Some(r) => r.read(&mut disconnect_buf).await,
                                None => std::future::pending().await,
                            }
                        } => {
                            match disconnect {
                                Ok(0) | Err(_) => {
                                    tracing::debug!(session_id = %session_id, "Client disconnected from attach stream");
                                    break;
                                }
                                Ok(_) => {
                                    // Unexpected client data on output stream; terminate stream
                                    tracing::debug!(session_id = %session_id, "Unexpected client data on attach stream");
                                    break;
                                }
                            }
                        }
                        status_changed = async {
                            match status_source.as_mut() {
                                Some(source) => source.changed().await,
                                None => std::future::pending().await,
                            }
                        } => {
                            match status_changed {
                                Ok(()) => {
                                    let Some(source) = status_source.as_mut() else {
                                        break;
                                    };
                                    if !source.write_current_frame(&session_id, binary_output, &mut frame_buf) {
                                        break;
                                    }
                                    if !frame_buf.is_empty()
                                        && (writer.write_all(&frame_buf).await.is_err()
                                            || writer.flush().await.is_err())
                                    {
                                        break;
                                    }
                                    reset_frame_buf(&mut frame_buf);
                                }
                                Err(_) => {
                                    let _ = writer.flush().await;
                                    break;
                                }
                            }
                            continue;
                        }
                        report = async {
                            match agent_state_rx.as_mut() {
                                Some(subscription) => subscription.receiver.recv().await,
                                None => std::future::pending().await,
                            }
                        } => {
                            match report {
                                Ok(report) if report.state.session_id == session_id => {
                                    if let Some(msg) = screen
                                        .as_ref()
                                        .and_then(|screen| screen.identity(&hub, &session_id, report.state.agent.as_deref()))
                                    {
                                        if !write_frame(&mut writer, &mut frame_buf, &msg, binary_output).await {
                                            break;
                                        }
                                    }
                                    let (provider_session, state_source) =
                                        crate::daemon::agent_state::wire_identity(&report.state, report.launch_argv);
                                    let msg = DaemonStreamMessage::AgentState {
                                        session_id: Cow::Borrowed(&session_id),
                                        state: Cow::Borrowed(&report.state.state),
                                        agent: report.state.agent.as_deref().map(Cow::Borrowed),
                                        provider_session,
                                        detail: report.state.detail.as_deref().map(Cow::Borrowed),
                                        is_snapshot: report.is_snapshot,
                                        origin: report.state.origin,
                                        state_source,
                                        outcome: report.state.outcome,
                                        kind: report.state.kind,
                                        last_action: report.last_action.as_deref().map(Cow::Borrowed),
                                    };
                                    frame_buf.clear();
                                    if encode_stream_message(&msg, binary_output, &mut frame_buf).is_err() {
                                        break;
                                    }
                                    if writer.write_all(&frame_buf).await.is_err() {
                                        break;
                                    }
                                    if writer.flush().await.is_err() {
                                        break;
                                    }
                                    reset_frame_buf(&mut frame_buf);
                                }
                                Ok(_) => {}
                                Err(broadcast::error::RecvError::Lagged(_)) => {
                                    if let Some(subscription) = agent_state_rx.as_mut() {
                                        if let Some(current) = subscription.resynchronize(&session_id) {
                                            if let Some(msg) = screen
                                                .as_ref()
                                                .and_then(|screen| screen.identity(&hub, &session_id, current.agent.as_deref()))
                                            {
                                                if !write_frame(&mut writer, &mut frame_buf, &msg, binary_output).await {
                                                    break;
                                                }
                                            }
                                            let (provider_session, state_source) =
                                                crate::daemon::agent_state::wire_identity(&current, subscription.snapshot_launch_argv);
                                            let msg = DaemonStreamMessage::AgentState {
                                                session_id: Cow::Borrowed(&session_id),
                                                state: Cow::Borrowed(&current.state),
                                                agent: current.agent.as_deref().map(Cow::Borrowed),
                                                provider_session,
                                                detail: current.detail.as_deref().map(Cow::Borrowed),
                                                is_snapshot: true,
                                                origin: current.origin,
                                                state_source,
                                                outcome: current.outcome,
                                                kind: current.kind,
                                                last_action: subscription.snapshot_last_action.as_deref().map(Cow::Borrowed),
                                            };
                                            frame_buf.clear();
                                            if encode_stream_message(&msg, binary_output, &mut frame_buf).is_err() { break; }
                                            if writer.write_all(&frame_buf).await.is_err() || writer.flush().await.is_err() { break; }
                                            reset_frame_buf(&mut frame_buf);
                                        }
                                    }
                                }
                                Err(broadcast::error::RecvError::Closed) => break,
                            }
                            continue;
                        }
                        reading = async {
                            match screen.as_mut() {
                                Some(screen) => screen.readings.recv().await,
                                None => std::future::pending().await,
                            }
                        } => {
                            match reading {
                                Ok(reading) if reading.session_id != session_id => continue,
                                // A lagged receiver missed only wake-ups; the mirror is current.
                                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                                Err(broadcast::error::RecvError::Closed) => {
                                    screen = None;
                                    continue;
                                }
                            }
                            if let Some(msg) = screen.as_mut().and_then(|screen| screen.reading(&hub, &session_id)) {
                                if !write_frame(&mut writer, &mut frame_buf, &msg, binary_output).await {
                                    break;
                                }
                            }
                            continue;
                        }
                        output = rx.recv() => output,
                    }
                }
            };

            match received {
                Ok(chunk) => {
                    if let Some(gap) = &chunk.replay_gap {
                        let msg = DaemonStreamMessage::Gap {
                            session_id: Cow::Borrowed(&session_id),
                            requested_after_sequence: gap.requested_after_sequence,
                            available_from_sequence: gap.available_from_sequence,
                        };
                        frame_buf.clear();
                        if encode_stream_message(&msg, binary_output, &mut frame_buf).is_err() {
                            break;
                        }
                        if writer.write_all(&frame_buf).await.is_err()
                            || writer.flush().await.is_err()
                        {
                            break;
                        }
                        reset_frame_buf(&mut frame_buf);
                        // A lossy replay carries its text in the same chunk as the gap.
                        if chunk.bytes.is_empty() {
                            last_seen_sequence = Some(chunk.sequence);
                            continue;
                        }
                    }
                    if last_seen_sequence.is_some_and(|last| chunk.sequence <= last) {
                        continue;
                    }
                    last_seen_sequence = Some(chunk.sequence);
                    if control_only {
                        continue;
                    }
                    let Some(first_bytes) = write_output(
                        &mut writer,
                        &mut frame_buf,
                        &session_id,
                        &chunk,
                        binary_output,
                    )
                    .await
                    else {
                        break;
                    };

                    // Drain-then-flush (audit M5): absorb any immediately-available output
                    // chunks into the buffered writer before flushing, so a burst costs one
                    // flush per batch instead of one per chunk. Flushing when the queue is
                    // empty keeps interactive latency at a single batch interval.
                    let mut batched_bytes = first_bytes;
                    let mut write_failed = false;
                    while batched_bytes < BATCH_FLUSH_BUDGET_BYTES {
                        match rx.try_recv() {
                            Ok(next) => {
                                if next.replay_gap.is_some() {
                                    pending = Some(Ok(next));
                                    break;
                                }
                                if last_seen_sequence.is_some_and(|last| next.sequence <= last) {
                                    continue;
                                }
                                last_seen_sequence = Some(next.sequence);
                                match write_output(
                                    &mut writer,
                                    &mut frame_buf,
                                    &session_id,
                                    &next,
                                    binary_output,
                                )
                                .await
                                {
                                    Some(written) => batched_bytes += written,
                                    None => {
                                        write_failed = true;
                                        break;
                                    }
                                }
                            }
                            Err(broadcast::error::TryRecvError::Empty) => break,
                            Err(broadcast::error::TryRecvError::Closed) => {
                                pending = Some(Err(broadcast::error::RecvError::Closed));
                                break;
                            }
                            Err(broadcast::error::TryRecvError::Lagged(n)) => {
                                pending = Some(Err(broadcast::error::RecvError::Lagged(n)));
                                break;
                            }
                        }
                    }
                    if write_failed {
                        break;
                    }
                    if writer.flush().await.is_err() {
                        break;
                    }
                    reset_frame_buf(&mut frame_buf);
                }
                Err(broadcast::error::RecvError::Lagged(_)) if control_only => {
                    // The receiver already skipped past the lost chunks; a control stream has no
                    // output to resynchronize, and its gaps and exit still arrive in order.
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    // Re-subscribe with sequence after last_seen_sequence to recover replay gap
                    if let Some((att, history_ranges)) =
                        hub.subscribe_with_sequence_ranges(&session_id, last_seen_sequence)
                    {
                        rx = att.receiver;
                        // Captured before `last_seen_sequence` is overwritten below: a delta claim
                        // is only meaningful relative to what this subscriber actually asked for.
                        // A `None` request is a full-history replay, never a delta, no matter what
                        // the snapshot's gap field says.
                        let requested_cursor = last_seen_sequence;
                        let requested_after_sequence = last_seen_sequence.unwrap_or(0);
                        if att.snapshot.history_end_sequence.is_some() {
                            last_seen_sequence = att.snapshot.history_end_sequence;
                        }
                        let available_from_sequence = att
                            .snapshot
                            .gap
                            .as_ref()
                            .map(|gap| gap.available_from_sequence)
                            .or(att.snapshot.history_start_sequence)
                            .unwrap_or_else(|| requested_after_sequence.saturating_add(1));
                        let lag_history = Bytes::from(att.snapshot.history);
                        let segments = history_ranges
                            .iter()
                            .map(|r| HistorySegmentWire {
                                cols: r.cols,
                                rows: r.rows,
                                bytes: lag_history.slice(r.start..r.end),
                            })
                            .collect();
                        // A client that asked for the history once gets it as the segments alone,
                        // provided they carry every byte of it.
                        let history = if history_as_segments
                            && ranges_tile(&history_ranges, lag_history.len())
                        {
                            Bytes::new()
                        } else {
                            lag_history
                        };
                        let msg = DaemonStreamMessage::Lagged {
                            session_id: Cow::Borrowed(&session_id),
                            requested_after_sequence,
                            available_from_sequence,
                            start_sequence: att.snapshot.history_start_sequence,
                            end_sequence: att.snapshot.history_end_sequence,
                            history,
                            segments,
                            replay_is_delta: Some(
                                requested_cursor.is_some() && att.snapshot.gap.is_none(),
                            ),
                        };
                        frame_buf.clear();
                        if encode_stream_message(&msg, binary_output, &mut frame_buf).is_err() {
                            break;
                        }
                        if writer.write_all(&frame_buf).await.is_err() {
                            break;
                        }
                        if writer.flush().await.is_err() {
                            break;
                        }
                        reset_frame_buf(&mut frame_buf);
                    }
                }
                Err(broadcast::error::RecvError::Closed) => {
                    // A local PTY records its exit status before its output closes; `None` means
                    // the status is unknown (closed by request, adopted child, remote session).
                    let msg = DaemonStreamMessage::Exit {
                        session_id: Cow::Borrowed(&session_id),
                        exit_code: exit_status.as_ref().and_then(|status| *status.read()),
                        incarnation: incarnation.as_deref().map(Cow::Borrowed),
                    };
                    frame_buf.clear();
                    if encode_stream_message(&msg, binary_output, &mut frame_buf).is_ok() {
                        let _ = writer.write_all(&frame_buf).await;
                        let _ = writer.flush().await;
                    }
                    break;
                }
            }
        }
    }
}
