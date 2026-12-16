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

/// A shared-memory object holding a copy of `bytes`, for a `CHECKPOINT_INSTALL` that carries its
/// data as a descriptor ([`crate::CAPABILITY_CHECKPOINT_FD`]).
pub fn shared_copy(bytes: &[u8]) -> std::io::Result<OwnedFd> {
    let len = bytes.len().max(1);
    let fd = crate::rawlog::shm::create(len)?;
    let (base, mapped) = crate::rawlog::shm::map(&fd, len)?;
    // SAFETY: `base` is a fresh writable mapping of `mapped >= bytes.len()` bytes that nothing else
    // references; it is unmapped right after the copy.
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), base.as_ptr(), bytes.len());
        libc::munmap(base.as_ptr().cast(), mapped);
    }
    Ok(fd)
}

/// The first `len` bytes of a shared-memory object a peer sent ([`shared_copy`]'s inverse).
pub fn read_shared(fd: &OwnedFd, len: usize) -> std::io::Result<Vec<u8>> {
    let size = crate::rawlog::shm::size(fd)?;
    if size < len {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            format!("the shared object holds {size} bytes, fewer than the {len} declared"),
        ));
    }
    if len == 0 {
        return Ok(Vec::new());
    }
    let (base, mapped) = crate::rawlog::shm::map(fd, len)?;
    // SAFETY: `base` maps at least `len` readable bytes; they are copied out before the unmap.
    let bytes = unsafe {
        let bytes = std::slice::from_raw_parts(base.as_ptr(), len).to_vec();
        libc::munmap(base.as_ptr().cast(), mapped);
        bytes
    };
    Ok(bytes)
}

