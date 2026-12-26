//! Shared Tokio runtime worker and blocking-pool configuration for daemon and GUI runtimes.

/// Async worker threads of the long-lived daemon and GUI runtimes.
///
/// Tokio defaults to one worker per core (16 on a 16-core Mac), but both processes spend nearly all
/// their time waiting on sockets and send blocking work to the separate blocking pool
/// (`ipc::run_blocking`), so four workers serve the same load with a quarter of the threads.
pub fn runtime_worker_threads() -> usize {
    std::thread::available_parallelism()
        .map_or(1, |cores| cores.get())
        .min(4)
}

/// Blocking-pool ceiling of the daemon and GUI runtimes (tokio's default is 512). Mostly short
/// disk, git and keeper calls (and native dialogs in the GUI). The cap is shared with
/// `block_in_place`, which hands its worker off through the same pool. It does not leave room for
/// every job to hang at once: when more than 64 jobs are stalled together (for example
/// keeper-bound calls waiting out their ~30 s permit plus ~30 s verb deadlines), further blocking
/// work queues for up to those deadlines until a slot frees.
///
/// The cap is deliberately generous; a runtime's idle thread count is bounded by
/// [`RUNTIME_BLOCKING_KEEP_ALIVE`], not by this ceiling, so a handful of stuck keeper calls never
/// starves other blocking work (`daemon_runtime_runs_new_blocking_work_beside_stuck_jobs`).
pub const RUNTIME_MAX_BLOCKING_THREADS: usize = 64;

/// How long an idle blocking-pool thread lingers before it exits. A pane restore bursts the pool
/// (11 threads for 50 panes on a 16-core Linux host, cpu-mem plan todo 22); 2 s lets that burst
/// drain before the process settles, so an idle daemon with 50 panes holds only its workers, the
/// PTY reactor and two service threads, while a busy pool keeps reusing its threads. Tokio's 10 s
/// default would keep a GUI layout restore's threads alive five times as long.
pub const RUNTIME_BLOCKING_KEEP_ALIVE: std::time::Duration = std::time::Duration::from_secs(2);
