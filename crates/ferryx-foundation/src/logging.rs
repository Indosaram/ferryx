//! Headless daemon log: private, bounded, and independent of stderr pipes.
//!
//! The daemon's stderr is not durable anywhere: the desktop spawns it with a pipe it never
//! drains, and a handover successor inherits that dead pipe while its stdout, which the spawner
//! points at `handover-successor.log`, receives nothing. This file is therefore the only surface
//! that can carry a daemon death, a refused transfer, or an unexpected second handover, so it
//! admits every record at INFO or below -- not only agent-state diagnostics. Handover lifecycle
//! records ([`HANDOVER_TARGET`]) are also copied into `handover-successor.log`.
use std::io::{self, Seek, Write};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc,
};
use tokio::sync::mpsc;

const MAX_BYTES: u64 = 1024 * 1024;
/// `daemon.log.1` ..= `daemon.log.{N}`; with the live file, disk use stays near `(N + 1) * MAX_BYTES`.
const ROTATED_GENERATIONS: usize = 3;
const MAX_RECORD: usize = 8192;

enum Message {
    Record(Vec<u8>),
    Stop,
}

#[derive(Clone)]
struct Writer {
    tx: mpsc::Sender<Message>,
    dropped: Arc<AtomicUsize>,
}

impl Write for Writer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_RECORD || self.tx.try_send(Message::Record(bytes.to_vec())).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub struct DaemonLogging {
    daemon: Sink,
    handover: Sink,
}

/// Target of the handover lifecycle records: a successor's start, the sessions it received and
/// adopted, its commit or abort, the moment it serves, and the error it exits with. They go to
/// `daemon.log` like every other record and are also copied into [`HANDOVER_LOG_FILE`].
pub const HANDOVER_TARGET: &str = "ferryx::handover";

/// The successor's own handover record, in the runtime dir. The predecessor also points the
/// successor's stdout at it, but the successor prints nothing there (its readiness line is
/// suppressed and every record goes to `daemon.log`), which is why the file stayed empty after the
/// 2026-12-14 1213.90 -> 1213.91 handover. The successor now writes its [`HANDOVER_TARGET`]
/// records here itself, whichever way it was started.
pub const HANDOVER_LOG_FILE: &str = "handover-successor.log";

/// Set once this process starts as a handover successor, so the error it may exit with is
/// recorded as a handover record too.
static HANDOVER_SUCCESSOR: AtomicBool = AtomicBool::new(false);

pub fn mark_handover_successor() {
    HANDOVER_SUCCESSOR.store(true, Ordering::Relaxed);
}

pub fn is_handover_successor() -> bool {
    HANDOVER_SUCCESSOR.load(Ordering::Relaxed)
}

/// The pid of the daemon this process succeeds (0: none known), read from the legacy socket the
/// predecessor named for the handover. It is the positive evidence a successor needs before it
/// takes over anything the predecessor still listens on, such as the hub control socket.
static HANDOVER_PREDECESSOR: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

pub fn set_handover_predecessor(pid: u32) {
    HANDOVER_PREDECESSOR.store(pid, Ordering::Relaxed);
}

/// The pid of this successor's own predecessor, when the handover named one.
pub fn handover_predecessor() -> Option<u32> {
    match HANDOVER_PREDECESSOR.load(Ordering::Relaxed) {
        0 => None,
        pid => Some(pid),
    }
}

/// One file fed by its own worker task, so no record is written on the thread that logged it.
struct Sink {
    tx: mpsc::Sender<Message>,
    task: tokio::task::JoinHandle<()>,
}

