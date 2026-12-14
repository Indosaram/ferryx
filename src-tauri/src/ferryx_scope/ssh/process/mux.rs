//! `bridge --mux`: many helper connections over one SSH stdio channel.
//!
//! One desktop daemon keeps a single SSH connection per host and carries every pane, DAG watcher
//! and control RPC inside it. The bridge holds one connection to the helper daemon, switches it to
//! mux framing with `mux.attach`, and from then on relays frames both ways unchanged: the daemon's
//! event loop treats every channel as its own helper connection, authenticates it with the
//! attaching token and serves it in order, so a long `pty.read` on one channel never blocks
//! another channel.
//!
//! Wire format, both directions:
//!
//! ```text
//! u32 BE length of the rest | u32 BE channel | u8 kind | payload
//! ```
//!
//! `DATA` carries a slice of one helper frame (the helper's own `u32 BE length | JSON` frame,
//! unchanged). Slices are at most `MUX_SEGMENT` bytes and the writer serves channels in turn, so
//! one channel's 1 MiB response cannot hold back another channel's small reply for more than one
//! segment. Channel 0 is reserved for the hello and ping exchange.
//!
//! Invariants the code alone does not convey:
//! - The mux owns no PTY. Every PTY belongs to the helper daemon, so the mux ending (client gone,
//!   transport loss, idle bound) never ends a terminal; the client reconnects and resumes from
//!   its cursor.
//! - A channel is released when its `CLOSE` arrives or the mux connection ends, which is what lets
//!   the daemon release that channel's DAG subscriptions.
//! - The idle bound is on received frames of any kind. The client pings well inside it, so a quiet
//!   but live host is never reaped; a client that vanished without closing the SSH channel is.

use super::{connect_helper_ipc, endpoint};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::{mpsc, Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

pub const MUX_HELLO_MAGIC: &str = "ferryx-mux";
pub const MUX_PROTOCOL: u32 = 1;
/// Largest `DATA` payload. Small enough that interleaving keeps input latency low behind a
/// large output burst, large enough that a 1 MiB helper frame costs only 16 segments.
pub const MUX_SEGMENT: usize = 64 * 1024;
/// Largest whole mux frame accepted: header plus one segment, with room for a hello.
pub(crate) const MAX_MUX_FRAME: usize = MUX_SEGMENT + 64;
/// The mux exits after this long without any frame from the client.
pub const MUX_IDLE_TIMEOUT: Duration = Duration::from_secs(90);
/// Most channels one mux will hold open at a time.
pub const MUX_MAX_CHANNELS: usize = 1024;
/// Helper op that turns a daemon connection into a mux connection. Not in the bridge
/// allowlist: only the bridge itself sends it, with the endpoint token.
pub(crate) const MUX_ATTACH_OP: &str = "mux.attach";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    Hello = 1,
    Open = 2,
    Data = 3,
    Close = 4,
    Ping = 5,
    Pong = 6,
}

