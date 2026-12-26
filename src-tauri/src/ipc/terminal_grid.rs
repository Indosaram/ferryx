//! Desktop Tauri command shims for the local grid stream used by the DOM compatibility renderer.
//! Stream lifecycle, upstream fallback, pump loop, and daemon fallback tests live in
//! [`ferryx_native_terminal_host::terminal_grid`].

use std::sync::Arc;
use tauri::ipc::Channel;
use tauri::State;

use crate::daemon::client::ServerLifecycle;
use crate::daemon::DaemonClient;
use crate::ipc::IpcError;
use crate::native_terminal::NativeTerminalError;
use crate::remote::mirror::RemoteTerminalMirror;
use crate::remote::protocol::RemoteGridFrame;
use crate::terminal::output_hub::HistorySegment;
use ferryx_native_terminal_host::terminal_grid::{
    terminal_grid_attach, terminal_grid_detach, terminal_grid_resize, LocalGridMirror,
};

pub use ferryx_native_terminal_host::terminal_grid::TerminalGridStreams;

struct RemoteMirrorAdapter(RemoteTerminalMirror);

impl LocalGridMirror for RemoteMirrorAdapter {
    fn new_mirror(cols: u16, rows: u16) -> Result<Self, NativeTerminalError> {
        RemoteTerminalMirror::new(cols, rows).map(Self)
    }

    fn feed_segments(&mut self, segments: &[HistorySegment]) -> Result<(), NativeTerminalError> {
        self.0.feed_segments(segments)
    }

    fn feed(&mut self, bytes: &[u8]) -> Result<RemoteGridFrame, NativeTerminalError> {
        self.0.feed(bytes)
    }

    fn dimensions(&self) -> Result<(u16, u16), NativeTerminalError> {
        self.0.dimensions()
    }

    fn resize(&mut self, cols: u16, rows: u16) -> Result<RemoteGridFrame, NativeTerminalError> {
        self.0.resize(cols, rows)
    }

    fn full_frame(&mut self) -> Result<RemoteGridFrame, NativeTerminalError> {
        self.0.full_frame()
    }

    fn mark_activity(&mut self, now: std::time::Instant) {
        self.0.mark_activity(now);
    }

    fn compression_wakeup(&self, now: std::time::Instant) -> Option<std::time::Duration> {
        self.0.compression_wakeup(now)
    }

    fn run_due_compression(
        &mut self,
        now: std::time::Instant,
        enabled: bool,
    ) -> Result<(), NativeTerminalError> {
        self.0.run_due_compression(now, enabled).map(|_| ())
    }
}

/// Subscribes `channel` to grid frames for `session_id` and returns the stream id used to resize
/// and detach. The first frame is a full `grid` snapshot of the replayed history.
#[tauri::command]
pub async fn cmd_terminal_grid_attach(
    daemon_client: State<'_, Arc<DaemonClient>>,
    streams: State<'_, TerminalGridStreams>,
    session_id: String,
    channel: Channel<String>,
) -> Result<String, IpcError> {
    terminal_grid_attach::<ServerLifecycle, RemoteMirrorAdapter>(
        daemon_client.inner().as_ref(),
        streams.inner(),
        session_id,
        channel,
    )
    .await
}

/// Resizes the PTY and the stream's mirror so frames match the DOM grid geometry.
#[tauri::command]
pub async fn cmd_terminal_grid_resize(
    daemon_client: State<'_, Arc<DaemonClient>>,
    streams: State<'_, TerminalGridStreams>,
    stream_id: String,
    session_id: String,
    cols: u16,
    rows: u16,
) -> Result<(), IpcError> {
    terminal_grid_resize(
        daemon_client.inner().as_ref(),
        streams.inner(),
        stream_id,
        session_id,
        cols,
        rows,
    )
    .await
}

/// Stops one grid subscriber. The PTY session keeps running.
#[tauri::command]
pub async fn cmd_terminal_grid_detach(
    streams: State<'_, TerminalGridStreams>,
    stream_id: String,
) -> Result<(), IpcError> {
    terminal_grid_detach(streams.inner(), &stream_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferryx_native_terminal_host::terminal_grid::grid_text;

    #[test]
    fn grid_frames_use_the_remote_client_wire_shape() {
        let mut mirror = RemoteMirrorAdapter::new_mirror(12, 2).unwrap();
        let frame = mirror.feed(b"FALLBACK_OK").unwrap();
        let value: serde_json::Value = serde_json::from_str(&grid_text(&frame).unwrap()).unwrap();
        assert_eq!(value["type"], "grid");
        assert_eq!(value["cols"], 12);
        assert_eq!(value["rows"], 2);
    }
}
