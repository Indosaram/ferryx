//! Terminal scrollback on disk, so a pane's history outlives a daemon that died without warning.
//!
//! ## Layout
//!
//! `<dir>/<session id>/<index>.log`: one append-only log per session, cut into segments of
//! [`ScrollbackLimits::segment_bytes`]. A segment is `MAGIC` followed by the admission log's frames,
//! `len: u32 LE || crc32(payload): u32 LE || payload`, with the payload
//! `kind: u8 || sequence: u64 LE || body`. Every segment but a session's first starts with a
//! snapshot of the session (the recovery ring and the terminal state before it), so older segments
//! can be deleted without the rest losing its colours, modes and size. A segment is never written
//! again once a later one exists.
//!
//! ## Write path
//!
//! A publish only queues a reference to the chunk it already shares with its subscribers. One
//! writer thread frames what is queued and writes it with one `write` per session and batch. Past
//! [`ScrollbackLimits::queue_bytes`] of unwritten output the chunk is left out and the log records a
//! gap: a slow disk never slows a pane. Nothing is synced. The page cache outlives a killed daemon,
//! and what a power cut tears off is found by the checksums and reported as a gap.
//!
//! ## Retention
//!
//! - A session keeps [`ScrollbackLimits::session_bytes`]; its oldest segments go first.
//! - All logs together keep [`ScrollbackLimits::total_bytes`]. Logs no running session writes go
//!   first, the one written longest ago before the others, then the oldest segments of the running
//!   session that has been quiet the longest.
//! - A closed session's log is deleted at once. That of a session whose program ended is deleted
//!   after [`ScrollbackLimits::end_grace`]: a machine going down ends the programs before the
//!   daemon, and those panes come back.
//!
//! What retention deleted is reported by [`ScrollbackStore::load`] whenever the rest is less than
//! the history a session can hold; an evicted log leaves its empty directory behind to tell so.

use bytes::Bytes;
use parking_lot::Mutex;
use std::collections::{HashMap, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use crate::admission_store::{crc32, FRAME_HEADER_BYTES};
use crate::output_hub::SessionHubSnapshot;

const MAGIC: &[u8; 8] = b"FXSCROL\x01";
const SEGMENT_EXTENSION: &str = "log";
/// `kind` and `sequence`.
const PAYLOAD_HEADER_BYTES: usize = 9;
/// Framed output the writer collects before it writes.
const WRITE_BATCH_BYTES: usize = 1024 * 1024;
/// Batch buffer a quiet session keeps.
const IDLE_BUFFER_BYTES: usize = 32 * 1024;
/// How long a session's log rests after a failed write.
const WRITE_RETRY: Duration = Duration::from_secs(5);
/// How long a handover or shutdown waits for the queued output to be written.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the empty directory of an evicted log tells that something was there.
const EVICTED_MARK_TTL: Duration = Duration::from_secs(30 * 24 * 60 * 60);

const OUTPUT: u8 = 1;
const RESIZE: u8 = 2;
const GAP: u8 = 3;
const SNAPSHOT: u8 = 4;
const RESTART: u8 = 5;
/// A snapshot after output that the segments before it lack.
const SNAPSHOT_AFTER_LOSS: u8 = 6;

#[derive(Debug, Clone, Copy)]
pub struct ScrollbackLimits {
    pub session_bytes: u64,
    pub total_bytes: u64,
    pub segment_bytes: u64,
    pub queue_bytes: usize,
    pub end_grace: Duration,
}

impl Default for ScrollbackLimits {
    fn default() -> Self {
        Self {
            session_bytes: 64 * 1024 * 1024,
            total_bytes: 512 * 1024 * 1024,
            segment_bytes: 8 * 1024 * 1024,
            queue_bytes: 4 * 1024 * 1024,
            end_grace: Duration::from_secs(60),
        }
    }
}

/// Reads the session's state for the snapshot that opens a segment. Runs on the writer thread.
pub type SnapshotSource = Box<dyn Fn() -> Option<SessionHubSnapshot> + Send>;

/// What a session's log continues.
pub enum LogStart {
    /// A new session.
    Fresh,
    /// A session that already has output here: adopted from another daemon.
    Adopted,
    /// A new process in the pane of `lost`, whose log this one takes over. `sequence` is the last
    /// one the restored history used.
    Restored { lost: String, sequence: u64 },
}

/// One step of a stored history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HistoryRecord {
    Output(Bytes),
    Resize(u16, u16),
    /// The process before this point is gone and its terminal modes with it.
    Restart,
    /// Output is missing here.
    Gap,
}

#[derive(Debug, Default)]
pub struct StoredHistory {
    pub records: Vec<HistoryRecord>,
    /// Part of the history that a session can hold is missing.
    pub partial: bool,
}