impl Sink {
    /// Starts the worker. `opened` is the file when it is already open; otherwise `open` is tried
    /// again for each record until it succeeds. With `report`, a failed write is reported on
    /// stderr once per run of failures.
    fn start(
        opened: Option<(std::fs::File, std::path::PathBuf)>,
        open: fn() -> io::Result<(std::fs::File, std::path::PathBuf)>,
        report: bool,
    ) -> (Self, Writer) {
        let (tx, mut rx) = mpsc::channel(256);
        let dropped = Arc::new(AtomicUsize::new(0));
        let writer = Writer {
            tx: tx.clone(),
            dropped: dropped.clone(),
        };
        let task = crate::task::spawn(async move {
            let mut target = opened;
            // A failed write (a full disk) drops its record and is reported once; the next
            // record tries again, so the log resumes once space is back instead of ending.
            let mut reported = false;
            while let Some(message) = rx.recv().await {
                let (mut bytes, stop) = match message {
                    Message::Record(bytes) => (bytes, false),
                    Message::Stop => (Vec::new(), true),
                };
                let lost = dropped.swap(0, Ordering::Relaxed);
                if lost != 0 {
                    bytes.extend_from_slice(
                        format!("daemon_log_dropped_records={lost}\n").as_bytes(),
                    );
                }
                if !bytes.is_empty() {
                    let written = crate::blocking::run_blocking(move || {
                        let mut target = target;
                        let result = append_to(&mut target, open, &bytes);
                        Ok((target, result))
                    })
                    .await;
                    let result;
                    (target, result) = match written {
                        Ok(state) => state,
                        Err(error) => {
                            if report {
                                report_failure(&anyhow::anyhow!("{error:?}"));
                            }
                            return;
                        }
                    };
                    if let Err(error) = result {
                        dropped.fetch_add(lost + usize::from(!stop), Ordering::Relaxed);
                        if report && !reported {
                            reported = true;
                            report_failure(&anyhow::anyhow!("daemon log write: {error}"));
                        }
                    } else {
                        reported = false;
                    }
                }
                if stop {
                    break;
                }
            }
        });
        (Self { tx, task }, writer)
    }

    async fn finish(self) -> anyhow::Result<()> {
        // Stop follows all already-queued records; await the actual disk writes, not a delay.
        // A closed receiver means the worker already reported a write failure.
        let _closed_or_sent = self.tx.send(Message::Stop).await;
        self.task.await?;
        Ok(())
    }
}

/// Appends `bytes` to `target`, opening it with `open` first when it is not open yet.
fn append_to(
    target: &mut Option<(std::fs::File, std::path::PathBuf)>,
    open: fn() -> io::Result<(std::fs::File, std::path::PathBuf)>,
    bytes: &[u8],
) -> io::Result<()> {
    if target.is_none() {
        *target = Some(open()?);
    }
    let Some((file, path)) = target else {
        return Ok(());
    };
    append_bounded(file, path, bytes)
}

impl DaemonLogging {
    pub async fn start() -> anyhow::Result<Self> {
        let opened = crate::blocking::run_blocking(|| {
            open_log().map_err(|e| {
                crate::ipc_error::IpcError::internal(format!("daemon log initialization: {e}"))
            })
        })
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let (daemon, writer) = Sink::start(Some(opened), open_log, true);
        // Opened on its first record: only a successor writes one, and by then its runtime dir
        // exists. A record this file cannot take still reaches `daemon.log` through its own layer.
        let (handover, handover_writer) = Sink::start(None, open_handover_log, false);
        use tracing_subscriber::prelude::*;
        tracing_subscriber::registry()
            .with(
                tracing_subscriber::fmt::layer()
                    .with_ansi(false)
                    .with_writer(move || writer.clone())
                    // Every target at INFO or below. Restricting this to one target once made a
                    // handover invisible: the successor logged `Starting daemon with handover
                    // from ...` and one line per adopted session, and all of it was dropped by
                    // this filter, so the 2026-09-26 handover that lost 26 of 37 sessions left no
                    // primary evidence at all.
                    .with_filter(tracing_subscriber::filter::filter_fn(|meta| {
                        *meta.level() <= tracing::Level::INFO
                    })),
            )
            .with(
                tracing_subscriber::fmt::layer()
                    .with_ansi(false)
                    .with_writer(move || handover_writer.clone())
                    .with_filter(tracing_subscriber::filter::filter_fn(|meta| {
                        meta.target() == HANDOVER_TARGET
                    })),
            )
            .try_init()?;
        Ok(Self { daemon, handover })
    }

    pub async fn finish(self) -> anyhow::Result<()> {
        let handover = self.handover.finish().await;
        self.daemon.finish().await?;
        handover
    }
}

/// Formats the panic record written by [`install_panic_recorder`].
///
/// Split out so the shape is testable without installing a process-wide hook.
pub fn panic_record(location: &str, thread: &str, payload: &str) -> String {
    format!(
        "daemon_panic thread={thread} at={location} payload={}\n",
        payload.chars().take(1024).collect::<String>()
    )
}

/// Formats the termination-signal record written by [`next_shutdown_signal`].
///
/// Split out so the shape is testable without installing a process-wide handler.
#[cfg(any(unix, test, feature = "test-support"))]
pub fn signal_record(signal: i32) -> String {
    format!("daemon_signal signal={signal} action=shutdown\n")
}

