//! A byte stream that survives a lost connection (relay-path-quality D11-D15).
//!
//! Each side owns a [`ResumePipe`] and uses its [`ResumeIo`] as an ordinary byte stream. One
//! connection at a time carries it: [`ResumePipe::attach`] exchanges positions over a new
//! transport and takes over from the previous one only once the peer has answered, after which
//! [`Attachment::run`] moves the bytes. Bytes stay buffered until the peer acknowledges them.
//!
//! The transport must already be confidential and authenticated. Each frame on it is
//! `u32 BE length | u8 tag | body`.

use ferryx_attach_core::crypto::{read_frame_or_end, write_frame, AttachError};
use parking_lot::Mutex;
use std::collections::{HashMap, VecDeque};
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf, ReadHalf, WriteHalf};
use tokio::sync::watch;
use tokio::time::Instant;

const RESUME_ID_LEN: usize = 32;
/// Bounds a transfer to one ring per round trip; allocated only as it fills.
const RING_CAPACITY: usize = 4 * 1024 * 1024;
const UNSENT_LIMIT: usize = 64 * 1024;
const CLIENT_DETACH_LIMIT: Duration = Duration::from_secs(25);
const HOST_DETACH_LIMIT: Duration = Duration::from_secs(45);
const MAX_RESUME_STREAMS: usize = 64;
const MAX_RESUME_STREAMS_PER_DEVICE: usize = 32;

const DATA_CHUNK: usize = 16 * 1024;
const MAX_FRAME: usize = 1 + 8 + DATA_CHUNK;
/// Maximum framed bytes coalesced in `write_frames` before flushing a burst of `Data` frames.
const WRITE_BATCH_LIMIT: usize = 256 * 1024;
const ACK_STRIDE: u64 = 64 * 1024;
/// Below the 100 ms the peer is promised, leaving room for a write already under way.
const ACK_DELAY: Duration = Duration::from_millis(50);
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(20);
const SILENT_LIMIT: Duration = Duration::from_secs(45);
/// How long a closed stream may still try to hand over its last bytes.
const CLOSE_LINGER: Duration = Duration::from_secs(5);
/// How long one side of an attachment gets to finish after the other side has given up.
const DRAIN_GRACE: Duration = Duration::from_millis(250);
const SHRINK_THRESHOLD: usize = 64 * 1024;

const FRAME_HELLO: u8 = 0x01;
const FRAME_DATA: u8 = 0x02;
const FRAME_EOF: u8 = 0x03;
const FRAME_ACK: u8 = 0x04;
const FRAME_CLOSE: u8 = 0x05;
const FRAME_PING: u8 = 0x06;
const FRAME_PONG: u8 = 0x07;

/// Buffer and time limits of one side of a stream; `unacked_limit`, when set, discards the stream
/// once a byte is still unacknowledged that long after the first outage it was in began.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResumeConfig {
    pub ring_capacity: usize,
    pub unsent_limit: usize,
    pub detach_limit: Duration,
    pub unacked_limit: Option<Duration>,
}

impl ResumeConfig {
    /// The dialing side: 25 s without a connection, or with an unacknowledged byte, ends it.
    pub const fn client() -> Self {
        Self {
            ring_capacity: RING_CAPACITY,
            unsent_limit: UNSENT_LIMIT,
            detach_limit: CLIENT_DETACH_LIMIT,
            unacked_limit: Some(CLIENT_DETACH_LIMIT),
        }
    }

    /// The serving side: waits 45 s for a detached client to come back.
    pub const fn host() -> Self {
        Self {
            ring_capacity: RING_CAPACITY,
            unsent_limit: UNSENT_LIMIT,
            detach_limit: HOST_DETACH_LIMIT,
            unacked_limit: None,
        }
    }
}

/// Why a stream is over for good; its id is never resumed again. Carried inside the
/// [`io::Error`] that [`ResumeIo`] returns afterwards.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum EndReason {
    #[error("resumable stream closed")]
    Closed,
    #[error("resumable stream closed by the peer")]
    PeerClosed,
    #[error("resumable stream aborted")]
    Aborted,
    #[error("resumable stream stayed detached too long")]
    Expired,
    #[error("resumable stream kept a byte unacknowledged too long")]
    Unacknowledged,
}

/// What [`ResumePipe::state`] publishes; `Interrupted` lasts from the first sign of an outage
/// (lost attachment or [`ResumePipe::begin_outage`]) until the stream is live or ended again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeState {
    Live,
    Interrupted { since: Instant },
    Ended(EndReason),
}

/// A frame the peer may never send; it ends the attachment that carried it, not the stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Violation {
    MalformedFrame,
    UnexpectedFrame,
    AckBeyondSent,
    AckBeforeEof,
    OutOfOrderData,
    DataPastEof,
    WindowExceeded,
    EofConflict,
}

/// Why one attachment stopped carrying the stream. Only `Ended` means the stream is gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachmentExit {
    Ended(EndReason),
    Superseded,
    Disconnected,
    Silent,
    Violation(Violation),
}

/// The reason byte a host answers when it cannot open or resume a stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ResumeRefusal {
    Unknown = 1,
    Limit = 2,
}

/// Who a hosted stream belongs to; only the same pair may resume it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeOwner {
    pub device_key: [u8; 32],
    pub enrollment_epoch: String,
}

/// A new stream id: 128 random bits as 32 lowercase hex digits.
pub fn mint_resume_id() -> String {
    format!("{:032x}", rand::random::<u128>())
}

/// Whether `id` has the shape [`mint_resume_id`] produces.
pub fn is_valid_resume_id(id: &str) -> bool {
    id.len() == RESUME_ID_LEN && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Receive position of one side: bytes taken so far, room left after them, and whether that
/// position is the end of the peer's stream.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Progress {
    received: u64,
    window: u32,
    eof: bool,
}

impl Progress {
    fn encode(&self, tag: u8) -> Vec<u8> {
        [
            &[tag][..],
            &self.received.to_be_bytes(),
            &self.window.to_be_bytes(),
            &[u8::from(self.eof)],
        ]
        .concat()
    }