enum Message {
    Track {
        id: Arc<str>,
        start: LogStart,
        snapshot: SnapshotSource,
    },
    Output {
        id: Arc<str>,
        sequence: u64,
        size: Option<(u16, u16)>,
        bytes: Bytes,
        after_loss: bool,
    },
    Gap {
        id: Arc<str>,
        sequence: u64,
    },
    End(String),
    Remove(String),
    Suspend {
        handover: bool,
        done: Sender<()>,
    },
    Resume,
    Settle(Sender<()>),
}

/// The end of a session's log that its hub publishes into.
pub struct SessionLog {
    id: Arc<str>,
    queue: Sender<Message>,
    queued: Arc<AtomicUsize>,
    queue_bytes: usize,
    lost: bool,
}

impl SessionLog {
    /// Queues one published chunk; `size` is the geometry it was drawn at. Never blocks.
    pub fn output(&mut self, sequence: u64, bytes: &Bytes, size: Option<(u16, u16)>) {
        let queued = self.queued.fetch_add(bytes.len(), Ordering::Relaxed);
        if queued + bytes.len() > self.queue_bytes {
            self.queued.fetch_sub(bytes.len(), Ordering::Relaxed);
            // Recorded now too: a crash before the next accepted chunk must not hide the loss.
            if !std::mem::replace(&mut self.lost, true) {
                tracing::warn!(session_id = %self.id, "scrollback log fell behind; output is missing from it");
                self.gap(sequence);
            }
            return;
        }
        let _ = self.queue.send(Message::Output {
            id: Arc::clone(&self.id),
            sequence,
            size,
            bytes: bytes.clone(),
            after_loss: std::mem::take(&mut self.lost),
        });
    }

    /// Records that output is missing at `sequence`.
    pub fn gap(&self, sequence: u64) {
        let _ = self.queue.send(Message::Gap {
            id: Arc::clone(&self.id),
            sequence,
        });
    }
}

pub struct ScrollbackStore {
    dir: PathBuf,
    limits: ScrollbackLimits,
    queue: Sender<Message>,
    queued: Arc<AtomicUsize>,
    /// Serializes suspend and resume, which arrive from different handover steps.
    suspended: Mutex<bool>,
}

impl ScrollbackStore {
    /// Opens the logs in `dir` and starts their writer. Blocking; only for the daemon that owns the
    /// data directory.
    pub fn open(dir: &Path, limits: ScrollbackLimits) -> std::io::Result<Arc<Self>> {
        create_private_dir(dir)?;
        let mut writer = Writer {
            dir: dir.to_path_buf(),
            limits,
            sessions: scan(dir)?,
            total: 0,
            dirty: Vec::new(),
            ending: VecDeque::new(),
            suspended: false,
            queued: Arc::new(AtomicUsize::new(0)),
        };
        writer.total = writer.sessions.values().map(LogFiles::bytes).sum();
        writer.enforce_total();
        let queued = Arc::clone(&writer.queued);
        let (queue, messages) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("ferryx-scrollback".into())
            .spawn(move || writer.run(messages))?;
        Ok(Arc::new(Self {
            dir: dir.to_path_buf(),
            limits,
            queue,
            queued,
            suspended: Mutex::new(false),
        }))
    }

    /// Starts writing `id`'s log. `None` for an id that cannot name a directory.
    pub fn track(&self, id: &str, start: LogStart, snapshot: SnapshotSource) -> Option<SessionLog> {
        if !names_a_directory(id) {
            tracing::warn!(session_id = %id, "scrollback of this session is not kept on disk");
            return None;
        }
        let id: Arc<str> = Arc::from(id);
        self.queue
            .send(Message::Track {
                id: Arc::clone(&id),
                start,
                snapshot,
            })
            .ok()?;
        Some(SessionLog {
            id,
            queue: self.queue.clone(),
            queued: Arc::clone(&self.queued),
            queue_bytes: self.limits.queue_bytes,
            lost: false,
        })
    }

    /// The program of `id` ended by itself: its log is deleted after the grace period.
    pub fn end(&self, id: &str) {
        let _ = self.queue.send(Message::End(id.to_owned()));
    }

    /// Deletes the log of `id`.
    pub fn remove(&self, id: &str) {
        let _ = self.queue.send(Message::Remove(id.to_owned()));
    }

    /// Writes what is queued and touches no file again until [`Self::resume`]: another daemon is
    /// about to own them, or this one is exiting. With `handover` each log is marked as going on
    /// elsewhere, so what this daemon still reads is not silently missing if nobody continues it.
    /// Blocking; the caller holds no hub lock.
    pub fn suspend(&self, handover: bool) {
        let mut suspended = self.suspended.lock();
        if std::mem::replace(&mut *suspended, true) {
            return;
        }
        let (done, settled) = std::sync::mpsc::channel();
        let _ = self.queue.send(Message::Suspend { handover, done });
        if settled.recv_timeout(SETTLE_TIMEOUT).is_err() {
            tracing::warn!("the scrollback log did not settle in time");
        }
    }