/// Appends one durable record to the private daemon log.
pub fn append_record(record: &str) {
    if let Ok((mut file, path)) = open_log() {
        let _ = append_bounded(&mut file, &path, record.as_bytes());
    }
}

/// Resolves on the first `SIGTERM`, `SIGINT`, or `SIGHUP` this daemon receives.
///
/// The daemon had no signal handling at all, which is why the 2026-10-07 death produced no record:
/// a plain `SIGTERM` terminates the process with the default disposition and no code of ours runs,
/// so every PTY it owned vanished with nothing in `daemon.log` to say why. Owning the signal turns
/// that silence into a timestamped line plus a flush of what outlives the process.
#[cfg(unix)]
pub async fn next_shutdown_signal() -> Option<i32> {
    use tokio::signal::unix::{signal, SignalKind};
    let mut terminate = signal(SignalKind::terminate()).ok()?;
    let mut interrupt = signal(SignalKind::interrupt()).ok()?;
    let mut hangup = signal(SignalKind::hangup()).ok()?;
    tokio::select! {
        _ = terminate.recv() => Some(libc::SIGTERM),
        _ = interrupt.recv() => Some(libc::SIGINT),
        _ = hangup.recv() => Some(libc::SIGHUP),
    }
}

/// Appends every panic to the persistent daemon log before chaining to the previous hook.
///
/// A panic is the event that explains a daemon's death, and stderr is not durable here: the
/// GUI spawns the daemon with a piped stderr that it discards, so a panic leaves no trace on
/// disk. On 2026-09-25 a daemon died mid-write of `remote_sessions.json` -- the half-written
/// temporary file survived, but nothing on the machine recorded why. Writing the message,
/// location, and thread into the same bounded file as the agent-state records closes that gap
/// without depending on the desktop draining a pipe.
pub fn install_panic_recorder() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let location = info
            .location()
            .map(|location| {
                format!(
                    "{}:{}:{}",
                    location.file(),
                    location.line(),
                    location.column()
                )
            })
            .unwrap_or_else(|| "unknown".to_string());
        let payload = if let Some(text) = info.payload().downcast_ref::<&str>() {
            (*text).to_string()
        } else if let Some(text) = info.payload().downcast_ref::<String>() {
            text.clone()
        } else {
            "non-string panic payload".to_string()
        };
        let thread = std::thread::current()
            .name()
            .unwrap_or("unnamed")
            .to_string();
        let record = panic_record(&location, &thread, &payload);
        append_record(&record);
        previous(info);
    }));
}

pub fn report_failure(error: &anyhow::Error) {
    // One bounded report, never a retry loop into the desktop's undrained pipe.
    // Use non-panicking write_all on locked stderr so broken pipes do not abort the process.
    let detail: String = error.to_string().chars().take(256).collect();
    let message = format!("FERRYX_DAEMON_LOGGING_DISABLED: {detail}\n");
    let mut stderr = io::stderr().lock();
    let _ = stderr.write_all(message.as_bytes());
    let _ = stderr.flush();
}

/// The private daemon log directory (`~/.ferryx/logs`), created 0700 when it is missing. The
/// daemon log and the crash supervisor's restart log both live here, so an incident reads as one
/// directory.
pub fn logs_dir() -> io::Result<std::path::PathBuf> {
    use std::path::PathBuf;
    let base = std::env::var_os("FERRYX_DATA_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            #[cfg(windows)]
            {
                std::env::var_os("LOCALAPPDATA")
                    .map(|p| PathBuf::from(p).join("Ferryx"))
                    .or_else(|| {
                        std::env::var_os("USERPROFILE").map(|p| PathBuf::from(p).join(".ferryx"))
                    })
            }
            #[cfg(not(windows))]
            {
                std::env::var_os("HOME").map(|p| PathBuf::from(p).join(".ferryx"))
            }
        })
        .ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "no private daemon data directory")
        })?;
    let dir = base.join("logs");
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&dir)?;
    if std::fs::symlink_metadata(&dir)?.file_type().is_symlink() {
        return Err(io::Error::other(
            "daemon log directory must not be a symlink",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(dir)
}

/// Opens `daemon.log` in [`logs_dir`], creating it 0600 and refusing a symlink or non-file.
fn open_log() -> io::Result<(std::fs::File, std::path::PathBuf)> {
    open_private(logs_dir()?.join("daemon.log"))
}

/// Opens [`HANDOVER_LOG_FILE`] in the runtime dir the same way. A missing runtime dir is an error
/// here, never created: the daemon creates it, with its own checks, before it can hand over.
fn open_handover_log() -> io::Result<(std::fs::File, std::path::PathBuf)> {
    open_private(crate::runtime_paths::get_runtime_dir().join(HANDOVER_LOG_FILE))
}

/// Opens [`HANDOVER_LOG_FILE`] at `path` as a successor's stdout: append-only, created 0600, and,
/// like [`open_private`], refusing a symlink or non-file. It stays blocking because the child
/// inherits it. Unix only: only the Unix handover spawns a successor.
#[cfg(unix)]
pub fn open_successor_stdout(path: &std::path::Path) -> io::Result<std::fs::File> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("handover log must be a regular file"));
    }
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