    fn decode(body: &[u8]) -> Option<Self> {
        let body: &[u8; 13] = body.try_into().ok()?;
        Some(Self {
            received: u64::from_be_bytes(body[0..8].try_into().ok()?),
            window: u32::from_be_bytes(body[8..12].try_into().ok()?),
            eof: match body[12] {
                0 => false,
                1 => true,
                _ => return None,
            },
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Frame {
    Hello(Progress),
    Ack(Progress),
    Data { offset: u64, bytes: Vec<u8> },
    Eof { offset: u64 },
    Close,
    Ping(u64),
    Pong(u64),
}

impl Frame {
    fn encode(&self) -> Vec<u8> {
        let numbered = |tag: u8, value: u64| [&[tag][..], &value.to_be_bytes()].concat();
        match self {
            Self::Hello(progress) => progress.encode(FRAME_HELLO),
            Self::Ack(progress) => progress.encode(FRAME_ACK),
            Self::Data { offset, bytes } => {
                [&[FRAME_DATA][..], &offset.to_be_bytes(), bytes].concat()
            }
            Self::Eof { offset } => numbered(FRAME_EOF, *offset),
            Self::Close => vec![FRAME_CLOSE],
            Self::Ping(seq) => numbered(FRAME_PING, *seq),
            Self::Pong(seq) => numbered(FRAME_PONG, *seq),
        }
    }

    fn decode(raw: &[u8]) -> Option<Self> {
        let (&tag, body) = raw.split_first()?;
        let number = || Some(u64::from_be_bytes(body.try_into().ok()?));
        match tag {
            FRAME_HELLO => Progress::decode(body).map(Self::Hello),
            FRAME_ACK => Progress::decode(body).map(Self::Ack),
            FRAME_DATA if body.len() > 8 => {
                let (offset, bytes) = body.split_at(8);
                Some(Self::Data {
                    offset: u64::from_be_bytes(offset.try_into().ok()?),
                    bytes: bytes.to_vec(),
                })
            }
            FRAME_EOF => number().map(|offset| Self::Eof { offset }),
            FRAME_CLOSE => body.is_empty().then_some(Self::Close),
            FRAME_PING => number().map(Self::Ping),
            FRAME_PONG => number().map(Self::Pong),
            _ => None,
        }
    }
}

#[cfg(test)]
enum Outbound {
    Send(Frame),
    /// The stream ended and the peer is still owed a `Close`.
    Close(EndReason),
    /// Both directions are done; the stream can end.
    Finished,
    Wait(Option<Instant>),
    Stop(AttachmentExit),
}

enum OutboundAction {
    /// Appended one length-prefixed `Data` frame to the batch buffer.
    Data,
    /// Appended one length-prefixed control or `Eof` frame; flush promptly.
    Control,
    /// Appended `Close`; flush, shut down, and exit with `EndReason`.
    Close(EndReason),
    /// Both directions are done; the stream can end.
    Finished,
    Wait(Option<Instant>),
    Stop(AttachmentExit),
}

fn encode_framed_progress(tag: u8, progress: Progress, out: &mut Vec<u8>) {
    out.extend_from_slice(&14u32.to_be_bytes());
    out.push(tag);
    out.extend_from_slice(&progress.received.to_be_bytes());
    out.extend_from_slice(&progress.window.to_be_bytes());
    out.push(u8::from(progress.eof));
}

fn encode_framed_u64(tag: u8, value: u64, out: &mut Vec<u8>) {
    out.extend_from_slice(&9u32.to_be_bytes());
    out.push(tag);
    out.extend_from_slice(&value.to_be_bytes());
}

fn encode_framed_close(out: &mut Vec<u8>) {
    out.extend_from_slice(&1u32.to_be_bytes());
    out.push(FRAME_CLOSE);
}

fn push_ring_slice(out: &mut Vec<u8>, ring: &VecDeque<u8>, start: usize, take: usize) {
    let (front, back) = ring.as_slices();
    if start < front.len() {
        let first = take.min(front.len() - start);
        out.extend_from_slice(&front[start..start + first]);
        let rest = take - first;
        if rest > 0 {
            out.extend_from_slice(&back[..rest]);
        }
    } else {
        let back_start = start - front.len();
        out.extend_from_slice(&back[back_start..back_start + take]);
    }
}

struct Inner {
    config: ResumeConfig,
    ended: Option<EndReason>,
    close_owed: bool,
    closing_since: Option<Instant>,
    /// Number of the latest attachment started, and of the latest one that took over.
    last_epoch: u64,
    promoted_epoch: u64,
    current: Option<u64>,
    outage_since: Option<Instant>,
    last_frame_at: Option<Instant>,

    tx_base: u64,
    tx_ring: VecDeque<u8>,
    tx_sent: u64,
    tx_high: u64,
    tx_peer_end: u64,
    tx_eof: bool,
    tx_eof_sent: bool,
    tx_eof_acked: bool,
    /// `(end offset, first send)` of bytes not yet acknowledged.
    sent_marks: VecDeque<(u64, Instant)>,
    /// `(end offset, start of the first outage)` of unacknowledged bytes that saw one.
    outage_marks: VecDeque<(u64, Instant)>,
    write_waker: Option<Waker>,

    rx_received: u64,
    rx_buf: VecDeque<u8>,
    rx_eof_at: Option<u64>,
    rx_eof: bool,
    advertised: Progress,
    ack_now: bool,
    ack_due: Option<Instant>,
    read_waker: Option<Waker>,

    ping_seq: u64,
    pings: VecDeque<(u64, Instant)>,
    ping_unsent: bool,
    pong_owed: Option<u64>,
    answered_ping_at: Option<Instant>,
}

impl Inner {
    fn new(config: ResumeConfig, now: Instant) -> Self {
        Self {
            config,
            ended: None,
            close_owed: false,
            closing_since: None,
            last_epoch: 0,
            promoted_epoch: 0,
            current: None,
            outage_since: Some(now),
            last_frame_at: None,
            tx_base: 0,
            tx_ring: VecDeque::new(),
            tx_sent: 0,
            tx_high: 0,
            tx_peer_end: 0,
            tx_eof: false,
            tx_eof_sent: false,
            tx_eof_acked: false,
            sent_marks: VecDeque::new(),
            outage_marks: VecDeque::new(),
            write_waker: None,
            rx_received: 0,
            rx_buf: VecDeque::new(),
            rx_eof_at: None,
            rx_eof: false,
            advertised: Progress::default(),
            ack_now: false,
            ack_due: None,
            read_waker: None,
            ping_seq: 0,
            pings: VecDeque::new(),
            ping_unsent: false,
            pong_owed: None,
            answered_ping_at: None,
        }
    }

    fn state(&self) -> ResumeState {
        match (self.ended, self.outage_since) {
            (Some(reason), _) => ResumeState::Ended(reason),
            (None, Some(since)) => ResumeState::Interrupted { since },
            (None, None) => ResumeState::Live,
        }
    }

    fn tx_end(&self) -> u64 {
        self.tx_base + self.tx_ring.len() as u64
    }

    fn progress(&self) -> Progress {
        let room = self.config.ring_capacity.saturating_sub(self.rx_buf.len());
        Progress {
            received: self.rx_received,
            window: u32::try_from(room).unwrap_or(u32::MAX),
            eof: self.rx_eof,
        }
    }

    fn detached_since(&self) -> Option<Instant> {
        self.outage_since.filter(|_| self.current.is_none())
    }

    fn end(&mut self, reason: EndReason) {
        if self.ended.is_some() {
            return;
        }
        self.ended = Some(reason);
        self.close_owed = reason != EndReason::PeerClosed;
        self.tx_ring = VecDeque::new();
        if let Some(waker) = self.read_waker.take() {
            waker.wake();
        }
        if let Some(waker) = self.write_waker.take() {
            waker.wake();
        }
    }

    fn close(&mut self, now: Instant) {
        self.tx_eof = true;
        self.closing_since.get_or_insert(now);
        if let Some(waker) = self.write_waker.take() {
            waker.wake();
        }
    }

    fn next_deadline(&self) -> Option<(Instant, EndReason)> {
        if self.ended.is_some() {
            return None;
        }
        let unacked = self
            .config
            .unacked_limit
            .zip(self.outage_marks.front())
            .map(|(limit, &(_, since))| (since + limit, EndReason::Unacknowledged));
        let detached = self
            .outage_since
            .map(|since| (since + self.config.detach_limit, EndReason::Expired));
        let closing = self
            .closing_since
            .map(|since| (since + CLOSE_LINGER, EndReason::Expired));
        [unacked, detached, closing]
            .into_iter()
            .flatten()
            .min_by_key(|&(at, _)| at)
    }

    fn expire_due(&mut self, now: Instant) {
        if let Some((at, reason)) = self.next_deadline() {
            if at <= now {
                self.end(reason);
            }
        }
    }

    fn start_outage(&mut self, now: Instant) {
        if self.outage_since.is_none() {
            self.outage_since = Some(now);
            self.mark_outage_bytes();
        }
    }

    /// Stamps every byte not already stamped by an earlier outage with the running one.
    fn mark_outage_bytes(&mut self) {
        let (Some(since), Some(_)) = (self.outage_since, self.config.unacked_limit) else {
            return;
        };
        let end = self.tx_end();
        let covered = self
            .outage_marks
            .back()
            .map_or(self.tx_base, |&(end, _)| end);
        if end <= covered {
            return;
        }
        match self.outage_marks.back_mut() {
            Some(mark) if mark.1 == since => mark.0 = end,
            _ => self.outage_marks.push_back((end, since)),
        }
    }

    fn begin_attachment(&mut self, now: Instant) -> Result<(u64, Progress), AttachmentExit> {
        self.expire_due(now);
        if let Some(reason) = self.ended {
            return Err(AttachmentExit::Ended(reason));
        }
        self.last_epoch += 1;
        Ok((self.last_epoch, self.progress()))
    }

    /// Makes attachment `epoch` the current one, now that the peer's position arrived on it.
    fn promote(
        &mut self,
        epoch: u64,
        hello: Progress,
        peer: Progress,
        now: Instant,
    ) -> Result<(), AttachmentExit> {
        self.expire_due(now);
        if let Some(reason) = self.ended {
            return Err(AttachmentExit::Ended(reason));
        }
        if epoch <= self.promoted_epoch {
            return Err(AttachmentExit::Superseded);
        }
        // The peer's position may be older than an acknowledgement the previous attachment
        // delivered since; `on_ack` never moves backwards, so sending resumes from the newer.
        self.on_ack(peer).map_err(AttachmentExit::Violation)?;
        self.promoted_epoch = epoch;
        self.current = Some(epoch);
        self.outage_since = None;
        self.last_frame_at = Some(now);
        self.tx_sent = self.tx_base;
        self.tx_eof_sent = self.tx_eof_acked;
        self.advertised = hello;
        self.ack_now = self.progress() != hello;
        self.ack_due = None;
        self.pings.clear();
        self.ping_unsent = false;
        self.pong_owed = None;
        Ok(())
    }

    fn detach(&mut self, epoch: u64, now: Instant) {
        if self.current == Some(epoch) {
            self.current = None;
            self.start_outage(now);
        }
    }

    fn retired(&self, epoch: u64) -> Option<AttachmentExit> {
        if self.current != Some(epoch) {
            Some(AttachmentExit::Superseded)
        } else {
            self.ended.map(AttachmentExit::Ended)
        }
    }

    fn apply(&mut self, epoch: u64, frame: Frame, now: Instant) -> Result<(), AttachmentExit> {
        if self.retired(epoch).is_some() {
            return Ok(());
        }
        self.last_frame_at = Some(now);
        match frame {
            Frame::Ack(peer) => self.on_ack(peer),
            Frame::Data { offset, bytes } => self.on_data(offset, &bytes, now),
            Frame::Eof { offset } => self.on_eof(offset),
            Frame::Ping(seq) => {
                self.pong_owed = Some(seq);
                Ok(())
            }
            Frame::Pong(seq) => {
                self.on_pong(seq);
                Ok(())
            }
            Frame::Close => {
                self.end(EndReason::PeerClosed);
                return Err(AttachmentExit::Ended(EndReason::PeerClosed));
            }
            Frame::Hello(_) => Err(Violation::UnexpectedFrame),
        }
        .map_err(AttachmentExit::Violation)
    }

    fn on_ack(&mut self, peer: Progress) -> Result<(), Violation> {
        if peer.received > self.tx_high {
            return Err(Violation::AckBeyondSent);
        }
        if peer.eof && !(self.tx_eof && peer.received == self.tx_end()) {
            return Err(Violation::AckBeforeEof);
        }
        if peer.received > self.tx_base {
            self.tx_ring
                .drain(..(peer.received - self.tx_base) as usize);
            if self.tx_ring.is_empty() {
                self.tx_ring.shrink_to(SHRINK_THRESHOLD);
            }
            self.tx_base = peer.received;
            self.tx_sent = self.tx_sent.max(peer.received);
            for marks in [&mut self.sent_marks, &mut self.outage_marks] {
                while marks.front().is_some_and(|&(end, _)| end <= peer.received) {
                    marks.pop_front();
                }
            }
            if let Some(waker) = self.write_waker.take() {
                waker.wake();
            }
        }
        self.tx_peer_end = self
            .tx_peer_end
            .max(peer.received.saturating_add(u64::from(peer.window)));
        self.tx_eof_acked |= peer.eof;
        Ok(())
    }

    fn on_data(&mut self, offset: u64, bytes: &[u8], now: Instant) -> Result<(), Violation> {
        if offset > self.rx_received {
            return Err(Violation::OutOfOrderData);
        }
        let end = offset
            .checked_add(bytes.len() as u64)
            .ok_or(Violation::OutOfOrderData)?;
        if self.rx_eof_at.is_some_and(|eof| end > eof) {
            return Err(Violation::DataPastEof);
        }
        if end <= self.rx_received {
            self.ack_now = true;
            return Ok(());
        }
        let new = &bytes[(self.rx_received - offset) as usize..];
        if self.rx_buf.len() + new.len() > self.config.ring_capacity {
            return Err(Violation::WindowExceeded);
        }
        self.rx_buf.extend(new);
        self.rx_received = end;
        self.rx_eof = self.rx_eof_at == Some(end);
        self.ack_due.get_or_insert(now + ACK_DELAY);
        if let Some(waker) = self.read_waker.take() {
            waker.wake();
        }
        Ok(())
    }

    fn on_eof(&mut self, offset: u64) -> Result<(), Violation> {
        if self.rx_eof_at.is_some_and(|known| known != offset) || offset < self.rx_received {
            return Err(Violation::EofConflict);
        }
        self.rx_eof_at = Some(offset);
        self.ack_now = true;
        if offset == self.rx_received {
            self.rx_eof = true;
            if let Some(waker) = self.read_waker.take() {
                waker.wake();
            }
        }
        Ok(())
    }

    fn on_pong(&mut self, answered: u64) {
        while let Some(&(seq, sent_at)) = self.pings.front() {
            if seq > answered {
                break;
            }
            self.pings.pop_front();
            self.answered_ping_at = Some(sent_at);
        }
    }

    fn ack_needed(&self, now: Instant) -> bool {
        let seen = self.advertised;
        let peer_end = seen.received.saturating_add(u64::from(seen.window));
        let true_end = self
            .rx_received
            .saturating_add(u64::from(self.progress().window));
        self.ack_now
            || (self.rx_eof && !seen.eof)
            || self.ack_due.is_some_and(|due| due <= now)
            || self.rx_received - seen.received >= ACK_STRIDE
            || true_end.saturating_sub(peer_end) >= ACK_STRIDE
            // The peer has used up its window and there is room again.
            || (peer_end <= self.rx_received && true_end > self.rx_received)
    }

    #[cfg(test)]
    fn next_outbound(&mut self, epoch: u64, now: Instant) -> Outbound {
        if self.current != Some(epoch) {
            return Outbound::Stop(AttachmentExit::Superseded);
        }
        if let Some(reason) = self.ended {
            return if std::mem::take(&mut self.close_owed) {
                Outbound::Close(reason)
            } else {
                Outbound::Stop(AttachmentExit::Ended(reason))
            };
        }
        if std::mem::take(&mut self.ping_unsent) {
            return Outbound::Send(Frame::Ping(self.ping_seq));
        }
        if let Some(seq) = self.pong_owed.take() {
            return Outbound::Send(Frame::Pong(seq));
        }
        if self.ack_needed(now) {
            self.advertised = self.progress();
            self.ack_now = false;
            self.ack_due = None;
            return Outbound::Send(Frame::Ack(self.advertised));
        }
        let limit = self.tx_end().min(self.tx_peer_end);
        if self.tx_sent < limit {
            let offset = self.tx_sent;
            let start = (offset - self.tx_base) as usize;
            let take = ((limit - offset) as usize).min(DATA_CHUNK);
            let bytes = self.tx_ring.range(start..start + take).copied().collect();
            self.tx_sent += take as u64;
            if self.tx_sent > self.tx_high {
                self.tx_high = self.tx_sent;
                self.sent_marks.push_back((self.tx_sent, now));
            }
            if let Some(waker) = self.write_waker.take() {
                waker.wake();
            }
            return Outbound::Send(Frame::Data { offset, bytes });
        }
        if self.tx_eof && !self.tx_eof_sent && self.tx_sent == self.tx_end() {
            self.tx_eof_sent = true;
            return Outbound::Send(Frame::Eof {
                offset: self.tx_sent,
            });
        }
        if self.tx_eof_acked
            && (self.closing_since.is_some() || (self.rx_eof && self.advertised.eof))
        {
            return Outbound::Finished;
        }
        Outbound::Wait(self.ack_due)
    }

    /// Encodes the next length-prefixed outbound frame directly into `out`, avoiding per-frame
    /// heap allocations and copying `tx_ring` slices directly via `VecDeque::as_slices`.
    fn encode_next_outbound(
        &mut self,
        epoch: u64,
        now: Instant,
        out: &mut Vec<u8>,
    ) -> OutboundAction {
        if self.current != Some(epoch) {
            return OutboundAction::Stop(AttachmentExit::Superseded);
        }
        if let Some(reason) = self.ended {
            return if std::mem::take(&mut self.close_owed) {
                encode_framed_close(out);
                OutboundAction::Close(reason)
            } else {
                OutboundAction::Stop(AttachmentExit::Ended(reason))
            };
        }
        if std::mem::take(&mut self.ping_unsent) {
            encode_framed_u64(FRAME_PING, self.ping_seq, out);
            return OutboundAction::Control;
        }
        if let Some(seq) = self.pong_owed.take() {
            encode_framed_u64(FRAME_PONG, seq, out);
            return OutboundAction::Control;
        }
        if self.ack_needed(now) {
            self.advertised = self.progress();
            self.ack_now = false;
            self.ack_due = None;
            encode_framed_progress(FRAME_ACK, self.advertised, out);
            return OutboundAction::Control;
        }
        let limit = self.tx_end().min(self.tx_peer_end);
        if self.tx_sent < limit {
            let offset = self.tx_sent;
            let start = (offset - self.tx_base) as usize;
            let take = ((limit - offset) as usize).min(DATA_CHUNK);
            let payload_len = (1 + 8 + take) as u32;
            out.reserve(4 + 1 + 8 + take);
            out.extend_from_slice(&payload_len.to_be_bytes());
            out.push(FRAME_DATA);
            out.extend_from_slice(&offset.to_be_bytes());
            push_ring_slice(out, &self.tx_ring, start, take);
            self.tx_sent += take as u64;
            if self.tx_sent > self.tx_high {
                self.tx_high = self.tx_sent;
                self.sent_marks.push_back((self.tx_sent, now));
            }
            if let Some(waker) = self.write_waker.take() {
                waker.wake();
            }
            return OutboundAction::Data;
        }
        if self.tx_eof && !self.tx_eof_sent && self.tx_sent == self.tx_end() {
            self.tx_eof_sent = true;
            encode_framed_u64(FRAME_EOF, self.tx_sent, out);
            return OutboundAction::Control;
        }
        if self.tx_eof_acked
            && (self.closing_since.is_some() || (self.rx_eof && self.advertised.eof))
        {
            return OutboundAction::Finished;
        }
        OutboundAction::Wait(self.ack_due)
    }
}

struct Shared {
    inner: Mutex<Inner>,
    /// Wakes the attachment writer, the retirement watch and the deadline task.
    changes: watch::Sender<()>,
    state: watch::Sender<ResumeState>,
}

impl Shared {
    fn update<R>(&self, apply: impl FnOnce(&mut Inner) -> R) -> R {
        let mut inner = self.inner.lock();
        let result = apply(&mut inner);
        let state = inner.state();
        self.state
            .send_if_modified(|seen| std::mem::replace(seen, state) != state);
        drop(inner);
        self.changes.send_replace(());
        result
    }
}

/// Ends the stream when one of its limits passes, whether or not anything is attached.
async fn enforce_deadlines(shared: Arc<Shared>) {
    let mut changes = shared.changes.subscribe();
    loop {
        changes.mark_unchanged();
        let (ended, deadline) = {
            let inner = shared.inner.lock();
            (inner.ended.is_some(), inner.next_deadline())
        };
        if ended {
            return;
        }
        match deadline {
            Some((at, _)) => tokio::select! {
                _ = changes.changed() => {}
                () = tokio::time::sleep_until(at) => {
                    shared.update(|inner| inner.expire_due(Instant::now()));
                }
            },
            None => {
                _ = changes.changed().await;
            }
        }
    }
}

/// The control handle of one side of a stream. Clones refer to the same stream.
#[derive(Clone)]
pub struct ResumePipe {
    shared: Arc<Shared>,
}

impl ResumePipe {
    /// A new, not yet attached stream and its application side. Must run inside a tokio
    /// runtime; the detach limit counts from here until the first attachment.
    pub fn new(config: ResumeConfig) -> (Self, ResumeIo) {
        let inner = Inner::new(config, Instant::now());
        let shared = Arc::new(Shared {
            state: watch::Sender::new(inner.state()),
            changes: watch::Sender::new(()),
            inner: Mutex::new(inner),
        });
        tokio::spawn(enforce_deadlines(Arc::clone(&shared)));
        (
            Self {
                shared: Arc::clone(&shared),
            },
            ResumeIo { shared },
        )
    }

    /// Exchanges positions over `transport` and, once the peer answered, takes the stream over
    /// from the previous attachment, which keeps serving until then. Cancelling changes nothing.
    pub async fn attach<T>(&self, transport: T) -> Result<Attachment<T>, AttachmentExit>
    where
        T: AsyncRead + AsyncWrite + Unpin,
    {
        let (epoch, hello) = self
            .shared
            .update(|inner| inner.begin_attachment(Instant::now()))?;
        let (mut reader, mut writer) = tokio::io::split(transport);
        if let Err(error) = write_frame(&mut writer, &Frame::Hello(hello).encode()).await {
            tracing::debug!(%error, "resume attachment: hello write failed");
            return Err(AttachmentExit::Disconnected);
        }
        let Frame::Hello(peer) = receive(&mut reader, HELLO_TIMEOUT).await? else {
            return Err(AttachmentExit::Violation(Violation::UnexpectedFrame));
        };
        self.shared
            .update(|inner| inner.promote(epoch, hello, peer, Instant::now()))?;
        Ok(Attachment {
            shared: Arc::clone(&self.shared),
            epoch,
            reader,
            writer,
        })
    }

    /// A watch of the stream's state; the value changes only when the state does.
    pub fn state(&self) -> watch::Receiver<ResumeState> {
        self.shared.state.subscribe()
    }

    /// Starts the outage clocks while the old attachment is still open, when a replacement is
    /// being dialed. No effect during an outage that is already running.
    pub fn begin_outage(&self) {
        self.shared.update(|inner| {
            if inner.ended.is_none() {
                inner.start_outage(Instant::now());
            }
        });
    }

    /// Declares the still open attachment recovered. Bytes that saw the outage keep their
    /// deadline; without an attachment the outage continues.
    pub fn end_outage(&self) {
        self.shared.update(|inner| {
            if inner.current.is_some() {
                inner.outage_since = None;
            }
        });
    }

    /// Asks the peer for an answer on the current attachment, independently of its window.
    pub fn ping(&self) {
        self.shared.update(|inner| {
            if inner.ended.is_none() {
                inner.ping_seq += 1;
                inner.pings.push_back((inner.ping_seq, Instant::now()));
                inner.ping_unsent = true;
            }
        });
    }

    /// When a frame last arrived on the current or latest attachment.
    pub fn last_frame_at(&self) -> Option<Instant> {
        self.shared.inner.lock().last_frame_at
    }

    /// Since when the oldest sent byte or ping has been waiting for its answer. Bytes not yet
    /// sent, including those held back by the peer's window, do not count.
    pub fn unanswered_since(&self) -> Option<Instant> {
        let inner = self.shared.inner.lock();
        let byte = inner.sent_marks.front().map(|&(_, at)| at);
        let ping = inner.pings.front().map(|&(_, at)| at);
        byte.into_iter().chain(ping).min()
    }

    /// Whether every byte first sent before `moment` has been acknowledged.
    pub fn acked_through(&self, moment: Instant) -> bool {
        let inner = self.shared.inner.lock();
        inner.sent_marks.front().is_none_or(|&(_, at)| at >= moment)
    }

    /// Whether the peer answered a ping made at or after `moment`.
    pub fn ping_answered_since(&self, moment: Instant) -> bool {
        let inner = self.shared.inner.lock();
        inner.answered_ping_at.is_some_and(|at| at >= moment)
    }

    /// Stops accepting writes, delivers what was accepted, then sends `Close`. Gives up after
    /// 5 s without an acknowledgement.
    pub fn close(&self) {
        self.shared.update(|inner| inner.close(Instant::now()));
    }

    /// Discards unsent and unacknowledged bytes and ends the stream at once.
    pub fn abort(&self) {
        self.shared.update(|inner| inner.end(EndReason::Aborted));
    }
}

/// A transport that has taken over the stream. Dropping it, or the future of [`Self::run`],
/// detaches the stream unless a newer attachment already has it.
pub struct Attachment<T> {
    shared: Arc<Shared>,
    epoch: u64,
    reader: ReadHalf<T>,
    writer: WriteHalf<T>,
}

impl<T: AsyncRead + AsyncWrite> Attachment<T> {
    /// Carries the stream until the transport fails or falls silent for 45 s, the peer breaks
    /// the protocol, a newer attachment takes over, or the stream ends.
    pub async fn run(mut self) -> AttachmentExit {
        tokio::select! {
            exit = read_frames(&self.shared, self.epoch, &mut self.reader) => exit,
            exit = write_frames(&self.shared, self.epoch, &mut self.writer) => exit,
            exit = retirement(&self.shared, self.epoch) => exit,
        }
    }
}

impl<T> Drop for Attachment<T> {
    fn drop(&mut self) {
        let epoch = self.epoch;
        self.shared
            .update(|inner| inner.detach(epoch, Instant::now()));
    }
}

async fn receive<R: AsyncRead + Unpin>(
    reader: &mut R,
    limit: Duration,
) -> Result<Frame, AttachmentExit> {
    let raw = match tokio::time::timeout(limit, read_frame_or_end(reader, MAX_FRAME)).await {
        Ok(Ok(Some(raw))) => raw,
        Ok(Ok(None)) => return Err(AttachmentExit::Disconnected),
        Ok(Err(AttachError::FrameTooLarge(_))) => {
            return Err(AttachmentExit::Violation(Violation::MalformedFrame))
        }
        Ok(Err(error)) => {
            tracing::debug!(%error, "resume attachment: read failed");
            return Err(AttachmentExit::Disconnected);
        }
        Err(_) => return Err(AttachmentExit::Silent),
    };
    Frame::decode(&raw).ok_or(AttachmentExit::Violation(Violation::MalformedFrame))
}

async fn read_frames<R: AsyncRead + Unpin>(
    shared: &Shared,
    epoch: u64,
    reader: &mut R,
) -> AttachmentExit {
    loop {
        let applied = match receive(reader, SILENT_LIMIT).await {
            Ok(frame) => shared.update(|inner| inner.apply(epoch, frame, Instant::now())),
            Err(exit) => Err(exit),
        };
        if let Err(exit) = applied {
            return exit;
        }
    }
}

async fn write_and_flush_batch<W: AsyncWrite + Unpin>(
    writer: &mut W,
    bytes: &[u8],
) -> io::Result<()> {
    writer.write_all(bytes).await?;
    writer.flush().await
}

async fn write_frames<W: AsyncWrite + Unpin>(
    shared: &Shared,
    epoch: u64,
    writer: &mut W,
) -> AttachmentExit {
    let mut changes = shared.changes.subscribe();
    let mut keepalive_at = Instant::now() + KEEPALIVE_INTERVAL;
    let mut batch = Vec::with_capacity(4 + MAX_FRAME);
    loop {
        changes.mark_unchanged();
        batch.clear();
        let mut exit_after_flush: Option<AttachmentExit> = None;
        let mut wait_ack_due: Option<Option<Instant>> = None;
        let mut stop_now: Option<AttachmentExit> = None;
        let mut finished = false;

        {
            let now = Instant::now();
            let mut inner = shared.inner.lock();
            loop {
                match inner.encode_next_outbound(epoch, now, &mut batch) {
                    OutboundAction::Data => {
                        if batch.len() >= WRITE_BATCH_LIMIT {
                            break;
                        }
                    }
                    OutboundAction::Control => {
                        break;
                    }
                    OutboundAction::Close(reason) => {
                        exit_after_flush = Some(AttachmentExit::Ended(reason));
                        break;
                    }
                    OutboundAction::Finished => {
                        finished = true;
                        break;
                    }
                    OutboundAction::Wait(ack_due) => {
                        wait_ack_due = Some(ack_due);
                        break;
                    }
                    OutboundAction::Stop(exit) => {
                        stop_now = Some(exit);
                        break;
                    }
                }
            }
        }

        if !batch.is_empty() {
            if let Err(error) = write_and_flush_batch(writer, &batch).await {
                tracing::debug!(%error, "resume attachment: write failed");
                // The reader may still hold the peer's `Close`.
                tokio::time::sleep(DRAIN_GRACE).await;
                return AttachmentExit::Disconnected;
            }
            keepalive_at = Instant::now() + KEEPALIVE_INTERVAL;
            if batch.capacity() > WRITE_BATCH_LIMIT * 2 {
                batch.shrink_to(WRITE_BATCH_LIMIT);
            }
        }

        if let Some(exit) = exit_after_flush {
            if let Err(error) = writer.shutdown().await {
                tracing::debug!(%error, "resume attachment: shutdown after close failed");
            }
            return exit;
        }
        if finished {
            shared.update(|inner| inner.end(EndReason::Closed));
            continue;
        }
        if let Some(exit) = stop_now {
            return exit;
        }
        if let Some(ack_due) = wait_ack_due {
            if batch.is_empty() {
                let wake_at = ack_due.map_or(keepalive_at, |due| due.min(keepalive_at));
                tokio::select! {
                    _ = changes.changed() => {}
                    () = tokio::time::sleep_until(wake_at) => {
                        if Instant::now() >= keepalive_at {
                            shared.inner.lock().ack_now = true;
                            keepalive_at = Instant::now() + KEEPALIVE_INTERVAL;
                        }
                    }
                }
            }
        }
    }
}

/// Resolves once the attachment may no longer carry the stream, even if its transport is stuck.
async fn retirement(shared: &Shared, epoch: u64) -> AttachmentExit {
    let mut changes = shared.changes.subscribe();
    let exit = loop {
        changes.mark_unchanged();
        let retired = shared.inner.lock().retired(epoch);
        if let Some(exit) = retired {
            break exit;
        }
        _ = changes.changed().await;
    };
    if matches!(exit, AttachmentExit::Ended(_)) {
        // Lets the writer hand the peer the `Close` it is owed.
        tokio::time::sleep(DRAIN_GRACE).await;
    }
    exit
}

/// The application side of a stream. Reads end cleanly only where the peer's stream ended;
/// dropping it closes the stream as [`ResumePipe::close`] does.
pub struct ResumeIo {
    shared: Arc<Shared>,
}

impl AsyncRead for ResumeIo {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        let mut inner = self.shared.inner.lock();
        if !inner.rx_buf.is_empty() {
            let take = buf.remaining().min(inner.rx_buf.len());
            let (front, back) = inner.rx_buf.as_slices();
            let head = take.min(front.len());
            buf.put_slice(&front[..head]);
            buf.put_slice(&back[..take - head]);
            inner.rx_buf.drain(..take);
            if inner.rx_buf.is_empty() {
                inner.rx_buf.shrink_to(SHRINK_THRESHOLD);
            }
            let ack = inner.ack_needed(Instant::now());
            drop(inner);
            if ack {
                self.shared.changes.send_replace(());
            }
            return Poll::Ready(Ok(()));
        }
        if inner.rx_eof {
            return Poll::Ready(Ok(()));
        }
        match inner.ended {
            Some(EndReason::Closed) => Poll::Ready(Ok(())),
            Some(reason) => {
                Poll::Ready(Err(io::Error::new(io::ErrorKind::ConnectionReset, reason)))
            }
            None => {
                inner.read_waker = Some(cx.waker().clone());
                Poll::Pending
            }
        }
    }
}

impl AsyncWrite for ResumeIo {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        if data.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let mut inner = self.shared.inner.lock();
        if let Some(reason) = inner.ended {
            return Poll::Ready(Err(io::Error::new(io::ErrorKind::BrokenPipe, reason)));
        }
        if inner.tx_eof {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "resumable stream is shut down",
            )));
        }
        let unsent = (inner.tx_end() - inner.tx_sent) as usize;
        let ring = inner.config.ring_capacity;
        let take = data
            .len()
            .min(ring.saturating_sub(inner.tx_ring.len()))
            .min(inner.config.unsent_limit.saturating_sub(unsent));
        if take == 0 {
            inner.write_waker = Some(cx.waker().clone());
            return Poll::Pending;
        }
        inner.tx_ring.extend(&data[..take]);
        inner.mark_outage_bytes();
        drop(inner);
        self.shared.changes.send_replace(());
        Poll::Ready(Ok(take))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.shared.inner.lock().ended {
            Some(reason) if reason != EndReason::Closed => {
                Poll::Ready(Err(io::Error::new(io::ErrorKind::BrokenPipe, reason)))
            }
            _ => Poll::Ready(Ok(())),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.shared.update(|inner| inner.tx_eof = true);
        Poll::Ready(Ok(()))
    }
}