    pub fn resume(&self) {
        let mut suspended = self.suspended.lock();
        if std::mem::replace(&mut *suspended, false) {
            let _ = self.queue.send(Message::Resume);
        }
    }

    /// Waits until everything queued before is written. Blocking; the caller holds no hub lock.
    pub fn settle(&self) {
        let (done, settled) = std::sync::mpsc::channel();
        let _ = self.queue.send(Message::Settle(done));
        if settled.recv_timeout(SETTLE_TIMEOUT).is_err() {
            tracing::warn!("the scrollback log did not settle in time");
        }
    }

    /// The newest `max_bytes` or more of `id`'s output, or `None` when no log of it was ever kept.
    /// Blocking.
    pub fn load(&self, id: &str, max_bytes: usize) -> Option<StoredHistory> {
        if !names_a_directory(id) {
            return None;
        }
        self.settle();
        load(&self.dir.join(id), max_bytes)
    }
}

/// One process owns the logs of a directory: the daemon that first claimed it. Test fixtures run
/// several daemons over one state directory in a single process; without the claim a second
/// owner's `open` would scan and write the first one's logs, and panes would read a log the
/// other daemon's writer sees as its own.
static CLAIMED_DIRS: std::sync::LazyLock<parking_lot::Mutex<std::collections::HashSet<PathBuf>>> =
    std::sync::LazyLock::new(Default::default);

/// Takes ownership of `dir`'s logs for this process. `false` when another open store owns them.
pub fn claim_dir(dir: &Path) -> bool {
    CLAIMED_DIRS.lock().insert(dir.to_path_buf())
}

/// Hands `dir`'s logs back; the next claim opens them where this store left them. Never called
/// while the owning store is still open: its writer thread would keep touching the files.
pub fn release_dir(dir: &Path) {
    CLAIMED_DIRS.lock().remove(dir);
}

/// A plain file name on every platform; session ids are UUIDs.
fn names_a_directory(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

fn segment_path(dir: &Path, index: u64) -> PathBuf {
    dir.join(format!("{index:08}.{SEGMENT_EXTENSION}"))
}

/// The segment indexes in `dir`, oldest first.
fn segment_indexes(dir: &Path) -> std::io::Result<Vec<u64>> {
    let mut indexes = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path
            .extension()
            .is_some_and(|extension| extension == SEGMENT_EXTENSION)
        {
            indexes.extend(
                path.file_stem()
                    .and_then(|stem| stem.to_str())
                    .and_then(|stem| stem.parse::<u64>().ok()),
            );
        }
    }
    indexes.sort_unstable();
    Ok(indexes)
}

/// The logs earlier daemons left. One unreadable directory does not hide the others.
fn scan(dir: &Path) -> std::io::Result<HashMap<Arc<str>, LogFiles>> {
    let mut sessions = HashMap::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(id) = name.to_str().filter(|name| names_a_directory(name)) else {
            continue;
        };
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let path = entry.path();
        let indexes = match segment_indexes(&path) {
            Ok(indexes) => indexes,
            Err(error) => {
                tracing::warn!(session_id = %id, %error, "could not read a scrollback log");
                continue;
            }
        };
        let mut files = LogFiles::new();
        files.last_write = SystemTime::UNIX_EPOCH;
        for index in indexes {
            let Ok(metadata) = std::fs::metadata(segment_path(&path, index)) else {
                continue;
            };
            files.segments.push_back(Segment {
                index,
                bytes: metadata.len(),
            });
            if let Ok(modified) = metadata.modified() {
                files.last_write = files.last_write.max(modified);
            }
        }
        if files.segments.is_empty() {
            let expired = entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age > EVICTED_MARK_TTL);
            if expired {
                let _ = std::fs::remove_dir(&path);
                continue;
            }
        }
        sessions.insert(Arc::from(id), files);
    }
    Ok(sessions)
}

struct Segment {
    index: u64,
    bytes: u64,
}

/// One session's files, and the state of writing them while the session runs here.
struct LogFiles {
    segments: VecDeque<Segment>,
    last_write: SystemTime,
    live: Option<Live>,
    /// When the log of an ended program is deleted.
    delete_at: Option<Instant>,
}

impl LogFiles {
    fn new() -> Self {
        Self {
            segments: VecDeque::new(),
            last_write: SystemTime::now(),
            live: None,
            delete_at: None,
        }
    }