/// Opens `path` for bounded appends, creating it 0600 and refusing a symlink or non-file.
fn open_private(path: std::path::PathBuf) -> io::Result<(std::fs::File, std::path::PathBuf)> {
    let mut options = std::fs::OpenOptions::new();
    options.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(&path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("daemon log must be a regular file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    Ok((file, path))
}

fn append_bounded(
    file: &mut std::fs::File,
    path: &std::path::Path,
    bytes: &[u8],
) -> io::Result<()> {
    #[cfg(any(test, feature = "test-support"))]
    if std::env::var("FERRYX_LOGGING_FIXTURE").as_deref() == Ok("write_failure") {
        return Err(io::Error::new(
            io::ErrorKind::StorageFull,
            "fixture disk full",
        ));
    }
    // A shared file (including during handover); lock before checking size or rotating.
    file.lock()?;
    let result = (|| {
        if file.metadata()?.len() + bytes.len() as u64 > MAX_BYTES {
            rotate(file, path)?;
        }
        file.seek(io::SeekFrom::End(0))?;
        file.write_all(bytes)?;
        file.flush()
    })();
    let unlocked = file.unlock();
    result.and(unlocked)
}

fn rotated_path(path: &std::path::Path, generation: usize) -> std::path::PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".{generation}"));
    name.into()
}