/// The connection that holds a daemon's acquired PTYs.
pub struct HandoffClient {
    stream: UnixStream,
    next_sequence: u64,
    capabilities: Vec<String>,
    keeper_pid: Option<u32>,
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
            keeper_pid: None,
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
            .map(|values| {
                values
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        client.keeper_pid = ack.payload["pid"]
            .as_u64()
            .and_then(|pid| u32::try_from(pid).ok());
        Ok(client)
    }

    /// The keeper's pid, as its `HELLO_ACK` reported it.
    pub fn keeper_pid(&self) -> Option<u32> {
        self.keeper_pid
    }

    /// Whether the keeper serves `ACQUIRE_PTY` (an older keeper is paged with `REPLAY` instead).
    pub fn supports_handoff(&self) -> bool {
        self.capabilities
            .iter()
            .any(|c| c == crate::CAPABILITY_FD_HANDOFF)
    }

    /// Whether the keeper serves `RELINQUISH_PTY` and `RETIRE`, so its sessions can move into the
    /// daemon for good and the keeper can then be told to exit.
    pub fn supports_retire(&self) -> bool {
        self.capabilities
            .iter()
            .any(|c| c == crate::CAPABILITY_RETIRE)
    }

    fn call(&mut self, kind: Kind, payload: Value) -> Result<Frame, HandoffError> {
        let request_id = uuid::Uuid::new_v4().to_string();
        let sequence = self.next_sequence;
        self.next_sequence = self.next_sequence.wrapping_add(1);
        protocol::send_frame(
            self.stream.as_raw_fd(),
            &Frame::new(kind, request_id.clone(), sequence, payload),
        )?;
        loop {
            let reply = protocol::recv_frame(self.stream.as_raw_fd())?;
            // Keeper-originated frames carry no request id; none is expected here, but one must not
            // be mistaken for the answer.
            if reply.request_id == protocol::NO_REQUEST_ID && reply.kind != Kind::Error {
                continue;
            }
            // A refusal is the answer only when it names this request, like any other reply.
            if reply.request_id != request_id {
                return Err(HandoffError::Protocol(format!(
                    "{:?} reply to {:?} while {request_id:?} was outstanding",
                    reply.kind, reply.request_id
                )));
            }
            if reply.kind == Kind::Error {
                return Err(HandoffError::Refused {
                    code: reply.payload["code"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                    message: reply.payload["message"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                });
            }
            return Ok(reply);
        }
    }

    /// Acquires the session's PTY under `epoch` (the newest one this daemon attached with) and claims
    /// the writer role of its output log.
    pub fn acquire(&mut self, session_id: &str, epoch: u64) -> Result<DirectPty, HandoffError> {
        let mut ack = self.call(
            Kind::AcquirePty,
            json!({ "sessionId": session_id, "epoch": epoch }),
        )?;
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

    /// Keeps an acquired PTY for good (`RELINQUISH_PTY`): the keeper forgets the session and leaves
    /// its child running. Call only once the caller reads the master itself.
    pub fn relinquish(&mut self, session_id: &str) -> Result<(), HandoffError> {
        self.call(Kind::RelinquishPty, json!({ "sessionId": session_id }))?;
        Ok(())
    }

    /// Asks a keeper that owns no session to exit 0 (`RETIRE`). Refused with `RETIRE_REFUSED`
    /// while it still owns one.
    pub fn retire(&mut self) -> Result<(), HandoffError> {
        self.call(Kind::Retire, json!({}))?;
        Ok(())
    }
}

/// What one [`DirectPty::read_once`] produced.
#[derive(Debug, PartialEq, Eq)]
pub enum DirectRead {
    /// Published at byte `offset` of the session's output.
    Data { offset: u64, bytes: Vec<u8> },
    /// Nothing within the timeout (or a signal interrupted the wait).
    Idle,
    /// One of the stop descriptors became readable.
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

    /// Waits for output, for any of `stops` to become readable, or for `timeout` (`None`: no
    /// timeout, so an idle PTY costs no wakeup), then reads once, straight into the shared log.
    pub fn read_once(
        &mut self,
        stops: &[RawFd],
        timeout: Option<Duration>,
    ) -> Result<DirectRead, RawLogError> {
        let mut fds: Vec<libc::pollfd> = std::iter::once(self.master.as_raw_fd())
            .chain(stops.iter().copied())
            .map(|fd| libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            })
            .collect();
        // Rounded up, so a deadline is never reported as reached a fraction of a millisecond early.
        let millis = timeout.map_or(-1, |timeout| {
            timeout.as_nanos().div_ceil(1_000_000).min(i32::MAX as u128) as i32
        });
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, millis) };
        // A keeper that took the PTY back also reads it, so this reader may never see the master
        // readable again: the writer epoch, not a read, is what tells it that it was fenced. Checked
        // before the stops, so a fenced reader never answers `Stopped` and gives back a PTY it no
        // longer holds.
        if self.log.raw().writer_epoch() != self.writer_epoch {
            return Ok(DirectRead::Fenced);
        }
        if ready > 0 && fds[1..].iter().any(|fd| fd.revents != 0) {
            return Ok(DirectRead::Stopped);
        }
        if ready <= 0 || fds[0].revents == 0 {
            return Ok(DirectRead::Idle);
        }
        let head = self.log.head();
        if let Err(error) = self.log.raw_mut().set_read_in_progress(true) {
            return fenced_or(error);
        }
        let meta = RecordMeta {
            seq: Some(head),
            ..RecordMeta::default()
        };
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
                        Ok(_) => DirectRead::Data {
                            offset: head,
                            bytes,
                        },
                        Err(error) => return fenced_or(error),
                    }
                } else if n == 0 {
                    DirectRead::Eof
                } else {
                    match std::io::Error::last_os_error().kind() {
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted => {
                            DirectRead::Idle
                        }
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

    /// A handle that writes the PTY's input directly, from any thread, for as long as this reader
    /// holds the writer role; it refuses once the keeper fenced it (see [`DirectInput::write_all`]).
    pub fn input(&self) -> std::io::Result<DirectInput> {
        Ok(DirectInput {
            master: self.master.try_clone()?,
            log: self.log.raw().reader(),
            writer_epoch: self.writer_epoch,
        })
    }

    /// Gives up the writer role (before `RELEASE_PTY`). A fenced writer has none to give up.
    pub fn stop_writing(&mut self) {
        let _ = self.log.raw_mut().release_writer();
    }

    /// The master, for a caller that reads the PTY with its own reader from now on. The writer role
    /// of the shared log is given up first, since nothing will publish into it again.
    pub fn into_master(mut self) -> OwnedFd {
        self.stop_writing();
        self.master
    }
}

/// Input written straight to an acquired PTY's master, so keystrokes do not cross the keeper socket
/// while this daemon holds the PTY.
pub struct DirectInput {
    master: OwnedFd,
    log: crate::rawlog::RawLogReader,
    writer_epoch: u64,
}

/// Why [`DirectInput::write_all`] wrote nothing more.
#[derive(Debug, thiserror::Error)]
pub enum DirectInputError {
    /// The keeper took the PTY back: input must go through the keeper again.
    #[error("the keeper fenced this writer")]
    Fenced,
    #[error("pty input: {0}")]
    Io(#[from] std::io::Error),
}

impl DirectInput {
    /// Writes all of `data`, waiting at most `budget` for the PTY to accept it (a stopped child
    /// leaves the slave undrained, and an unbounded wait would hang the caller). Refused before any
    /// byte is written when the keeper has fenced this writer.
    pub fn write_all(&self, data: &[u8], budget: Duration) -> Result<(), DirectInputError> {
        if self.log.writer_epoch() != self.writer_epoch {
            return Err(DirectInputError::Fenced);
        }
        let deadline = std::time::Instant::now() + budget;
        let mut written = 0usize;
        while written < data.len() {
            let rest = &data[written..];
            // SAFETY: `rest` is a valid readable slice and the descriptor is owned by `self`.
            let n =
                unsafe { libc::write(self.master.as_raw_fd(), rest.as_ptr().cast(), rest.len()) };
            if n >= 0 {
                written += n as usize;
                continue;
            }
            let error = std::io::Error::last_os_error();
            match error.kind() {
                std::io::ErrorKind::Interrupted => {}
                std::io::ErrorKind::WouldBlock => {
                    let left = deadline.saturating_duration_since(std::time::Instant::now());
                    if left.is_zero() {
                        return Err(DirectInputError::Io(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            format!(
                                "the pty did not accept {} of {} bytes within {budget:?}",
                                rest.len(),
                                data.len()
                            ),
                        )));
                    }
                    let mut fd = libc::pollfd {
                        fd: self.master.as_raw_fd(),
                        events: libc::POLLOUT,
                        revents: 0,
                    };
                    let millis = left.as_millis().min(i32::MAX as u128) as i32;
                    // SAFETY: one valid pollfd.
                    unsafe { libc::poll(&mut fd, 1, millis) };
                }
                _ => return Err(error.into()),
            }
        }
        Ok(())
    }
}

fn fenced_or(error: RawLogError) -> Result<DirectRead, RawLogError> {
    match error {
        RawLogError::Fenced { .. } | RawLogError::NotWriter => Ok(DirectRead::Fenced),
        other => Err(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sends one request through a client whose keeper answers it with an `ERROR` frame carrying
    /// the request id `reply_id` picks from the request's own.
    fn refused_with(reply_id: impl FnOnce(&str) -> String + Send + 'static) -> HandoffError {
        let (ours, keeper) = UnixStream::pair().unwrap();
        let peer = std::thread::spawn(move || {
            let request = protocol::recv_frame(keeper.as_raw_fd()).unwrap();
            let error = Frame::new(
                Kind::Error,
                reply_id(&request.request_id),
                0,
                json!({ "code": "UNKNOWN_SESSION", "message": "no such session" }),
            );
            protocol::send_frame(keeper.as_raw_fd(), &error).unwrap();
        });
        let mut client = HandoffClient {
            stream: ours,
            next_sequence: 0,
            capabilities: Vec::new(),
            keeper_pid: None,
        };
        let error = client.call(Kind::Hello, json!({})).unwrap_err();
        peer.join().unwrap();
        error
    }

    #[test]
    fn an_error_frame_for_the_outstanding_request_is_a_refusal() {
        let error = refused_with(str::to_owned);
        assert_eq!(error.code(), Some("UNKNOWN_SESSION"), "{error}");
    }

    #[test]
    fn an_error_frame_for_another_request_is_a_protocol_error() {
        for (label, error) in [
            (
                "another request",
                refused_with(|_| uuid::Uuid::new_v4().to_string()),
            ),
            (
                "no request",
                refused_with(|_| protocol::NO_REQUEST_ID.to_owned()),
            ),
        ] {
            assert!(
                matches!(error, HandoffError::Protocol(_)),
                "{label}: {error}"
            );
        }
    }
}