impl Drop for ResumeIo {
    fn drop(&mut self) {
        self.shared.update(|inner| {
            inner.close(Instant::now());
            inner.rx_buf = VecDeque::new();
            inner.read_waker = None;
        });
    }
}

struct Registered {
    owner: ResumeOwner,
    pipe: ResumePipe,
}

/// The streams a host serves, keyed by stream id; keep one per host process so that the limits
/// of 64 streams, 32 per device, hold.
#[derive(Default)]
pub struct ResumeRegistry {
    streams: Mutex<HashMap<String, Registered>>,
}

impl ResumeRegistry {
    /// Creates the stream `id` for `owner`. At a limit, the device's longest detached stream is
    /// aborted to make room; with none, the answer is `Limit`. A taken or malformed id is
    /// `Unknown`.
    pub fn open(
        &self,
        id: &str,
        owner: ResumeOwner,
    ) -> Result<(ResumePipe, ResumeIo), ResumeRefusal> {
        let mut streams = self.streams.lock();
        streams.retain(|_, stream| stream.pipe.shared.inner.lock().ended.is_none());
        if !is_valid_resume_id(id) || streams.contains_key(id) {
            return Err(ResumeRefusal::Unknown);
        }
        let of_device = streams
            .values()
            .filter(|stream| stream.owner.device_key == owner.device_key)
            .count();
        if of_device >= MAX_RESUME_STREAMS_PER_DEVICE || streams.len() >= MAX_RESUME_STREAMS {
            let oldest = streams
                .iter()
                .filter(|(_, stream)| stream.owner.device_key == owner.device_key)
                .filter_map(|(id, stream)| {
                    let inner = stream.pipe.shared.inner.lock();
                    inner.detached_since().map(|since| (since, id))
                })
                .min()
                .map(|(_, id)| id.clone())
                .ok_or(ResumeRefusal::Limit)?;
            if let Some(evicted) = streams.remove(&oldest) {
                tracing::info!("resumable stream limit reached: evicting a detached stream");
                evicted.pipe.abort();
            }
        }
        let (pipe, io) = ResumePipe::new(ResumeConfig::host());
        streams.insert(
            id.to_owned(),
            Registered {
                owner,
                pipe: pipe.clone(),
            },
        );
        Ok((pipe, io))
    }