fn ignore_not_found(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Moves the full log into `daemon.log.1` (older generations shift up, the oldest falls off) and
/// leaves `file` empty. Caller holds `file.lock()`.
///
/// Copy-then-truncate rather than rename: during a handover both daemons hold an fd on
/// `daemon.log`, so renaming it would leave the other writer appending into `daemon.log.1`
/// forever; truncating the shared inode under the lock moves every holder to the fresh log.
fn rotate(file: &mut std::fs::File, path: &std::path::Path) -> io::Result<()> {
    for generation in (1..ROTATED_GENERATIONS).rev() {
        // Renaming a symlink moves the link itself; it never touches the target.
        ignore_not_found(std::fs::rename(
            rotated_path(path, generation),
            rotated_path(path, generation + 1),
        ))?;
    }
    let first = rotated_path(path, 1);
    ignore_not_found(std::fs::remove_file(&first))?;
    let mut options = std::fs::OpenOptions::new();
    // create_new (O_EXCL) refuses any entry that reappeared, symlink or not.
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let mut rotated = options.open(&first)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        rotated.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    file.seek(io::SeekFrom::Start(0))?;
    io::copy(file, &mut rotated)?;
    rotated.flush()?;
    file.set_len(0)
}

#[cfg(test)]
mod tests {
    use super::{panic_record, signal_record};

    #[test]
    fn panic_record_carries_location_thread_and_payload() {
        let record = panic_record("src/daemon/server.rs:42:9", "tokio-runtime-worker", "boom");
        assert_eq!(
            record,
            "daemon_panic thread=tokio-runtime-worker at=src/daemon/server.rs:42:9 payload=boom\n"
        );
    }

    #[test]
    fn signal_record_names_the_signal() {
        assert_eq!(
            signal_record(15),
            "daemon_signal signal=15 action=shutdown\n"
        );
    }

    #[test]
    fn panic_record_bounds_an_oversized_payload() {
        // A pathological payload must not blow past the bounded log record size.
        let record = panic_record("at", "t", &"x".repeat(4096));
        assert!(record.len() < 1100, "record length {}", record.len());
        assert!(record.ends_with('\n'));
    }

    use super::*;

    fn fixture_log() -> (tempfile::TempDir, std::path::PathBuf, std::fs::File) {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
        // Fresh worktrees have no target/ inside the manifest dir (CARGO_TARGET_DIR may
        // point elsewhere); tempdir_in requires the directory to exist.
        std::fs::create_dir_all(&root).unwrap();
        let dir = tempfile::tempdir_in(root).unwrap();
        let path = dir.path().join("daemon.log");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        (dir, path, file)
    }

    /// Writes `marker` and pads the log to exactly its disk limit.
    fn fill_to_limit(file: &mut std::fs::File, marker: &str) {
        file.set_len(0).unwrap();
        file.seek(io::SeekFrom::Start(0)).unwrap();
        file.write_all(marker.as_bytes()).unwrap();
        file.set_len(MAX_BYTES).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn successor_stdout_is_private_and_refuses_a_symlink() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, _path, _file) = fixture_log();
        let log = dir.path().join(HANDOVER_LOG_FILE);
        std::fs::write(&log, b"earlier\n").unwrap();
        std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o644)).unwrap();
        let mut file = open_successor_stdout(&log).unwrap();
        file.write_all(b"later\n").unwrap();
        assert_eq!(
            std::fs::read(&log).unwrap(),
            b"earlier\nlater\n",
            "appends, never truncates"
        );
        assert_eq!(
            std::fs::metadata(&log).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let fresh = dir.path().join("fresh.log");
        open_successor_stdout(&fresh).unwrap();
        assert_eq!(
            std::fs::metadata(&fresh).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let link = dir.path().join("link.log");
        std::os::unix::fs::symlink(&log, &link).unwrap();
        assert!(
            open_successor_stdout(&link).is_err(),
            "a symlinked log is refused"
        );
    }

    #[test]
    fn full_log_rotates_old_records_into_first_generation() {
        // Given: an existing log at its disk limit, including across daemon restarts.
        let (_dir, path, mut file) = fixture_log();
        fill_to_limit(&mut file, "relay_warning=old\n");
        // When: another record is persisted.
        append_bounded(&mut file, &path, b"reason=manual_reset\n").unwrap();
        // Then: the history survives in daemon.log.1 and the live log holds only the new record.
        let rotated = std::fs::read(rotated_path(&path, 1)).unwrap();
        assert_eq!(rotated.len() as u64, MAX_BYTES);
        assert!(rotated.starts_with(b"relay_warning=old\n"));
        assert_eq!(std::fs::read(&path).unwrap(), b"reason=manual_reset\n");
        assert_eq!(file.metadata().unwrap().len(), 20);
    }

    #[test]
    fn rotation_caps_the_generation_count() {
        let (_dir, path, mut file) = fixture_log();
        for generation in 0..5 {
            fill_to_limit(&mut file, &format!("generation={generation}\n"));
            append_bounded(&mut file, &path, b"next\n").unwrap();
        }
        // Newest first: .1 holds the last full log, .3 the oldest kept; nothing beyond.
        for (rotated, generation) in [(1, 4), (2, 3), (3, 2)] {
            let content = std::fs::read(rotated_path(&path, rotated)).unwrap();
            assert!(
                content.starts_with(format!("generation={generation}\n").as_bytes()),
                "daemon.log.{rotated}"
            );
        }
        assert!(!rotated_path(&path, ROTATED_GENERATIONS + 1).exists());
        assert_eq!(std::fs::read(&path).unwrap(), b"next\n");
    }

    #[cfg(unix)]
    #[test]
    fn rotated_log_is_private_and_never_follows_a_symlink() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, path, mut file) = fixture_log();
        // A planted daemon.log.1 symlink must be replaced, not written through.
        let victim = dir.path().join("victim");
        std::fs::write(&victim, b"untouched").unwrap();
        std::os::unix::fs::symlink(&victim, rotated_path(&path, 1)).unwrap();
        fill_to_limit(&mut file, "old\n");
        append_bounded(&mut file, &path, b"new\n").unwrap();
        let first = rotated_path(&path, 1);
        let metadata = std::fs::symlink_metadata(&first).unwrap();
        assert!(metadata.file_type().is_file());
        assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read(&victim).unwrap(), b"untouched");
        // The displaced link shifted to .2 as a link; its target is still never written.
        assert!(std::fs::symlink_metadata(rotated_path(&path, 2))
            .unwrap()
            .file_type()
            .is_symlink());
    }
}
