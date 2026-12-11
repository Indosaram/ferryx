//! Local grid stream for the DOM compatibility renderer.
//!
//! When the native renderer is unavailable (no GPU adapter), the pane renders the same JSON grid
//! frames the remote client consumes (`ui/src/remote/terminalGridProtocol.ts`), produced by the
//! daemon's shared screen mirror. The session itself is not
//! touched: detaching a stream only stops this subscriber.

use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;
use tauri::ipc::Channel;
use tauri::State;
use tokio::sync::mpsc;

use crate::daemon::DaemonClient;
use crate::ipc::IpcError;
#[cfg(test)]
use crate::remote::mirror::RemoteTerminalMirror;
use crate::remote::protocol::RemoteGridFrame;

const GRID_MAX_COLS: u16 = 512;
const GRID_MAX_ROWS: u16 = 256;

enum GridCommand {
    Resize(u16, u16),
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

fn grid_text(frame: &RemoteGridFrame) -> Option<String> {
    serde_json::to_string(frame).ok()
}

fn clamp_geometry(cols: u16, rows: u16) -> (u16, u16) {
    (cols.clamp(1, GRID_MAX_COLS), rows.clamp(1, GRID_MAX_ROWS))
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
    let (mut messages, upstream) = daemon_client.subscribe_grid(&session_id, GRID_MAX_COLS, GRID_MAX_ROWS).await?;

    let stream_id = uuid::Uuid::new_v4().to_string();
    let (command_tx, mut command_rx) = mpsc::unbounded_channel();
    // The task prunes its own entry on the way out: without this, every exited session's stream
    // (and its command sender) stays in the map until an explicit detach that may never come.
    let registry = Arc::clone(&streams.streams);
    let owned_stream_id = stream_id.clone();
    let exited = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let task_exited = Arc::clone(&exited);
    let task = tokio::spawn(async move {
        loop {
            tokio::select! {
                command = command_rx.recv() => match command {
                    Some(GridCommand::Resize(cols, rows)) => {
                        if upstream.send((cols, rows)).await.is_err() { break; }
                    }
                    None => break,
                },
                frame = messages.recv() => {
                    let Some(frame) = frame else { break; };
                    let Some(text) = grid_text(&frame) else { break; };
                    if channel.send(text).is_err() { break; }
                }
            }
        }
        task_exited.store(true, std::sync::atomic::Ordering::Release);
        registry.lock().remove(&owned_stream_id);
    });
    {
        let mut map = streams.streams.lock();
        map.insert(
            stream_id.clone(),
            GridStream { commands: command_tx, task, exited: Arc::clone(&exited) },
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
#[tauri::command]
pub async fn cmd_terminal_grid_resize(
    daemon_client: State<'_, Arc<DaemonClient>>,
    streams: State<'_, TerminalGridStreams>,
    stream_id: String,
    session_id: String,
    cols: u16,
    rows: u16,
) -> Result<(), IpcError> {
    let (cols, rows) = clamp_geometry(cols, rows);
    daemon_client.resize_terminal(&session_id, cols, rows).await?;
    if let Some(stream) = streams.streams.lock().get(&stream_id) {
        let _ = stream.commands.send(GridCommand::Resize(cols, rows));
    }
    Ok(())
}

/// Stops one grid subscriber. The PTY session keeps running.
#[tauri::command]
pub async fn cmd_terminal_grid_detach(
    streams: State<'_, TerminalGridStreams>,
    stream_id: String,
) -> Result<(), IpcError> {
    streams.streams.lock().remove(&stream_id);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_geometry_is_clamped_to_the_dom_renderer_bounds() {
        assert_eq!(clamp_geometry(0, 0), (1, 1));
        assert_eq!(clamp_geometry(9999, 9999), (GRID_MAX_COLS, GRID_MAX_ROWS));
        assert_eq!(clamp_geometry(80, 24), (80, 24));
    }

    #[test]
    fn grid_frames_use_the_remote_client_wire_shape() {
        let mut mirror = RemoteTerminalMirror::new(12, 2).unwrap();
        let frame = mirror.feed(b"FALLBACK_OK").unwrap();
        let value: serde_json::Value = serde_json::from_str(&grid_text(&frame).unwrap()).unwrap();
        assert_eq!(value["type"], "grid");
        assert_eq!(value["cols"], 12);
        assert_eq!(value["rows"], 2);
    }
}
