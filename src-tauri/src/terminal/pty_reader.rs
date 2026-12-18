//! The PTY reader loop shared by spawned and adopted sessions, and where it runs.
//!
//! Unix: a session's reader is a task, not its own thread (see the fallback below). The master is
//! already non-blocking, so the task reads until `WouldBlock` and then waits on epoll/kqueue
//! readiness of the master and of the session's wake socket together. A session spawned inside
//! the daemon's multi-thread runtime runs its reader on that runtime, so the reader and the output
//! pump it feeds share workers and a published chunk wakes the pump without a cross-thread hop.
//! Any other caller (a current-thread runtime, as most tests use, or no runtime) gets ONE
//! process-wide reactor thread (`ferryx-pty-reactor`, a current-thread tokio runtime with only the
//! I/O driver): a current-thread runtime could not run the reader while its only thread waits in
//! `await_reader_parked` during a handover export, and a test runtime may end while its sessions
//! live on.
//!
//! Windows: ConPTY output is an anonymous pipe, which no readiness API reports, so each session
//! keeps one blocking reader, on a dedicated thread with a small explicit stack
//! (`READER_THREAD_STACK`) and a heap read buffer. Unix uses the same thread loop only when the
//! reactor cannot take the session (reactor thread failed to start, wake socketpair unavailable,
//! or the I/O driver refused the descriptor), so every platform keeps a working reader.
//!
//! Both drivers implement the same contract, the one `PtySession` documents: the pause check
//! precedes every read (a handover park never consumes the successor's bytes), a requested stop
//! ends the loop on the first read that finds nothing buffered (the tail is drained, not dropped),
//! a release ends it without reading, `reader_phase` publishes `before-send` while a full output
//! channel holds a chunk, and `reader_finished` + its notify + the completion fire exactly once as
//! the loop's last act.

use super::{record_output_millis, PtyReaderPhase};
use parking_lot::Mutex;
use std::io::Read;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc;

/// Read buffer per session. One read carries at most this much; the chunking clients see is
/// unchanged from the per-thread reader.
pub(super) const READ_BUFFER: usize = 16 * 1024;

/// Stack of a dedicated reader thread (Windows always, unix only on the fallback path).
///
/// The read buffer lives on the heap, so the stack holds only the loop, the ConPTY read and
/// cancellation calls and a `tracing` event. 256 KiB rather than the 64 KiB first sketched: the
/// thread cannot be exercised on every Windows configuration from here, a stack overflow aborts the
/// whole daemon (every PTY it owns), and the size is an address-space reservation, not committed
/// memory, so the extra headroom costs no RSS.
const READER_THREAD_STACK: usize = 256 * 1024;

/// Everything the reader loop owns, moved into whichever driver runs it.
pub(super) struct ReaderLoop {
    pub(super) reader: Box<dyn Read + Send>,
    pub(super) tx: mpsc::Sender<Vec<u8>>,
    pub(super) session_id: String,
    /// "PTY reader" or "adopted PTY reader", for the end-of-loop log lines.
    pub(super) label: &'static str,
    pub(super) stop_requested: Arc<AtomicBool>,
    pub(super) pause_requested: Arc<AtomicBool>,
    pub(super) paused: Arc<AtomicBool>,
    pub(super) pause_released: Arc<AtomicBool>,
    pub(super) park: Arc<(Mutex<()>, parking_lot::Condvar)>,
    pub(super) phase: Arc<AtomicU64>,
    pub(super) in_flight: Arc<AtomicU64>,
    pub(super) last_output_at: Arc<AtomicU64>,
    pub(super) finished: Arc<AtomicBool>,
    pub(super) finished_notify: Arc<tokio::sync::Notify>,
    pub(super) done_tx: tokio::sync::oneshot::Sender<()>,
    /// Duplicate of the non-blocking master, used for readiness only.
    #[cfg(unix)]
    pub(super) poll_fd: std::os::fd::OwnedFd,
    /// Read end of the wake socketpair `request_reader_stop`/`pause_reader`/`resume_reader`/
    /// `release_paused_reader` write one byte into.
    #[cfg(unix)]
    pub(super) wake: Option<std::os::unix::net::UnixStream>,
}

/// What the top-of-iteration flag check decided.
enum Gate {
    Read,
    Exit,
}