impl Kind {
    fn from_u8(value: u8) -> Option<Self> {
        Some(match value {
            1 => Self::Hello,
            2 => Self::Open,
            3 => Self::Data,
            4 => Self::Close,
            5 => Self::Ping,
            6 => Self::Pong,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MuxFrame {
    pub channel: u32,
    pub kind: Kind,
    pub payload: Vec<u8>,
}

pub fn write_mux_frame(writer: &mut impl Write, frame: &MuxFrame) -> std::io::Result<()> {
    let len = 5 + frame.payload.len();
    let mut header = [0u8; 9];
    header[..4].copy_from_slice(&(len as u32).to_be_bytes());
    header[4..8].copy_from_slice(&frame.channel.to_be_bytes());
    header[8] = frame.kind as u8;
    writer.write_all(&header)?;
    writer.write_all(&frame.payload)
}

/// `Ok(None)` is a clean EOF before any byte of a frame.
pub fn read_mux_frame(reader: &mut impl Read) -> Result<Option<MuxFrame>, String> {
    let mut len = [0u8; 4];
    match reader.read(&mut len[..1]) {
        Ok(0) => return Ok(None),
        Ok(_) => {}
        Err(error) => return Err(error.to_string()),
    }
    reader
        .read_exact(&mut len[1..])
        .map_err(|e| e.to_string())?;
    let len = checked_mux_len(len)?;
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).map_err(|e| e.to_string())?;
    frame_from_body(&body).map(Some)
}

fn checked_mux_len(header: [u8; 4]) -> Result<usize, String> {
    let len = u32::from_be_bytes(header) as usize;
    if !(5..=MAX_MUX_FRAME).contains(&len) {
        return Err(format!(
            "PROTOCOL_ERROR: mux frame length {len} out of range"
        ));
    }
    Ok(len)
}

fn frame_from_body(body: &[u8]) -> Result<MuxFrame, String> {
    let channel = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);
    let kind = Kind::from_u8(body[4])
        .ok_or_else(|| format!("PROTOCOL_ERROR: unknown mux frame kind {}", body[4]))?;
    Ok(MuxFrame {
        channel,
        kind,
        payload: body[5..].to_vec(),
    })
}

/// Splits one mux frame off the front of `buf`: the frame and the bytes it used.
pub(crate) fn decode_mux_frame(buf: &[u8]) -> Result<Option<(MuxFrame, usize)>, String> {
    if buf.len() < 4 {
        return Ok(None);
    }
    let len = checked_mux_len([buf[0], buf[1], buf[2], buf[3]])?;
    if buf.len() < 4 + len {
        return Ok(None);
    }
    Ok(Some((frame_from_body(&buf[4..4 + len])?, 4 + len)))
}

/// Frames waiting to be written, served one per channel in turn so one channel's 1 MiB reply
/// cannot hold back another channel's small reply for more than one segment.
#[derive(Default)]
pub(crate) struct Outbox {
    queues: HashMap<u32, VecDeque<MuxFrame>>,
    /// Channels with queued frames, in round-robin service order.
    ready: VecDeque<u32>,
}

impl Outbox {
    pub(crate) fn push(&mut self, frame: MuxFrame) {
        let channel = frame.channel;
        let queue = self.queues.entry(channel).or_default();
        if queue.is_empty() {
            self.ready.push_back(channel);
        }
        queue.push_back(frame);
    }

    pub(crate) fn push_data(&mut self, channel: u32, bytes: &[u8]) {
        for segment in bytes.chunks(MUX_SEGMENT) {
            self.push(MuxFrame {
                channel,
                kind: Kind::Data,
                payload: segment.to_vec(),
            });
        }
    }

    pub(crate) fn pop(&mut self) -> Option<MuxFrame> {
        let channel = self.ready.pop_front()?;
        let queue = self.queues.get_mut(&channel)?;
        let frame = queue.pop_front();
        if queue.is_empty() {
            self.queues.remove(&channel);
        } else {
            self.ready.push_back(channel);
        }
        frame
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.ready.is_empty()
    }
}

/// Per-channel reassembly of helper frames from `DATA` segments, so each complete request can
/// be authenticated and dispatched on its own.
#[derive(Default)]
pub(crate) struct Inbound {
    pending: Vec<u8>,
}

impl Inbound {
    /// Only the in-place upgrade (Unix) asks whether a channel holds half a frame.
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    pub(crate) fn push(&mut self, segment: &[u8]) -> Result<Vec<Vec<u8>>, String> {
        self.pending.extend_from_slice(segment);
        let mut frames = Vec::new();
        loop {
            if self.pending.len() < 4 {
                break;
            }
            let len = u32::from_be_bytes([
                self.pending[0],
                self.pending[1],
                self.pending[2],
                self.pending[3],
            ]) as usize;
            if len > super::super::helper::MAX_FRAME {
                return Err("INVALID_REQUEST: frame exceeds 1 MiB".into());
            }
            if self.pending.len() < 4 + len {
                break;
            }
            let body: Vec<u8> = self.pending.drain(..4 + len).skip(4).collect();
            frames.push(body);
        }
        Ok(frames)
    }
}

struct MuxState {
    last_frame: Instant,
    end: Option<Result<(), String>>,
}

struct Shared {
    state: Mutex<MuxState>,
    changed: Condvar,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, MuxState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Records the first reason the mux ends; later reasons are consequences of it.
    fn finish(&self, result: Result<(), String>) {
        let mut state = self.state();
        if state.end.is_none() {
            state.end = Some(result);
        }
        self.changed.notify_all();
    }
}

/// Switches a fresh daemon connection to mux framing.
fn attach(daemon: &mut (impl Read + Write), token: &str) -> Result<(), String> {
    let request = json!({"protocol":1,"token":token,"op":MUX_ATTACH_OP,"params":{}});
    super::super::helper::write_frame(daemon, &request)
        .map_err(|e| format!("REMOTE_UNAVAILABLE: {e}"))?;
    let reply = super::super::helper::read_frame(daemon)
        .map_err(|e| format!("REMOTE_UNAVAILABLE: {e}"))?
        .ok_or_else(|| "REMOTE_UNAVAILABLE: daemon EOF".to_string())?;
    if reply.get("ok").and_then(Value::as_bool) == Some(true) {
        return Ok(());
    }
    Err(reply
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("PROTOCOL_ERROR: mux attach refused")
        .to_string())
}

pub fn bridge_mux<I, O>(root: &Path, input: I, output: O) -> Result<(), String>
where
    I: Read + Send + 'static,
    O: Write + Send + 'static,
{
    bridge_mux_with_idle_timeout(root, input, output, MUX_IDLE_TIMEOUT)
}

pub(crate) fn bridge_mux_with_idle_timeout<I, O>(
    root: &Path,
    mut input: I,
    mut output: O,
    idle_timeout: Duration,
) -> Result<(), String>
where
    I: Read + Send + 'static,
    O: Write + Send + 'static,
{
    // Fail before saying hello when there is no daemon, so the client sees a plain error
    // instead of a mux it cannot use.
    let endpoint = endpoint(root)?;
    let mut daemon = connect_helper_ipc(&endpoint.address)?;
    attach(&mut daemon, &endpoint.token)?;
    let mut to_daemon = daemon.try_clone().map_err(|e| e.to_string())?;
    let mut from_daemon = daemon.try_clone().map_err(|e| e.to_string())?;
    let shared = Arc::new(Shared {
        state: Mutex::new(MuxState {
            last_frame: Instant::now(),
            end: None,
        }),
        changed: Condvar::new(),
    });

    // `None` tells the writer to stop once every frame queued before it is out.
    let (outgoing, frames) = mpsc::channel::<Option<MuxFrame>>();
    let hello = json!({
        "magic": MUX_HELLO_MAGIC,
        "protocol": MUX_PROTOCOL,
        "segment": MUX_SEGMENT,
        "idleTimeoutMs": idle_timeout.as_millis() as u64,
        "helperVersion": super::HELPER_VERSION,
    });
    let _ = outgoing.send(Some(MuxFrame {
        channel: 0,
        kind: Kind::Hello,
        payload: serde_json::to_vec(&hello).map_err(|e| e.to_string())?,
    }));

    let writer_shared = Arc::clone(&shared);
    let (writer_done, writer_finished) = mpsc::channel::<()>();
    std::thread::spawn(move || {
        for frame in frames.iter().map_while(|frame| frame) {
            // Flush per frame: a reply must not wait for the next frame to leave the buffer.
            let written = write_mux_frame(&mut output, &frame).and_then(|_| output.flush());
            if let Err(error) = written {
                writer_shared.finish(Err(format!("MUX_OUTPUT: {error}")));
                break;
            }
        }
        let _ = writer_done.send(());
    });

    // The daemon already interleaves channels, so its frames go out in arrival order.
    let daemon_shared = Arc::clone(&shared);
    let daemon_frames = outgoing.clone();
    std::thread::spawn(move || {
        let end = loop {
            match read_mux_frame(&mut from_daemon) {
                Ok(Some(frame)) => {
                    if daemon_frames.send(Some(frame)).is_err() {
                        break Ok(());
                    }
                }
                Ok(None) => break Err("REMOTE_UNAVAILABLE: daemon EOF".to_string()),
                Err(error) => break Err(format!("REMOTE_UNAVAILABLE: {error}")),
            }
        };
        daemon_shared.finish(end);
    });

    let reader_shared = Arc::clone(&shared);
    let pongs = outgoing.clone();
    // A blocking stdin read cannot be interrupted portably, so this thread is never joined; the
    // binary exits when this function returns.
    std::thread::spawn(move || {
        let end = loop {
            let frame = match read_mux_frame(&mut input) {
                Ok(Some(frame)) => frame,
                Ok(None) => break Ok(()),
                Err(error) => break Err(error),
            };
            reader_shared.state().last_frame = Instant::now();
            match frame.kind {
                Kind::Ping => {
                    let _ = pongs.send(Some(MuxFrame {
                        channel: 0,
                        kind: Kind::Pong,
                        payload: frame.payload,
                    }));
                }
                Kind::Pong | Kind::Hello => {}
                Kind::Open | Kind::Data | Kind::Close => {
                    if let Err(error) = write_mux_frame(&mut to_daemon, &frame) {
                        break Err(format!("REMOTE_UNAVAILABLE: {error}"));
                    }
                }
            }
        };
        reader_shared.finish(end);
    });

    let mut state = shared.state();
    let result = loop {
        if let Some(result) = state.end.take() {
            break result;
        }
        let idle_for = state.last_frame.elapsed();
        if idle_for >= idle_timeout {
            break Err(format!(
                "REMOTE_IDLE_TIMEOUT: no mux frame for {}s",
                idle_timeout.as_secs()
            ));
        }
        state = shared
            .changed
            .wait_timeout(state, idle_timeout - idle_for)
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .0;
    };
    drop(state);
    // Closing the daemon side releases every channel's subscriptions there.
    let _ = daemon.shutdown(std::net::Shutdown::Both);
    let _ = outgoing.send(None);
    // Bounded: a client that stopped reading leaves the writer blocked on stdout, and the mux
    // must still exit so the process ends.
    let _ = writer_finished.recv_timeout(Duration::from_secs(2));
    result
}

#[cfg(test)]
#[path = "mux_tests.rs"]
mod mux_tests;
