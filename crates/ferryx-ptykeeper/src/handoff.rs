//! The daemon half of the PTY fd handoff (`fd-handoff-v1`).
//!
//! A daemon that attached a keeper session may take over reading its PTY: `ACQUIRE_PTY` parks the
//! keeper's reader and answers with a duplicate of the PTY master and the session's shared output
//! log ([`ByteLog`]). From then on the daemon reads the master itself, appending each read to the log
//! before it uses the bytes, so output no longer crosses the keeper socket and a daemon crash loses
//! nothing published: the log lives in the keeper's shared memory.
//!
//! Crash safety, in order of the steps one [`DirectPty::read_once`] takes:
//!
//! 1. `read_in_progress` is set in the log header before the `read()`, and cleared after the record
//!    is published. A daemon killed in between leaves it set, and the keeper, taking the PTY back,
//!    writes a gap record first: at most one read (<= [`DIRECT_READ_BYTES`]) can have left the PTY
//!    unpublished, and its loss is reported, never silent.
//! 2. The read lands directly in the ring slot ([`crate::rawlog::RawLog::begin_record`]) and is
//!    published by `commit_through`, which re-checks the writer epoch first: a daemon whose role was
//!    taken over (the keeper decided it was gone) publishes nothing more.
//!
//! The keeper takes the PTY back only on proof the daemon stopped: an explicit `RELEASE_PTY`, sent
//! after the daemon's reader stopped, or the acquiring connection reaching EOF, which happens when
//! the daemon process is gone. A hung but live daemon keeps its connection open, so the keeper never
//! reads concurrently with it.
//!
//! One [`HandoffClient`] connection serves every session a daemon acquired (the keeper serves at
//! most eight connections), and its lifetime is the daemon's claim on those PTYs.

use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use serde_json::{json, Value};

use crate::bytelog::ByteLog;
use crate::protocol::{self, Frame, Kind, WireError};
use crate::rawlog::{RawLogError, RecordMeta, WriterRole};

/// Most bytes one direct `read()` takes from the master: also the most a daemon crash can lose.
pub const DIRECT_READ_BYTES: usize = 64 * 1024;