impl ReaderLoop {
    /// Start the loop: on the shared reactor where possible (unix), else on its own thread.
    ///
    /// `Err` only when no driver could be started, which the spawn path reports instead of leaving
    /// a session whose output nobody delivers.
    pub(super) fn start(self, thread_name: &str) -> std::io::Result<()> {
        #[cfg(unix)]
        let Some(this) = reactor::start(self) else {
            return Ok(());
        };
        #[cfg(not(unix))]
        let this = self;
        std::thread::Builder::new()
            .name(thread_name.into())
            .stack_size(READER_THREAD_STACK)
            .spawn(move || this.run_blocking())
            .map(|_| ())
    }

    /// The flag checks at the top of every iteration, with the blocking park.
    ///
    /// A requested stop is snapshotted BEFORE the read and decides only whether a park may happen:
    /// one read carries at most one buffer, so the loop ends on the read that finds nothing left,
    /// not here, and a tail larger than one buffer is still drained.
    fn gate_blocking(&self) -> Gate {
        let stopping = self.stop_requested.load(Ordering::Acquire);
        if self.pause_released.load(Ordering::Acquire) {
            return Gate::Exit;
        }
        if !stopping && self.pause_requested.load(Ordering::Acquire) {
            let mut park = self.park.0.lock();
            self.announce_parked();
            while self.pause_requested.load(Ordering::Acquire)
                && !self.pause_released.load(Ordering::Acquire)
            {
                self.park.1.wait(&mut park);
            }
            self.paused.store(false, Ordering::Release);
            // Released by teardown, not resumed: the descriptor may already belong to a successor
            // daemon, so never read again.
            if self.pause_released.load(Ordering::Acquire) {
                return Gate::Exit;
            }
        }
        Gate::Read
    }

    /// Publish the park. Called with the park mutex held, so an export in `await_reader_parked`
    /// cannot miss it.
    fn announce_parked(&self) {
        self.paused.store(true, Ordering::Release);
        self.park.1.notify_all();
    }

    /// Account one chunk read off the master. The in-flight count rises before `before-send` is
    /// published: an export that accepts a send-blocked reader must already see the chunk as
    /// unpublished.
    fn chunk_read(&self, n: usize) {
        self.phase
            .store(PtyReaderPhase::AfterRead.as_raw(), Ordering::Release);
        record_output_millis(&self.last_output_at);
        crate::terminal::metrics::record_pty_read(&self.session_id, n);
        self.in_flight.fetch_add(1, Ordering::AcqRel);
        self.phase
            .store(PtyReaderPhase::BeforeSend.as_raw(), Ordering::Release);
    }

    /// The output receiver is gone; the chunk will never be published.
    fn send_failed(&self) {
        self.in_flight.fetch_sub(1, Ordering::AcqRel);
        tracing::info!(session_id = %self.session_id, "{} ended: output receiver dropped", self.label);
    }

    /// A stop requested DURING the read is what made it return `Interrupted`, so the flag is re-read
    /// rather than trusting the snapshot; a genuine EINTR with no stop retries.
    fn stop_after_interrupt(&self) -> bool {
        self.stop_requested.load(Ordering::Acquire)
    }

    fn finish(self) {
        self.finished.store(true, Ordering::Release);
        self.finished_notify.notify_waiters();
        self.phase
            .store(PtyReaderPhase::Finished.as_raw(), Ordering::Release);
        let _ = self.done_tx.send(());
    }