    fn bytes(&self) -> u64 {
        self.segments.iter().map(|segment| segment.bytes).sum()
    }
}

struct Live {
    snapshot: SnapshotSource,
    head: Head,
    /// The current segment; `None` until the next write opens one.
    file: Option<std::fs::File>,
    /// Frames not written yet.
    buffer: Vec<u8>,
    size: Option<(u16, u16)>,
    last_sequence: u64,
    lost: bool,
    retry_at: Option<Instant>,
}

/// What the next segment starts with.
enum Head {
    Nothing,
    Snapshot,
    Restart { sequence: u64 },
}

struct Writer {
    dir: PathBuf,
    limits: ScrollbackLimits,
    sessions: HashMap<Arc<str>, LogFiles>,
    total: u64,
    dirty: Vec<Arc<str>>,
    ending: VecDeque<(Instant, String)>,
    suspended: bool,
    queued: Arc<AtomicUsize>,
}

impl Writer {
    fn run(mut self, messages: Receiver<Message>) {
        loop {
            let mut next = match self.ending.front() {
                None => match messages.recv() {
                    Ok(message) => Some(message),
                    Err(_) => return,
                },
                Some((at, _)) => {
                    match messages.recv_timeout(at.saturating_duration_since(Instant::now())) {
                        Ok(message) => Some(message),
                        Err(RecvTimeoutError::Timeout) => None,
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                }
            };
            let mut framed = 0;
            while let Some(message) = next {
                framed += self.handle(message);
                if framed >= WRITE_BATCH_BYTES {
                    break;
                }
                next = messages.try_recv().ok();
            }
            self.write_all();
            self.delete_ended();
        }
    }

    /// Applies one message; returns the output bytes it added to a buffer.
    fn handle(&mut self, message: Message) -> usize {
        match message {
            Message::Output {
                id,
                sequence,
                size,
                bytes,
                after_loss,
            } => {
                self.queued.fetch_sub(bytes.len(), Ordering::Relaxed);
                self.append(&id, sequence, size, &bytes, after_loss);
                return bytes.len();
            }
            Message::Gap { id, sequence } => {
                let suspended = self.suspended;
                if let Some(live) = self.live(&id) {
                    // Without a segment the loss is written with the next output.
                    if suspended || live.file.is_none() {
                        live.lost = true;
                    } else {
                        push_frame(&mut live.buffer, GAP, sequence, &[]);
                        self.dirty.push(id);
                    }
                }
            }
            Message::Track {
                id,
                start,
                snapshot,
            } => self.track(id, start, snapshot),
            Message::End(id) => {
                self.write_out(&id);
                let delete_at = Instant::now() + self.limits.end_grace;
                if let Some(files) = self.sessions.get_mut(id.as_str()) {
                    if files.live.take().is_some() {
                        files.delete_at = Some(delete_at);
                        self.ending.push_back((delete_at, id));
                    }
                }
            }
            Message::Remove(id) => self.remove(&id),
            Message::Suspend { handover, done } => {
                self.suspend(handover);
                let _ = done.send(());
            }
            Message::Resume => self.suspended = false,
            Message::Settle(done) => {
                self.write_all();
                self.delete_ended();
                let _ = done.send(());
            }
        }
        0
    }

    fn live(&mut self, id: &str) -> Option<&mut Live> {
        self.sessions.get_mut(id)?.live.as_mut()
    }

    fn track(&mut self, id: Arc<str>, start: LogStart, snapshot: SnapshotSource) {
        let head = match start {
            LogStart::Fresh => {
                self.remove(&id);
                Head::Nothing
            }
            LogStart::Adopted => Head::Snapshot,
            LogStart::Restored { lost, sequence } => {
                if lost.as_str() != &*id && !self.suspended {
                    self.remove(&id);
                    if let Err(error) = self.take_over(&lost, &id) {
                        tracing::warn!(session_id = %id, %lost, %error, "could not carry a lost pane's whole scrollback log over");
                    }
                }
                Head::Restart { sequence }
            }
        };
        let adopted = matches!(head, Head::Snapshot);
        let files = self
            .sessions
            .entry(Arc::clone(&id))
            .or_insert_with(LogFiles::new);
        files.delete_at = None;
        files.last_write = SystemTime::now();
        files.live = Some(Live {
            snapshot,
            head,
            file: None,
            buffer: Vec::new(),
            size: None,
            last_sequence: 0,
            lost: adopted,
            retry_at: None,
        });
        // What the other daemon showed is only in this process until it is written.
        if adopted && !self.suspended && self.open_segment(&id) {
            self.dirty.push(id);
        }
    }

    /// Gives `id` the segments of `lost`. They are linked, not moved: a restore that fails later
    /// leaves the lost pane's log as it was.
    fn take_over(&mut self, lost: &str, id: &Arc<str>) -> std::io::Result<()> {
        let Some(from) = self.sessions.get(lost) else {
            return Ok(());
        };
        let (from_dir, to_dir) = (self.dir.join(lost), self.dir.join(&**id));
        create_private_dir(&to_dir)?;
        let mut files = LogFiles::new();
        // Newest first, so that a failure costs the oldest part.
        let linked = from.segments.iter().rev().try_for_each(|segment| {
            let (from, to) = (
                segment_path(&from_dir, segment.index),
                segment_path(&to_dir, segment.index),
            );
            // Not every file system has hard links.
            std::fs::hard_link(&from, &to).or_else(|_| std::fs::copy(&from, &to).map(|_| ()))?;
            files.segments.push_front(Segment {
                index: segment.index,
                bytes: segment.bytes,
            });
            Ok(())
        });
        self.total += files.bytes();
        self.sessions.insert(Arc::clone(id), files);
        linked
    }

    fn append(
        &mut self,
        id: &Arc<str>,
        sequence: u64,
        size: Option<(u16, u16)>,
        bytes: &[u8],
        after_loss: bool,
    ) {
        let (suspended, segment_bytes) = (self.suspended, self.limits.segment_bytes);
        let Some(files) = self.sessions.get_mut(id) else {
            return;
        };
        let written = files.segments.back().map_or(0, |segment| segment.bytes);
        let Some(live) = files.live.as_mut() else {
            return;
        };
        if suspended {
            live.lost = true;
            return;
        }
        if live.file.is_none() || written + live.buffer.len() as u64 >= segment_bytes {
            self.write_out(id);
            self.open_segment(id);
        }
        let Some(live) = self.live(id) else {
            return;
        };
        // Rotation can fail with the current segment intact; it then goes on past its size.
        if live.file.is_none() {
            live.lost = true;
            return;
        }
        if std::mem::take(&mut live.lost) || after_loss {
            push_frame(&mut live.buffer, GAP, sequence.saturating_sub(1), &[]);
        }
        if let Some((cols, rows)) = size.filter(|_| live.size != size) {
            let mut body = [0u8; 4];
            body[..2].copy_from_slice(&cols.to_le_bytes());
            body[2..].copy_from_slice(&rows.to_le_bytes());
            push_frame(&mut live.buffer, RESIZE, sequence, &body);
            live.size = size;
        }
        push_frame(&mut live.buffer, OUTPUT, sequence, bytes);
        live.last_sequence = sequence;
        self.dirty.push(Arc::clone(id));
    }

    /// Opens the next segment of `id` with its head in the buffer, which the caller emptied. On
    /// failure the current segment stays open.
    fn open_segment(&mut self, id: &str) -> bool {
        let dir = self.dir.join(id);
        let Some(files) = self.sessions.get_mut(id) else {
            return false;
        };
        let Some(live) = files.live.as_mut() else {
            return false;
        };
        if live.retry_at.is_some_and(|at| Instant::now() < at) {
            return false;
        }
        // A directory that is there but empty lost its older segments to retention.
        let mut index = match files.segments.back() {
            Some(segment) => segment.index + 1,
            None => u64::from(dir.is_dir()),
        };
        let mut head = MAGIC.to_vec();
        let mut from_snapshot = false;
        match live.head {
            Head::Nothing => {}
            Head::Restart { sequence } => {
                push_frame(&mut head, RESTART, sequence, &[]);
                live.last_sequence = sequence;
            }
            Head::Snapshot => {
                let Some(snapshot) = (live.snapshot)() else {
                    return false;
                };
                if index == 0 && misses_output(&snapshot, 0, ring_start(&snapshot)) {
                    index = 1;
                }
                let sequence = snapshot.next_sequence.saturating_sub(1);
                match serde_json::to_vec(&snapshot) {
                    Ok(body) => {
                        let kind = if live.lost {
                            SNAPSHOT_AFTER_LOSS
                        } else {
                            SNAPSHOT
                        };
                        push_frame(&mut head, kind, sequence, &body);
                    }
                    Err(error) => {
                        tracing::warn!(session_id = %id, %error, "could not encode a scrollback snapshot");
                        return false;
                    }
                }
                live.last_sequence = sequence;
                from_snapshot = true;
            }
        }
        let opened = create_private_dir(&dir).and_then(|()| {
            let mut options = std::fs::OpenOptions::new();
            options.create_new(true).append(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            options.open(segment_path(&dir, index))
        });
        match opened {
            Ok(file) => {
                live.file = Some(file);
                live.buffer = head;
                live.size = None;
                live.head = Head::Snapshot;
                live.retry_at = None;
                // The hub is ahead of the queue: the snapshot covers whatever was left out so far.
                live.lost &= !from_snapshot;
                files.segments.push_back(Segment { index, bytes: 0 });
                true
            }
            Err(error) => {
                tracing::warn!(session_id = %id, %error, "could not open a scrollback log");
                live.retry_at = Some(Instant::now() + WRITE_RETRY);
                false
            }
        }
    }

    /// Writes `id`'s buffered frames. A failed write ends the segment: whatever it left there is a
    /// torn tail, and the next segment's snapshot covers what it can of the loss.
    fn write_out(&mut self, id: &str) {
        let dir = self.dir.join(id);
        let Some(files) = self.sessions.get_mut(id) else {
            return;
        };
        let Some(live) = files.live.as_mut().filter(|live| !live.buffer.is_empty()) else {
            return;
        };
        let (Some(file), Some(segment)) = (live.file.as_mut(), files.segments.back_mut()) else {
            return;
        };
        let before = segment.bytes;
        match file.write_all(&live.buffer) {
            Ok(()) => segment.bytes += live.buffer.len() as u64,
            Err(error) => {
                tracing::warn!(session_id = %id, %error, "could not write a scrollback log");
                segment.bytes = std::fs::metadata(segment_path(&dir, segment.index))
                    .map_or(before, |metadata| metadata.len());
                live.file = None;
                live.lost = true;
                live.retry_at = Some(Instant::now() + WRITE_RETRY);
            }
        }
        live.buffer.clear();
        live.buffer.shrink_to(IDLE_BUFFER_BYTES);
        self.total = self.total + segment.bytes - before;
        files.last_write = SystemTime::now();
    }

    fn write_all(&mut self) {
        for id in std::mem::take(&mut self.dirty) {
            self.write_out(&id);
            while self.sessions.get(&id).is_some_and(|files| {
                files.segments.len() > 1 && files.bytes() > self.limits.session_bytes
            }) {
                self.delete_oldest_segment(&id);
            }
        }
        self.enforce_total();
    }

    fn enforce_total(&mut self) {
        while self.total > self.limits.total_bytes && !self.suspended {
            let before = self.total;
            let Some((id, running)) = self.eviction_victim() else {
                return;
            };
            tracing::info!(session_id = %id, running, total_bytes = before, "scrollback logs are over their limit; deleting the oldest");
            if running {
                if self.sessions[&id].segments.len() == 1 {
                    self.write_out(&id);
                    if !self.open_segment(&id) {
                        return;
                    }
                    self.write_out(&id);
                }
                self.delete_oldest_segment(&id);
            } else {
                while self.delete_oldest_segment(&id) {}
            }
            // A snapshot can be as large as what it replaced.
            if self.total >= before {
                return;
            }
        }
    }

    /// The log to shorten next, and whether its session runs.
    fn eviction_victim(&self) -> Option<(Arc<str>, bool)> {
        let oldest = |running: bool| {
            self.sessions
                .iter()
                .filter(|(_, files)| files.live.is_some() == running)
                .filter(|(_, files)| {
                    // A running session's only segment has to be worth replacing by a snapshot.
                    let least = if running {
                        self.limits.segment_bytes / 4
                    } else {
                        0
                    };
                    files.segments.len() > 1
                        || files
                            .segments
                            .front()
                            .is_some_and(|segment| segment.bytes >= least)
                })
                .min_by_key(|(_, files)| files.last_write)
                .map(|(id, _)| (Arc::clone(id), running))
        };
        oldest(false).or_else(|| oldest(true))
    }

    fn delete_oldest_segment(&mut self, id: &str) -> bool {
        let Some(segment) = self
            .sessions
            .get_mut(id)
            .and_then(|files| files.segments.pop_front())
        else {
            return false;
        };
        self.total -= segment.bytes;
        let path = segment_path(&self.dir.join(id), segment.index);
        if let Err(error) = std::fs::remove_file(&path) {
            if error.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(session_id = %id, %error, "could not delete an old scrollback log");
            }
        }
        true
    }

    fn remove(&mut self, id: &str) {
        let Some(files) = self.sessions.remove(id) else {
            return;
        };
        self.total -= files.bytes();
        // Closes the current segment, which Windows cannot delete while it is open.
        drop(files);
        // While suspended the files belong to the daemon that took over.
        if self.suspended {
            return;
        }
        if let Err(error) = std::fs::remove_dir_all(self.dir.join(id)) {
            if error.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(session_id = %id, %error, "could not delete a scrollback log");
            }
        }
    }