/// Bounds every handoff round trip, so a wedged keeper fails a session back to `REPLAY` paging
/// instead of hanging the daemon's reader.
const HANDOFF_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, thiserror::Error)]
pub enum HandoffError {
    #[error("keeper handoff wire: {0}")]
    Wire(#[from] WireError),
    #[error("keeper handoff io: {0}")]
    Io(#[from] std::io::Error),
    #[error("keeper refused the handoff: {code}: {message}")]
    Refused { code: String, message: String },
    #[error("keeper handoff protocol: {0}")]
    Protocol(String),
    #[error("shared output log: {0}")]
    Log(#[from] RawLogError),
}

impl HandoffError {
    /// The keeper's wire code, when it refused.
    pub fn code(&self) -> Option<&str> {
        match self {
            Self::Refused { code, .. } => Some(code),
            _ => None,
        }
    }
}

/// The connection that holds a daemon's acquired PTYs.
pub struct HandoffClient {
    stream: UnixStream,
    next_sequence: u64,
    capabilities: Vec<String>,
}

impl HandoffClient {
    pub fn connect(socket: &Path) -> Result<Self, HandoffError> {
        let stream = UnixStream::connect(socket)?;
        stream.set_read_timeout(Some(HANDOFF_TIMEOUT))?;
        stream.set_write_timeout(Some(HANDOFF_TIMEOUT))?;
        let mut client = Self {
            stream,
            next_sequence: 0,
            capabilities: Vec::new(),
        };
        let ack = client.call(
            Kind::Hello,
            json!({
                "protocolMajor": crate::PROTOCOL_MAJOR,
                "protocolMinor": crate::PROTOCOL_MINOR,
                "keeperVersion": crate::KEEPER_VERSION,
            }),
        )?;
        client.capabilities = ack.payload["capabilities"]
            .as_array()
            .map(|values| values.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
            .unwrap_or_default();
        Ok(client)
    }

    /// Whether the keeper serves `ACQUIRE_PTY` (an older keeper is paged with `REPLAY` instead).
    pub fn supports_handoff(&self) -> bool {
        self.capabilities.iter().any(|c| c == crate::CAPABILITY_FD_HANDOFF)
    }

    fn call(&mut self, kind: Kind, payload: Value) -> Result<Frame, HandoffError> {
        let request_id = uuid::Uuid::new_v4().to_string();
        let sequence = self.next_sequence;
        self.next_sequence = self.next_sequence.wrapping_add(1);
        protocol::send_frame(self.stream.as_raw_fd(), &Frame::new(kind, request_id.clone(), sequence, payload))?;
        loop {
            let reply = protocol::recv_frame(self.stream.as_raw_fd())?;
            // Keeper-originated frames carry no request id; none is expected here, but one must not
            // be mistaken for the answer.
            if reply.request_id == protocol::NO_REQUEST_ID && reply.kind != Kind::Error {
                continue;
            }
            if reply.kind == Kind::Error {
                return Err(HandoffError::Refused {
                    code: reply.payload["code"].as_str().unwrap_or_default().to_owned(),
                    message: reply.payload["message"].as_str().unwrap_or_default().to_owned(),
                });
            }
            if reply.request_id != request_id {
                return Err(HandoffError::Protocol(format!(
                    "reply to {:?} while {request_id:?} was outstanding",
                    reply.request_id
                )));
            }
            return Ok(reply);
        }
    }

    /// Acquires the session's PTY under `epoch` (the newest one this daemon attached with) and claims
    /// the writer role of its output log.
    pub fn acquire(&mut self, session_id: &str, epoch: u64) -> Result<DirectPty, HandoffError> {
        let mut ack = self.call(Kind::AcquirePty, json!({ "sessionId": session_id, "epoch": epoch }))?;
        if ack.kind != Kind::AcquirePtyAck || ack.fds.len() != 2 {
            return Err(HandoffError::Protocol(format!(
                "ACQUIRE_PTY answered {:?} with {} descriptors",
                ack.kind,
                ack.fds.len()
            )));
        }
        let log_fd = ack.fds.pop().expect("two descriptors");
        let master = ack.fds.pop().expect("two descriptors");
        let claimed = ByteLog::open(log_fd).and_then(|mut log| {
            let epoch = log.raw_mut().claim_writer(WriterRole::Daemon)?;
            Ok((log, epoch))
        });
        match claimed {
            Ok((log, writer_epoch)) => Ok(DirectPty {
                session_id: session_id.to_owned(),
                log,
                master,
                writer_epoch,
            }),
            Err(error) => {
                // The keeper parked its reader for us; hand the PTY straight back.
                let _ = self.release(session_id);
                Err(error.into())
            }
        }
    }

    /// Gives the PTY back to the keeper (`RELEASE_PTY`). Call only after the reader stopped and
    /// [`DirectPty::stop_writing`] ran. Returns whether the keeper had to write a gap record.
    pub fn release(&mut self, session_id: &str) -> Result<bool, HandoffError> {
        let reply = self.call(Kind::ReleasePty, json!({ "sessionId": session_id }))?;
        Ok(reply.payload["gapWritten"].as_bool().unwrap_or(false))
    }
}

/// What one [`DirectPty::read_once`] produced.
#[derive(Debug, PartialEq, Eq)]
pub enum DirectRead {
    /// Published at byte `offset` of the session's output.
    Data { offset: u64, bytes: Vec<u8> },
    /// Nothing within the timeout.
    Idle,
    /// The stop descriptor became readable.
    Stopped,
    /// The child closed the PTY.
    Eof,
    /// The keeper took the PTY back: this reader must not publish again.
    Fenced,
}

/// A PTY this daemon acquired: its master and the writer role of the shared output log.
pub struct DirectPty {
    session_id: String,
    log: ByteLog,
    master: OwnedFd,
    writer_epoch: u64,
}

impl std::fmt::Debug for DirectPty {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DirectPty")
            .field("session_id", &self.session_id)
            .field("writer_epoch", &self.writer_epoch)
            .field("head", &self.log.head())
            .finish()
    }
}

impl DirectPty {
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn writer_epoch(&self) -> u64 {
        self.writer_epoch
    }

    /// The byte offset the next read will be published at.
    pub fn head(&self) -> u64 {
        self.log.head()
    }

    /// The log, for reading what was published before this daemon acquired the PTY.
    pub fn log(&self) -> &ByteLog {
        &self.log
    }

    /// Waits up to `timeout` for output (or for `stop` to become readable), then reads once,
    /// straight into the shared log.
    pub fn read_once(&mut self, stop: Option<RawFd>, timeout: Duration) -> Result<DirectRead, RawLogError> {
        let mut fds = [
            libc::pollfd { fd: self.master.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: stop.unwrap_or(-1), events: libc::POLLIN, revents: 0 },
        ];
        let millis = timeout.as_millis().min(i32::MAX as u128) as i32;
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, millis) };
        if ready > 0 && fds[1].revents != 0 {
            return Ok(DirectRead::Stopped);
        }
        // A keeper that took the PTY back also reads it, so this reader may never see the master
        // readable again: the writer epoch, not a read, is what tells it that it was fenced.
        if self.log.raw().writer_epoch() != self.writer_epoch {
            return Ok(DirectRead::Fenced);
        }
        if ready <= 0 || fds[0].revents == 0 {
            return Ok(DirectRead::Idle);
        }
        let head = self.log.head();
        if let Err(error) = self.log.raw_mut().set_read_in_progress(true) {
            return fenced_or(error);
        }
        let meta = RecordMeta { seq: Some(head), ..RecordMeta::default() };
        let master = self.master.as_raw_fd();
        let outcome = match self.log.raw_mut().begin_record(&meta, DIRECT_READ_BYTES) {
            Err(error) => return fenced_or(error),
            Ok(mut slot) => {
                let payload = slot.payload_mut();
                let n = unsafe { libc::read(master, payload.as_mut_ptr().cast(), payload.len()) };
                if n > 0 {
                    let n = n as usize;
                    let bytes = payload[..n].to_vec();
                    match slot.commit_through(n, head + n as u64) {
                        Ok(_) => DirectRead::Data { offset: head, bytes },
                        Err(error) => return fenced_or(error),
                    }
                } else if n == 0 {
                    DirectRead::Eof
                } else {
                    match std::io::Error::last_os_error().kind() {
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted => DirectRead::Idle,
                        // EIO is how a PTY master reports that the slave side closed.
                        _ => DirectRead::Eof,
                    }
                }
            }
        };
        if let Err(error) = self.log.raw_mut().set_read_in_progress(false) {
            // Published, then fenced: the bytes are in the log, the next read reports the fence.
            if matches!(outcome, DirectRead::Data { .. }) {
                return Ok(outcome);
            }
            return fenced_or(error);
        }
        Ok(outcome)
    }

    /// Gives up the writer role (before `RELEASE_PTY`). A fenced writer has none to give up.
    pub fn stop_writing(&mut self) {
        let _ = self.log.raw_mut().release_writer();
    }
}

fn fenced_or(error: RawLogError) -> Result<DirectRead, RawLogError> {
    match error {
        RawLogError::Fenced { .. } | RawLogError::NotWriter => Ok(DirectRead::Fenced),
        other => Err(other),
    }
}