    /// The blocking driver: Windows always, unix when the reactor could not take the session.
    fn run_blocking(mut self) {
        let mut buf = vec![0u8; READ_BUFFER];
        loop {
            let Gate::Read = self.gate_blocking() else {
                break;
            };
            self.phase
                .store(PtyReaderPhase::BeforeRead.as_raw(), Ordering::Release);
            match self.reader.read(&mut buf) {
                Ok(0) => {
                    tracing::info!(session_id = %self.session_id, "{} ended: EOF", self.label);
                    break;
                }
                Ok(n) => {
                    self.chunk_read(n);
                    if self.tx.blocking_send(buf[..n].to_vec()).is_err() {
                        self.send_failed();
                        break;
                    }
                    self.phase
                        .store(PtyReaderPhase::AfterSend.as_raw(), Ordering::Release);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
                    if self.stop_after_interrupt() {
                        break;
                    }
                }
                #[cfg(unix)]
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    use std::os::fd::AsRawFd;
                    // Nothing is buffered, so a requested stop has drained everything there was:
                    // end here rather than wait for output a held-open slave may never send.
                    if self.stop_requested.load(Ordering::Acquire) {
                        break;
                    }
                    // A negative fd (no socketpair) is ignored by poll.
                    let wake_fd = self.wake.as_ref().map_or(-1, |wake| wake.as_raw_fd());
                    let mut poll = [
                        libc::pollfd {
                            fd: self.poll_fd.as_raw_fd(),
                            events: libc::POLLIN,
                            revents: 0,
                        },
                        libc::pollfd {
                            fd: wake_fd,
                            events: libc::POLLIN,
                            revents: 0,
                        },
                    ];
                    if unsafe { libc::poll(poll.as_mut_ptr(), 2, -1) } < 0
                        && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
                    {
                        tracing::info!(session_id = %self.session_id, error = %std::io::Error::last_os_error(), "{} ended: poll failed", self.label);
                        break;
                    }
                    drain_reader_wake(self.wake.as_mut());
                }
                Err(error) => {
                    tracing::info!(session_id = %self.session_id, %error, "{} ended: read failed", self.label);
                    break;
                }
            }
        }
        self.finish();
    }
}

/// Drain the wake bytes, without blocking.
///
/// The byte's only job is to end the reader's wait; the loop then re-reads its flags. It must be
/// removed rather than left in the socket: the reader survives a pause, and a socket that stays
/// readable would make every later wait return instantly, spinning the reader at full speed.
#[cfg(unix)]
pub(super) fn drain_reader_wake(wake: Option<&mut std::os::unix::net::UnixStream>) {
    let Some(wake) = wake else { return };
    let mut drained = [0u8; 64];
    loop {
        match Read::read(wake, &mut drained) {
            Ok(0) => return,
            Ok(_) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            // The read end is non-blocking, so `WouldBlock` means empty: the normal case.
            Err(_) => return,
        }
    }
}

#[cfg(unix)]
mod reactor {
    use super::{drain_reader_wake, ReaderLoop, READ_BUFFER};
    use crate::terminal::session::PtyReaderPhase;
    use std::io::Read;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::Ordering;
    use std::sync::OnceLock;
    use tokio::io::unix::AsyncFd;