    fn delete_ended(&mut self) {
        let now = Instant::now();
        while let Some((at, id)) = self.ending.pop_front_if(|(at, _)| *at <= now) {
            // A session that came back under this id, or ended again, is not due.
            if self
                .sessions
                .get(id.as_str())
                .is_some_and(|files| files.delete_at == Some(at))
            {
                self.remove(&id);
            }
        }
    }

    fn suspend(&mut self, handover: bool) {
        let ids: Vec<Arc<str>> = self.sessions.keys().cloned().collect();
        for id in ids {
            if let Some(live) = self.live(&id).filter(|live| live.file.is_some()) {
                if handover {
                    let sequence = live.last_sequence + 1;
                    push_frame(&mut live.buffer, GAP, sequence, &[]);
                }
                self.write_out(&id);
            }
            // Resuming starts a new segment, whose snapshot covers what was read meanwhile.
            if let Some(live) = self.live(&id) {
                live.file = None;
                live.lost |= handover;
            }
        }
        self.dirty.clear();
        self.suspended = true;
    }
}

fn push_frame(out: &mut Vec<u8>, kind: u8, sequence: u64, body: &[u8]) {
    let start = out.len();
    out.extend_from_slice(&((PAYLOAD_HEADER_BYTES + body.len()) as u32).to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.push(kind);
    out.extend_from_slice(&sequence.to_le_bytes());
    out.extend_from_slice(body);
    let crc = crc32(&out[start + FRAME_HEADER_BYTES..]);
    out[start + 4..start + FRAME_HEADER_BYTES].copy_from_slice(&crc.to_le_bytes());
}

fn ring_start(snapshot: &SessionHubSnapshot) -> u64 {
    snapshot
        .chunks
        .first()
        .map_or(snapshot.next_sequence, |chunk| chunk.sequence)
}

/// Whether there was output between `last` and `first`, where the next known output starts. Resizes
/// take sequences of the same counter, so a number without output is not a loss by itself.
fn misses_output(snapshot: &SessionHubSnapshot, last: u64, first: u64) -> bool {
    let between = first.saturating_sub(last + 1);
    let resizes = snapshot
        .resize_ledger
        .iter()
        .filter(|point| point.sequence > last && point.sequence < first)
        .count() as u64;
    resizes < between
}

#[derive(Default)]
struct DecodedSegment {
    snapshot: Option<SessionHubSnapshot>,
    after_loss: bool,
    restart: Option<u64>,
    frames: Vec<(u64, HistoryRecord)>,
    first_output: Option<u64>,
    output_bytes: usize,
    torn: bool,
}

/// Reads the whole frames of a segment. Frames after damage are unreachable.
fn decode_segment(bytes: Bytes) -> DecodedSegment {
    let mut segment = DecodedSegment::default();
    if !bytes.starts_with(MAGIC) {
        segment.torn = true;
        return segment;
    }
    let mut offset = MAGIC.len();
    while offset < bytes.len() {
        let Some((frame, next)) = next_frame(&bytes, offset) else {
            segment.torn = true;
            break;
        };
        offset = next;
        let mut sequence = [0u8; 8];
        sequence.copy_from_slice(&frame[1..PAYLOAD_HEADER_BYTES]);
        let sequence = u64::from_le_bytes(sequence);
        let body = frame.slice(PAYLOAD_HEADER_BYTES..);
        match frame[0] {
            OUTPUT => {
                segment.output_bytes += body.len();
                segment.first_output.get_or_insert(sequence);
                segment.frames.push((sequence, HistoryRecord::Output(body)));
            }
            RESIZE if body.len() == 4 => segment.frames.push((
                sequence,
                HistoryRecord::Resize(
                    u16::from_le_bytes([body[0], body[1]]),
                    u16::from_le_bytes([body[2], body[3]]),
                ),
            )),
            GAP => segment.frames.push((sequence, HistoryRecord::Gap)),
            kind @ (SNAPSHOT | SNAPSHOT_AFTER_LOSS) => match serde_json::from_slice(&body) {
                Ok(snapshot) => {
                    segment.snapshot = Some(snapshot);
                    segment.after_loss = kind == SNAPSHOT_AFTER_LOSS;
                }
                Err(error) => tracing::warn!(%error, "unreadable scrollback snapshot"),
            },
            RESTART => segment.restart = Some(sequence),
            kind => tracing::warn!(kind, "unknown scrollback frame"),
        }
    }
    segment
}

/// The payload of the frame at `offset` and where the next one starts, when it is whole.
fn next_frame(bytes: &Bytes, offset: usize) -> Option<(Bytes, usize)> {
    let header = bytes.get(offset..offset + FRAME_HEADER_BYTES)?;
    let length = u32::from_le_bytes([header[0], header[1], header[2], header[3]]) as usize;
    let expected = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
    let start = offset + FRAME_HEADER_BYTES;
    let end = start.checked_add(length)?;
    if length < PAYLOAD_HEADER_BYTES || crc32(bytes.get(start..end)?) != expected {
        return None;
    }
    Some((bytes.slice(start..end), end))
}

fn load(dir: &Path, max_bytes: usize) -> Option<StoredHistory> {
    let indexes = match segment_indexes(dir) {
        Ok(indexes) => indexes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            tracing::warn!(%error, "could not read a scrollback log");
            Vec::new()
        }
    };
    let mut segments = VecDeque::new();
    let mut output_bytes = 0;
    for index in indexes.into_iter().rev() {
        if output_bytes >= max_bytes {
            break;
        }
        let segment = match std::fs::read(segment_path(dir, index)) {
            Ok(bytes) => decode_segment(Bytes::from(bytes)),
            Err(error) => {
                tracing::warn!(%error, "could not read a scrollback log segment");
                DecodedSegment {
                    torn: true,
                    ..DecodedSegment::default()
                }
            }
        };
        output_bytes += segment.output_bytes;
        segments.push_front((index, segment));
    }
    let starts_late = segments.front().is_none_or(|(index, _)| *index > 0);
    Some(assemble(segments, starts_late && output_bytes < max_bytes))
}