    /// The live stream `id`, if it belongs to this device key and enrollment epoch. The caller
    /// attaches the new transport to it.
    pub fn resume(&self, id: &str, owner: &ResumeOwner) -> Result<ResumePipe, ResumeRefusal> {
        self.streams
            .lock()
            .get(id)
            .filter(|stream| {
                stream.owner == *owner && stream.pipe.shared.inner.lock().ended.is_none()
            })
            .map(|stream| stream.pipe.clone())
            .ok_or(ResumeRefusal::Unknown)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::{rngs::StdRng, Rng, SeedableRng};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, DuplexStream};
    use tokio::time::{advance, sleep, timeout};

    const WAIT: Duration = Duration::from_secs(5);

    async fn send(peer: &mut DuplexStream, frame: Frame) {
        write_frame(peer, &frame.encode())
            .await
            .expect("send frame");
    }

    async fn recv(peer: &mut DuplexStream) -> Frame {
        receive(peer, WAIT).await.expect("receive frame")
    }

    fn position(received: u64, window: u32) -> Progress {
        Progress {
            received,
            window,
            eof: false,
        }
    }

    /// Attaches `pipe` to a hand-driven peer that has received nothing and offers `window`.
    async fn attach_to_peer(
        pipe: &ResumePipe,
        window: u32,
    ) -> (Attachment<DuplexStream>, DuplexStream) {
        let (near, mut peer) = tokio::io::duplex(1024 * 1024);
        let (attachment, ()) = tokio::join!(pipe.attach(near), async {
            assert!(matches!(recv(&mut peer).await, Frame::Hello(_)));
            send(&mut peer, Frame::Hello(position(0, window))).await;
        });
        (attachment.expect("attach"), peer)
    }