    /// The process-wide reader reactor, started on first use. `None` when its thread or runtime
    /// could not be created; every session then falls back to its own reader thread.
    fn handle() -> Option<&'static tokio::runtime::Handle> {
        static REACTOR: OnceLock<Option<tokio::runtime::Handle>> = OnceLock::new();
        REACTOR
            .get_or_init(|| {
                let runtime = match tokio::runtime::Builder::new_current_thread().enable_io().build() {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        tracing::warn!(%error, "PTY reactor runtime unavailable; readers use threads");
                        return None;
                    }
                };
                let handle = runtime.handle().clone();
                // The thread parks in the runtime forever: it is never joined and the runtime is
                // never dropped, so no reader task is cancelled by a shutdown of its driver.
                match std::thread::Builder::new()
                    .name("ferryx-pty-reactor".into())
                    .spawn(move || runtime.block_on(std::future::pending::<()>()))
                {
                    Ok(_) => Some(handle),
                    Err(error) => {
                        tracing::warn!(%error, "PTY reactor thread unavailable; readers use threads");
                        None
                    }
                }
            })
            .as_ref()
    }

    /// Hand `reader` to the reactor (`None`), or give it back for the thread driver.
    pub(super) fn start(mut reader: ReaderLoop) -> Option<ReaderLoop> {
        // The daemon's own multi-thread runtime when the session is spawned inside it: the reader task
        // and the output pump it feeds then share worker threads, so a published chunk wakes the pump
        // on the same worker instead of crossing from the reactor thread (measured +12% p50 echo
        // latency on that hop). A current-thread runtime (most tests) could not run the reader while
        // its only thread waits in `await_reader_parked`, so it gets the dedicated reactor.
        let current = tokio::runtime::Handle::try_current()
            .ok()
            .filter(|handle| handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread);
        let Some(handle) = current.as_ref().or_else(|| handle()) else {
            return Some(reader);
        };
        // Without a wake socket a parked or quiet reader could not observe its flags.
        let Some(wake) = reader.wake.take() else {
            return Some(reader);
        };
        let registered = {
            let _context = handle.enter();
            reader
                .poll_fd
                .try_clone()
                .and_then(AsyncFd::new)
                .and_then(|master| AsyncFd::new(wake.try_clone()?).map(|wake| (master, wake)))
        };
        match registered {
            Ok((master, wake_fd)) => {
                drop(wake);
                handle.spawn(run(reader, master, wake_fd));
                None
            }
            Err(error) => {
                tracing::warn!(session_id = %reader.session_id, %error, "PTY reactor refused the session; using a reader thread");
                reader.wake = Some(wake);
                Some(reader)
            }
        }
    }

    /// Wait until the wake socket is readable, then drain it.
    async fn wait_wake(wake: &mut AsyncFd<UnixStream>) -> std::io::Result<()> {
        let mut guard = wake.readable_mut().await?;
        drain_reader_wake(Some(guard.get_inner_mut()));
        guard.clear_ready();
        Ok(())
    }

    /// The reactor driver. Same order of checks as `run_blocking`; only the waits differ.
    async fn run(
        mut this: ReaderLoop,
        mut master: AsyncFd<OwnedFd>,
        mut wake: AsyncFd<UnixStream>,
    ) {
        let mut buf = vec![0u8; READ_BUFFER];
        'session: loop {
            let stopping = this.stop_requested.load(Ordering::Acquire);
            if this.pause_released.load(Ordering::Acquire) {
                break;
            }
            if !stopping && this.pause_requested.load(Ordering::Acquire) {
                {
                    let _park = this.park.0.lock();
                    this.announce_parked();
                }
                // `resume_reader` and `release_paused_reader` change the flags BEFORE writing the
                // wake byte, so a flag read after the wake always sees the change.
                while this.pause_requested.load(Ordering::Acquire)
                    && !this.pause_released.load(Ordering::Acquire)
                {
                    if let Err(error) = wait_wake(&mut wake).await {
                        tracing::info!(session_id = %this.session_id, %error, "{} ended: wake wait failed", this.label);
                        let _park = this.park.0.lock();
                        this.paused.store(false, Ordering::Release);
                        break 'session;
                    }
                }
                {
                    let _park = this.park.0.lock();
                    this.paused.store(false, Ordering::Release);
                }
                if this.pause_released.load(Ordering::Acquire) {
                    break;
                }
            }

            this.phase
                .store(PtyReaderPhase::BeforeRead.as_raw(), Ordering::Release);
            match this.reader.read(&mut buf) {
                Ok(0) => {
                    tracing::info!(session_id = %this.session_id, "{} ended: EOF", this.label);
                    break;
                }
                Ok(n) => {
                    this.chunk_read(n);
                    // Backpressure is per session: a full channel suspends only this task, in
                    // `before-send`, exactly where the blocking reader would sit.
                    if this.tx.send(buf[..n].to_vec()).await.is_err() {
                        this.send_failed();
                        break;
                    }
                    this.phase
                        .store(PtyReaderPhase::AfterSend.as_raw(), Ordering::Release);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
                    if this.stop_after_interrupt() {
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if this.stop_requested.load(Ordering::Acquire) {
                        break;
                    }
                    // Wake first: a pause or stop that arrives together with output is honoured
                    // before the next read, as the top-of-loop check requires.
                    let waited = tokio::select! {
                        biased;
                        woke = wait_wake(&mut wake) => woke,
                        ready = master.readable_mut() => ready.map(|mut guard| {
                            // Cleared BEFORE the read at the top of the loop: tokio clears only the
                            // readiness this guard observed, so an edge that lands after this point
                            // is kept, and bytes that landed before it are taken by that read. A
                            // stale readiness costs one extra `WouldBlock`, never a spin.
                            guard.clear_ready();
                        }),
                    };
                    if let Err(error) = waited {
                        tracing::info!(session_id = %this.session_id, %error, "{} ended: poll failed", this.label);
                        break;
                    }
                }
                Err(error) => {
                    tracing::info!(session_id = %this.session_id, %error, "{} ended: read failed", this.label);
                    break;
                }
            }
        }
        // Deregister before announcing the end, so the descriptors are out of the reactor by the
        // time a close that waited on the completion releases the master.
        drop(master);
        drop(wake);
        this.finish();
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::time::Duration;

    async fn wait_for(rx: &mut tokio::sync::mpsc::Receiver<Vec<u8>>, marker: &str) -> bool {
        tokio::time::timeout(Duration::from_secs(10), async {
            let mut seen = Vec::new();
            while let Some(chunk) = rx.recv().await {
                seen.extend_from_slice(&chunk);
                if String::from_utf8_lossy(&seen).contains(marker) {
                    return true;
                }
            }
            false
        })
        .await
        .unwrap_or(false)
    }

    fn sh(script: &str) -> portable_pty::CommandBuilder {
        let mut cmd = portable_pty::CommandBuilder::new("sh");
        cmd.args(["-c", script]);
        cmd
    }

    /// A reactor reader parked by a pause waits on its wake socket, not on the master, so the resume
    /// itself must wake it: output queued while it was parked is delivered after the resume.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_parked_reactor_reader_resumes_on_resume_alone() {
        let manager = crate::terminal::PtyManager::new();
        let (id, mut output) = manager
            .spawn(sh("stty -echo; printf READY; exec cat"), 80, 24)
            .unwrap();
        let session = manager.get_session(&id).unwrap();
        let ready = wait_for(&mut output, "READY").await;
        session.pause_reader();
        let parked = {
            let session = std::sync::Arc::clone(&session);
            tokio::task::spawn_blocking(move || session.await_reader_parked(Duration::from_secs(5)))
                .await
                .unwrap()
        };
        let wrote = session.write_input_cancellable(b"PARKED_INPUT\n").await;
        let resumed = session.resume_reader();
        let echoed = wait_for(&mut output, "PARKED_INPUT").await;
        manager.close_session(&id).await.ok();
        assert!(ready, "fixture never announced READY");
        assert!(parked, "reader never parked after pause_reader");
        assert!(wrote.is_ok(), "input write failed: {wrote:?}");
        assert!(resumed, "resume found no pause to clear");
        assert!(
            echoed,
            "a resumed reactor reader never delivered the output queued while parked"
        );
    }

    /// Unix sessions read on an event loop (the runtime they were spawned in, or the shared
    /// reactor): many live sessions add no reader thread each, and every one still delivers output.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unix_sessions_share_the_reactor_instead_of_a_thread_each() {
        fn thread_names() -> Vec<String> {
            std::fs::read_dir("/proc/self/task")
                .unwrap()
                .filter_map(|task| std::fs::read_to_string(task.ok()?.path().join("comm")).ok())
                .map(|comm| comm.trim().to_string())
                .collect()
        }
        let manager = crate::terminal::PtyManager::new();
        let mut sessions = Vec::new();
        for index in 0..24 {
            let (id, output) = manager
                .spawn(
                    sh(&format!("printf SESSION_{index}_UP; exec sleep 30")),
                    80,
                    24,
                )
                .unwrap();
            sessions.push((id, output, index));
        }
        let mut delivered = 0;
        for (_, output, index) in sessions.iter_mut() {
            if wait_for(output, &format!("SESSION_{index}_UP")).await {
                delivered += 1;
            }
        }
        let names = thread_names();
        for (id, _, _) in &sessions {
            manager.close_session(id).await.ok();
        }
        // `comm` is truncated to 15 bytes: "ferryx-pty-reader*" -> "ferryx-pty-read".
        let reader_threads = names
            .iter()
            .filter(|name| name.as_str() == "ferryx-pty-read")
            .count();
        let reactors = names
            .iter()
            .filter(|name| name.as_str() == "ferryx-pty-reac")
            .count();
        assert_eq!(
            delivered,
            sessions.len(),
            "every reactor-driven session delivers its output"
        );
        assert_eq!(
            reader_threads, 0,
            "no per-session reader thread on unix: {names:?}"
        );
        // Spawned inside a multi-thread runtime the readers run on its workers, so the shared reactor
        // thread is started only if some earlier session needed it.
        assert!(
            reactors <= 1,
            "at most one shared PTY reactor thread: {names:?}"
        );
    }
}