/// Joins segments into one history, leaving out what a snapshot repeats.
fn assemble(segments: VecDeque<(u64, DecodedSegment)>, misses_start: bool) -> StoredHistory {
    let mut history = StoredHistory::default();
    let mut last = 0;
    let mut previous = None;
    if misses_start {
        history.push_gap();
    }
    for (index, segment) in segments {
        let follows = previous.is_none_or(|previous| previous + 1 == index);
        if let Some(sequence) = segment.restart {
            if !follows {
                history.push_gap();
            }
            history.records.push(HistoryRecord::Restart);
            last = sequence;
        } else if let Some(snapshot) = segment.snapshot {
            if previous.is_none() {
                if let Some(state) = &snapshot.retained_state {
                    history
                        .records
                        .push(HistoryRecord::Output(state.encode().into()));
                }
                last = history.push_snapshot(snapshot, 0, segment.first_output);
            } else if segment.after_loss || !follows {
                let ring_start = ring_start(&snapshot);
                let next = segment
                    .first_output
                    .map_or(ring_start, |first| first.min(ring_start));
                if misses_output(&snapshot, last, next) {
                    history.push_gap();
                } else if history.records.last() == Some(&HistoryRecord::Gap) {
                    // What was missing at the end of the previous segment is in this snapshot.
                    history.records.pop();
                }
                last = history.push_snapshot(snapshot, last, segment.first_output);
            }
            // Otherwise this segment's frames continue the last one.
        } else if previous.is_some() {
            history.push_gap();
        }
        for (sequence, record) in segment.frames {
            match record {
                HistoryRecord::Gap if sequence > last => history.push_gap(),
                HistoryRecord::Output(_) if sequence > last => {
                    history.records.push(record);
                    last = sequence;
                }
                HistoryRecord::Resize(..) => history.records.push(record),
                _ => {}
            }
        }
        if segment.torn {
            history.push_gap();
        }
        previous = Some(index);
    }
    history.partial |= history.records.contains(&HistoryRecord::Gap);
    history
}