    /// Attaches two pipes to the two ends of one in-memory connection.
    async fn connect(
        client: &ResumePipe,
        host: &ResumePipe,
    ) -> (Attachment<DuplexStream>, Attachment<DuplexStream>) {
        let (near, far) = tokio::io::duplex(64 * 1024);
        let (near, far) = tokio::join!(client.attach(near), host.attach(far));
        (near.expect("client attach"), far.expect("host attach"))
    }

    async fn until(pipe: &ResumePipe, done: impl Fn(&Inner) -> bool) {
        let mut changes = pipe.shared.changes.subscribe();
        timeout(WAIT, async {
            while !done(&pipe.shared.inner.lock()) {
                changes.changed().await.expect("pipe alive");
            }
        })
        .await
        .expect("condition reached");
    }

    async fn ended(pipe: &ResumePipe) -> ResumeState {
        let mut state = pipe.state();
        let ended = timeout(
            Duration::from_secs(600),
            state.wait_for(|state| matches!(state, ResumeState::Ended(_))),
        )
        .await
        .expect("stream ends")
        .expect("pipe alive");
        *ended
    }

    async fn forward(
        mut from: impl AsyncRead + Unpin,
        mut to: impl AsyncWrite + Unpin,
        budget: &AtomicUsize,
    ) {
        let mut buffer = [0u8; 4096];
        loop {
            let read = match from.read(&mut buffer).await {
                Ok(0) | Err(_) => return,
                Ok(read) => read,
            };
            let left = budget
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                    Some(left.saturating_sub(read))
                })
                .expect("the update always applies");
            if to.write_all(&buffer[..read.min(left)]).await.is_err() || left <= read {
                return;
            }
        }
    }

    /// A connection that breaks, possibly inside a frame, after carrying `budget` bytes.
    fn severed_link(budget: usize) -> (DuplexStream, DuplexStream) {
        let (near, near_far) = tokio::io::duplex(64 * 1024);
        let (far, far_far) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move {
            let budget = AtomicUsize::new(budget);
            let (near_reader, near_writer) = tokio::io::split(near_far);
            let (far_reader, far_writer) = tokio::io::split(far_far);
            tokio::select! {
                () = forward(near_reader, far_writer, &budget) => {}
                () = forward(far_reader, near_writer, &budget) => {}
            }
        });
        (near, far)
    }

    async fn exchange(io: ResumeIo, outgoing: Vec<u8>) -> (Vec<u8>, ResumeIo) {
        let (mut reader, mut writer) = tokio::io::split(io);
        let mut incoming = Vec::new();
        let ((), received) = tokio::join!(
            async {
                writer.write_all(&outgoing).await.expect("write");
                writer.shutdown().await.expect("shutdown");
            },
            reader.read_to_end(&mut incoming),
        );
        received.expect("read");
        (incoming, reader.unsplit(writer))
    }

    #[tokio::test(start_paused = true)]
    async fn bytes_survive_fifty_connections_cut_at_random_points() {
        const LENGTH: usize = 8 * 1024 * 1024;
        const CUTS: usize = 50;
        let mut rng = StdRng::seed_from_u64(7);
        let mut upload = vec![0u8; LENGTH];
        rng.fill(&mut upload[..]);
        let mut download = vec![0u8; LENGTH];
        rng.fill(&mut download[..]);
        let (client, client_io) = ResumePipe::new(ResumeConfig::client());
        let (host, host_io) = ResumePipe::new(ResumeConfig::host());
        let client_app = tokio::spawn(exchange(client_io, upload.clone()));
        let host_app = tokio::spawn(exchange(host_io, download.clone()));

        timeout(Duration::from_secs(600), async {
            for cut in 0..=CUTS {
                let budget = if cut < CUTS {
                    rng.gen_range(1..=256 * 1024)
                } else {
                    usize::MAX
                };
                let (near, far) = severed_link(budget);
                let (near, far) = tokio::join!(client.attach(near), host.attach(far));
                if let (Ok(near), Ok(far)) = (near, far) {
                    tokio::join!(near.run(), far.run());
                }
            }
        })
        .await
        .expect("both directions finish");

        let (client_got, _client_io) = timeout(WAIT, client_app)
            .await
            .expect("client app finishes")
            .expect("client app");
        let (host_got, _host_io) = timeout(WAIT, host_app)
            .await
            .expect("host app finishes")
            .expect("host app");
        assert!(client_got == download, "download differs");
        assert!(host_got == upload, "upload differs");
    }

    #[tokio::test(start_paused = true)]
    async fn a_replaced_attachment_can_neither_deliver_nor_acknowledge() {
        let (pipe, mut io) = ResumePipe::new(ResumeConfig::host());
        let (first, _first_peer) = attach_to_peer(&pipe, 1024).await;
        let (second, _second_peer) = attach_to_peer(&pipe, 1024).await;
        io.write_all(b"ab").await.expect("write");
        let now = Instant::now();
        let later = now + Duration::from_millis(1);
        assert!(matches!(
            pipe.shared.inner.lock().next_outbound(second.epoch, now),
            Outbound::Send(Frame::Data { .. })
        ));

        for frame in [
            Frame::Ack(position(2, 1024)),
            Frame::Data {
                offset: 0,
                bytes: b"stale".to_vec(),
            },
        ] {
            let applied = pipe
                .shared
                .update(|inner| inner.apply(first.epoch, frame, now));
            assert_eq!(applied, Ok(()));
        }
        assert!(!pipe.acked_through(later));
        assert!(pipe.shared.inner.lock().rx_buf.is_empty());

        let applied = pipe
            .shared
            .update(|inner| inner.apply(second.epoch, Frame::Ack(position(2, 1024)), now));
        assert_eq!(applied, Ok(()));
        assert!(pipe.acked_through(later));
    }

    #[tokio::test(start_paused = true)]
    async fn the_old_attachment_serves_until_the_replacement_is_answered() {
        let (pipe, mut io) = ResumePipe::new(ResumeConfig::client());
        let (first, mut first_peer) = attach_to_peer(&pipe, 1024).await;
        let first = tokio::spawn(first.run());
        let (near, mut second_peer) = tokio::io::duplex(1024);
        let replacement = tokio::spawn({
            let pipe = pipe.clone();
            async move { pipe.attach(near).await }
        });
        assert!(matches!(recv(&mut second_peer).await, Frame::Hello(_)));

        send(
            &mut first_peer,
            Frame::Data {
                offset: 0,
                bytes: b"old".to_vec(),
            },
        )
        .await;
        let mut got = [0u8; 3];
        timeout(WAIT, io.read_exact(&mut got))
            .await
            .expect("old attachment still delivers")
            .expect("read");
        assert_eq!(&got, b"old");
        assert!(!first.is_finished());

        send(&mut second_peer, Frame::Hello(position(0, 1024))).await;
        let exit = timeout(WAIT, first).await.expect("retired").expect("run");
        assert_eq!(exit, AttachmentExit::Superseded);
        assert!(replacement.await.expect("attach task").is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn a_full_ring_blocks_the_writer_until_bytes_are_acknowledged() {
        let config = ResumeConfig {
            ring_capacity: 1024,
            ..ResumeConfig::host()
        };
        let (pipe, mut io) = ResumePipe::new(config);
        let (attachment, mut peer) = attach_to_peer(&pipe, 1024 * 1024).await;
        tokio::spawn(attachment.run());
        io.write_all(&[7; 1024]).await.expect("fill the ring");
        let mut sent = 0;
        while sent < 1024 {
            if let Frame::Data { bytes, .. } = recv(&mut peer).await {
                sent += bytes.len();
            }
        }
        assert!(timeout(Duration::from_secs(1), io.write(&[8]))
            .await
            .is_err());

        send(&mut peer, Frame::Ack(position(512, 1024 * 1024))).await;
        let accepted = timeout(WAIT, io.write(&[8; 4096]))
            .await
            .expect("room again")
            .expect("write");
        assert_eq!(accepted, 512);
    }

    #[tokio::test(start_paused = true)]
    async fn at_most_64_kib_is_accepted_before_it_is_sent() {
        let (pipe, mut io) = ResumePipe::new(ResumeConfig::client());
        let data = vec![1u8; 1024 * 1024];
        assert_eq!(io.write(&data).await.expect("write"), 64 * 1024);
        assert!(timeout(Duration::from_secs(1), io.write(&data))
            .await
            .is_err());

        // Sending makes room again although nothing is acknowledged.
        let (attachment, _peer) = attach_to_peer(&pipe, 16 * 1024).await;
        tokio::spawn(attachment.run());
        let accepted = timeout(WAIT, io.write(&data))
            .await
            .expect("room again")
            .expect("write");
        assert_eq!(accepted, 16 * 1024);
    }

    #[tokio::test(start_paused = true)]
    async fn a_single_byte_is_acknowledged_within_100_ms() {
        let (pipe, _io) = ResumePipe::new(ResumeConfig::host());
        let (attachment, mut peer) = attach_to_peer(&pipe, 1024).await;
        tokio::spawn(attachment.run());
        send(
            &mut peer,
            Frame::Data {
                offset: 0,
                bytes: vec![1],
            },
        )
        .await;
        let reply = timeout(Duration::from_millis(100), recv(&mut peer))
            .await
            .expect("acknowledged in time");
        assert_eq!(reply, Frame::Ack(position(1, RING_CAPACITY as u32 - 1)));
    }

    #[tokio::test(start_paused = true)]
    async fn a_detached_stream_expires_at_its_limit_and_wakes_the_reader() {
        for (config, limit) in [(ResumeConfig::client(), 25), (ResumeConfig::host(), 45)] {
            let start = Instant::now();
            let (pipe, mut io) = ResumePipe::new(config);
            let error = io.read(&mut [0; 1]).await.expect_err("expired");
            assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
            assert_eq!(start.elapsed().as_secs(), limit);
            assert_eq!(
                *pipe.state().borrow(),
                ResumeState::Ended(EndReason::Expired)
            );
            let refused = pipe.attach(tokio::io::duplex(64).0).await;
            assert!(matches!(
                refused,
                Err(AttachmentExit::Ended(EndReason::Expired))
            ));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_attachment_is_detached_after_45_s_and_then_expires() {
        let (pipe, _io) = ResumePipe::new(ResumeConfig::host());
        let (attachment, _peer) = attach_to_peer(&pipe, 1024).await;
        let start = Instant::now();
        assert_eq!(attachment.run().await, AttachmentExit::Silent);
        assert_eq!(start.elapsed().as_secs(), 45);
        assert!(matches!(
            *pipe.state().borrow(),
            ResumeState::Interrupted { .. }
        ));
        assert_eq!(ended(&pipe).await, ResumeState::Ended(EndReason::Expired));
        assert_eq!(start.elapsed().as_secs(), 90);
    }

    #[tokio::test(start_paused = true)]
    async fn an_idle_attachment_stays_attached_and_answers_pings() {
        let (client, _client_io) = ResumePipe::new(ResumeConfig::client());
        let (host, _host_io) = ResumePipe::new(ResumeConfig::host());
        let (near, far) = connect(&client, &host).await;
        let near = tokio::spawn(near.run());
        let far = tokio::spawn(far.run());
        sleep(Duration::from_secs(180)).await;
        assert!(!near.is_finished() && !far.is_finished());
        assert_eq!(*client.state().borrow(), ResumeState::Live);

        let asked = Instant::now();
        client.ping();
        until(&client, |inner| inner.answered_ping_at == Some(asked)).await;
    }

    #[tokio::test(start_paused = true)]
    async fn unanswered_bytes_and_pings_are_visible_until_the_peer_answers() {
        let (pipe, mut io) = ResumePipe::new(ResumeConfig::client());
        let (attachment, mut peer) = attach_to_peer(&pipe, 1024).await;
        tokio::spawn(attachment.run());
        assert_eq!(pipe.unanswered_since(), None);

        let dialed = Instant::now();
        io.write_all(b"x").await.expect("write");
        assert_eq!(
            recv(&mut peer).await,
            Frame::Data {
                offset: 0,
                bytes: b"x".to_vec(),
            }
        );
        assert_eq!(pipe.unanswered_since(), Some(dialed));
        assert!(!pipe.acked_through(dialed + Duration::from_millis(1)));
        pipe.ping();
        let Frame::Ping(seq) = recv(&mut peer).await else {
            panic!("expected a ping");
        };
        assert!(!pipe.ping_answered_since(dialed));

        advance(Duration::from_secs(1)).await;
        let answered = Instant::now();
        send(&mut peer, Frame::Ack(position(1, 1024))).await;
        send(&mut peer, Frame::Pong(seq)).await;
        until(&pipe, |inner| inner.answered_ping_at.is_some()).await;
        assert_eq!(pipe.unanswered_since(), None);
        assert!(pipe.acked_through(answered));
        assert!(pipe.ping_answered_since(dialed));
        assert_eq!(pipe.last_frame_at(), Some(answered));
    }

    #[tokio::test(start_paused = true)]
    async fn a_byte_unacknowledged_across_two_outages_is_discarded_25_s_after_the_first() {
        let (pipe, mut io) = ResumePipe::new(ResumeConfig::client());
        let (_attachment, _peer) = attach_to_peer(&pipe, 1024).await;
        io.write_all(b"x").await.expect("write");
        let first_outage = Instant::now();
        pipe.begin_outage();
        advance(Duration::from_secs(4)).await;
        pipe.end_outage();
        advance(Duration::from_secs(15)).await;
        pipe.begin_outage();
        pipe.end_outage();
        assert_eq!(*pipe.state().borrow(), ResumeState::Live);

        assert_eq!(
            ended(&pipe).await,
            ResumeState::Ended(EndReason::Unacknowledged)
        );
        assert_eq!(first_outage.elapsed().as_secs(), 25);
        assert!(pipe.shared.inner.lock().tx_ring.is_empty());
        assert!(io.write(b"y").await.is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn a_byte_acknowledged_after_an_outage_leaves_the_stream_alive() {
        let (client, mut client_io) = ResumePipe::new(ResumeConfig::client());
        let (host, _host_io) = ResumePipe::new(ResumeConfig::host());
        let (near, far) = connect(&client, &host).await;
        tokio::spawn(near.run());
        tokio::spawn(far.run());
        client_io.write_all(b"x").await.expect("write");
        client.begin_outage();
        until(&client, |inner| inner.tx_base == 1).await;
        client.end_outage();
        sleep(Duration::from_secs(60)).await;
        assert_eq!(*client.state().borrow(), ResumeState::Live);
    }

    #[tokio::test(start_paused = true)]
    async fn an_acknowledgement_beyond_what_was_sent_ends_the_attachment() {
        let (pipe, _io) = ResumePipe::new(ResumeConfig::host());
        let (attachment, mut peer) = attach_to_peer(&pipe, 1024).await;
        send(&mut peer, Frame::Ack(position(1, 1024))).await;
        let exit = timeout(WAIT, attachment.run()).await.expect("ends");
        assert_eq!(exit, AttachmentExit::Violation(Violation::AckBeyondSent));
        assert!(matches!(
            *pipe.state().borrow(),
            ResumeState::Interrupted { .. }
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn close_delivers_accepted_bytes_and_then_ends_both_sides() {
        let (client, mut client_io) = ResumePipe::new(ResumeConfig::client());
        let (host, mut host_io) = ResumePipe::new(ResumeConfig::host());
        let (near, far) = connect(&client, &host).await;
        let near = tokio::spawn(near.run());
        let far = tokio::spawn(far.run());
        client_io.write_all(b"last words").await.expect("write");
        client.close();

        let mut got = Vec::new();
        timeout(WAIT, host_io.read_to_end(&mut got))
            .await
            .expect("stream ends")
            .expect("clean end");
        assert_eq!(got, b"last words");
        let near = timeout(WAIT, near).await.expect("client ends");
        let far = timeout(WAIT, far).await.expect("host ends");
        assert_eq!(near.expect("run"), AttachmentExit::Ended(EndReason::Closed));
        assert_eq!(
            far.expect("run"),
            AttachmentExit::Ended(EndReason::PeerClosed)
        );
        assert!(host_io.write(b"late").await.is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn abort_fails_both_application_sides() {
        let (client, mut client_io) = ResumePipe::new(ResumeConfig::client());
        let (host, mut host_io) = ResumePipe::new(ResumeConfig::host());
        let (near, far) = connect(&client, &host).await;
        let near = tokio::spawn(near.run());
        tokio::spawn(far.run());
        client.abort();

        let exit = timeout(WAIT, near).await.expect("ends").expect("run");
        assert_eq!(exit, AttachmentExit::Ended(EndReason::Aborted));
        let error = timeout(WAIT, host_io.read(&mut [0; 1]))
            .await
            .expect("host is told")
            .expect_err("truncated stream");
        assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
        assert!(client_io.write(b"x").await.is_err());
        assert!(client_io.read(&mut [0; 1]).await.is_err());
    }

    fn owner(device: u8, enrollment_epoch: &str) -> ResumeOwner {
        ResumeOwner {
            device_key: [device; 32],
            enrollment_epoch: enrollment_epoch.to_owned(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn only_the_owning_device_and_enrollment_can_resume() {
        let registry = ResumeRegistry::default();
        let id = mint_resume_id();
        assert!(is_valid_resume_id(&id));
        let (pipe, _io) = registry.open(&id, owner(1, "a")).expect("open");
        assert!(registry.resume(&id, &owner(1, "a")).is_ok());
        for (id, owner) in [
            (id.clone(), owner(2, "a")),
            (id.clone(), owner(1, "b")),
            (mint_resume_id(), owner(1, "a")),
        ] {
            assert_eq!(
                registry.resume(&id, &owner).err(),
                Some(ResumeRefusal::Unknown)
            );
        }
        for taken_or_malformed in [id.as_str(), "ABCDEF"] {
            assert_eq!(
                registry.open(taken_or_malformed, owner(1, "a")).err(),
                Some(ResumeRefusal::Unknown)
            );
        }

        ended(&pipe).await;
        assert_eq!(
            registry.resume(&id, &owner(1, "a")).err(),
            Some(ResumeRefusal::Unknown)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_33rd_stream_of_a_device_evicts_its_longest_detached_one() {
        let registry = ResumeRegistry::default();
        let mut held = Vec::new();
        for _ in 0..MAX_RESUME_STREAMS_PER_DEVICE {
            let id = mint_resume_id();
            let stream = registry.open(&id, owner(1, "a")).expect("open");
            held.push((id, stream));
            advance(Duration::from_millis(1)).await;
        }

        assert!(registry.open(&mint_resume_id(), owner(1, "a")).is_ok());

        assert_eq!(
            registry.resume(&held[0].0, &owner(1, "a")).err(),
            Some(ResumeRefusal::Unknown)
        );
        assert!(registry.resume(&held[1].0, &owner(1, "a")).is_ok());
        assert_eq!(
            *held[0].1 .0.state().borrow(),
            ResumeState::Ended(EndReason::Aborted)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_new_stream_is_refused_while_every_candidate_is_attached() {
        let registry = ResumeRegistry::default();
        let mut held = Vec::new();
        for device in [1, 2] {
            for _ in 0..MAX_RESUME_STREAMS_PER_DEVICE {
                let (host, host_io) = registry
                    .open(&mint_resume_id(), owner(device, "a"))
                    .expect("open");
                let (client, client_io) = ResumePipe::new(ResumeConfig::client());
                let attachments = connect(&client, &host).await;
                held.push((attachments, host_io, client_io));
            }
        }

        // Device 1 is at its own limit; device 3 meets the process limit with nothing to evict.
        for device in [1, 3] {
            assert_eq!(
                registry.open(&mint_resume_id(), owner(device, "a")).err(),
                Some(ResumeRefusal::Limit)
            );
        }
    }

    struct CountingTransport {
        inner: DuplexStream,
        writes: Arc<AtomicUsize>,
        flushes: Arc<AtomicUsize>,
    }

    impl AsyncRead for CountingTransport {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_read(cx, buf)
        }
    }

    impl AsyncWrite for CountingTransport {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            self.writes.fetch_add(1, Ordering::Relaxed);
            Pin::new(&mut self.inner).poll_write(cx, buf)
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            self.flushes.fetch_add(1, Ordering::Relaxed);
            Pin::new(&mut self.inner).poll_flush(cx)
        }

        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    #[test]
    fn push_ring_slice_handles_wrapped_vecdeque_boundaries() {
        let mut ring = VecDeque::with_capacity(16);
        for b in 0u8..12 {
            ring.push_back(b);
        }
        // Drain front and push more so `as_slices()` has both front and back non-empty.
        ring.drain(..8);
        for b in 12u8..24 {
            ring.push_back(b);
        }
        let (front, back) = ring.as_slices();
        assert!(!front.is_empty() && !back.is_empty(), "ring must wrap");
        let full: Vec<u8> = ring.iter().copied().collect();

        for start in 0..=full.len() {
            for take in 0..=(full.len() - start) {
                let mut out = Vec::new();
                push_ring_slice(&mut out, &ring, start, take);
                assert_eq!(out, &full[start..start + take], "start={start} take={take}");
            }
        }
    }

    #[tokio::test]
    async fn write_frames_batches_bulk_data_and_flushes_interactive_immediately() {
        let config = ResumeConfig {
            ring_capacity: 2 * 1024 * 1024,
            unsent_limit: 1024 * 1024,
            detach_limit: Duration::from_secs(10),
            unacked_limit: None,
        };
        let (client, mut client_io) = ResumePipe::new(config);
        let (host, mut host_io) = ResumePipe::new(config);
        let (a, b) = tokio::io::duplex(1024 * 1024);
        let writes = Arc::new(AtomicUsize::new(0));
        let flushes = Arc::new(AtomicUsize::new(0));
        let counting_a = CountingTransport {
            inner: a,
            writes: Arc::clone(&writes),
            flushes: Arc::clone(&flushes),
        };
        let (near, far) = tokio::join!(client.attach(counting_a), host.attach(b));
        let near = tokio::spawn(near.expect("client attach").run());
        let far = tokio::spawn(far.expect("host attach").run());

        // Interactive single small write must flush immediately and arrive intact.
        client_io.write_all(b"ping-interactive").await.unwrap();
        let mut small = [0u8; 16];
        timeout(WAIT, host_io.read_exact(&mut small))
            .await
            .expect("interactive arrives promptly")
            .unwrap();
        assert_eq!(&small, b"ping-interactive");

        // Bulk 512 KiB write (= 32 x 16 KiB Data frames): batched flush uses far fewer than 32 flushes.
        let flushes_before = flushes.load(Ordering::Relaxed);
        let payload: Vec<u8> = (0..(512 * 1024)).map(|i| (i % 251) as u8).collect();
        let payload_copy = payload.clone();
        let writer_task = tokio::spawn(async move {
            client_io.write_all(&payload_copy).await.unwrap();
            client_io.shutdown().await.unwrap();
            client_io
        });
        let mut received = vec![0u8; payload.len()];
        timeout(WAIT, host_io.read_exact(&mut received))
            .await
            .expect("bulk read")
            .unwrap();
        assert_eq!(received, payload);
        let flushes_used = flushes.load(Ordering::Relaxed) - flushes_before;
        assert!(
            flushes_used <= 16,
            "expected batched flushes (<= 16 for 32 chunks), got {flushes_used}"
        );

        let _client_io = writer_task.await.unwrap();
        client.abort();
        let _ = timeout(WAIT, near).await;
        let _ = timeout(WAIT, far).await;
    }

    #[tokio::test]
    #[ignore = "10WH benchmark"]
    async fn bench_10wh_resume_pipe_batched_throughput() {
        let config = ResumeConfig {
            ring_capacity: 4 * 1024 * 1024,
            unsent_limit: 1024 * 1024,
            detach_limit: Duration::from_secs(30),
            unacked_limit: None,
        };
        let (client, mut client_io) = ResumePipe::new(config);
        let (host, mut host_io) = ResumePipe::new(config);
        let (a, b) = tokio::io::duplex(1024 * 1024);
        let writes = Arc::new(AtomicUsize::new(0));
        let flushes = Arc::new(AtomicUsize::new(0));
        let counting_a = CountingTransport {
            inner: a,
            writes: Arc::clone(&writes),
            flushes: Arc::clone(&flushes),
        };
        let (near, far) = tokio::join!(client.attach(counting_a), host.attach(b));
        let near = tokio::spawn(near.expect("client attach").run());
        let far = tokio::spawn(far.expect("host attach").run());

        let total_bytes = 16 * 1024 * 1024usize;
        let chunk = vec![0x5au8; 256 * 1024];
        let start = std::time::Instant::now();
        let writer_task = tokio::spawn(async move {
            let mut remaining = total_bytes;
            while remaining > 0 {
                let n = remaining.min(chunk.len());
                client_io.write_all(&chunk[..n]).await.unwrap();
                remaining -= n;
            }
            client_io.shutdown().await.unwrap();
            client_io
        });
        let mut sink = vec![0u8; 256 * 1024];
        let mut got = 0usize;
        while got < total_bytes {
            let n = host_io.read(&mut sink).await.unwrap();
            assert!(n > 0);
            got += n;
        }
        let elapsed = start.elapsed();
        println!(
            "10WH_BENCH resume_pipe_bulk bytes={} writes={} flushes={} elapsed_ms={:.3}",
            total_bytes,
            writes.load(Ordering::Relaxed),
            flushes.load(Ordering::Relaxed),
            elapsed.as_secs_f64() * 1000.0
        );
        let _client_io = writer_task.await.unwrap();
        client.abort();
        let _ = near.await;
        let _ = far.await;
    }
}