impl StoredHistory {
    fn push_gap(&mut self) {
        if self.records.last() != Some(&HistoryRecord::Gap) {
            self.records.push(HistoryRecord::Gap);
        }
    }

    /// Adds the snapshot's output after `last` at the sizes it was drawn at, up to where the
    /// segment's own frames start: output still queued when the snapshot was taken is in both.
    /// Returns the last sequence covered.
    fn push_snapshot(
        &mut self,
        snapshot: SessionHubSnapshot,
        last: u64,
        frames_start: Option<u64>,
    ) -> u64 {
        let mut points = snapshot.resize_ledger.iter().peekable();
        let mut size = snapshot.initial_size;
        let mut shown = None;
        for chunk in snapshot.chunks {
            while let Some(point) = points.next_if(|point| point.sequence <= chunk.sequence) {
                size = Some((point.cols, point.rows));
            }
            if chunk.sequence <= last || frames_start.is_some_and(|start| chunk.sequence >= start) {
                continue;
            }
            if shown.is_none() {
                // The snapshot already carries an earlier loss in what it adds.
                self.partial |= snapshot.history_incomplete;
            }
            if let Some((cols, rows)) = size.filter(|_| shown != size) {
                self.records.push(HistoryRecord::Resize(cols, rows));
                shown = size;
            }
            self.records.push(HistoryRecord::Output(chunk.bytes));
        }
        last.max(
            frames_start
                .unwrap_or(snapshot.next_sequence)
                .saturating_sub(1),
        )
    }
}

#[cfg(test)]
#[path = "scrollback_store_tests.rs"]
mod tests;
