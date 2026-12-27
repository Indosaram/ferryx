//! Tracked background cron runs that outlive the task that spawned them and end cleanly on hub
//! shutdown.
use std::sync::Mutex;
use std::time::Duration;

/// How long [`Runs::end`] waits for the ended runs to be gone.
const RUNS_END_WAIT: Duration = Duration::from_secs(10);

/// The cron runs of the open hub, started by its scheduler or over its cron socket.
#[derive(Default)]
pub struct Runs(Mutex<RunsState>);

#[derive(Default)]
struct RunsState {
    closed: bool,
    open: Option<OpenRuns>,
}

struct OpenRuns {
    end: tokio::sync::watch::Sender<bool>,
    /// Each run holds a clone, so the receiver ends once every run is gone.
    live: tokio::sync::mpsc::Sender<()>,
    gone: tokio::sync::mpsc::Receiver<()>,
}

tokio::task_local! {
    /// The clone of `OpenRuns::live` of the run this task is.
    static LIVE: Option<tokio::sync::mpsc::Sender<()>>;
}

/// Keeps [`Runs::end`] waiting for the run of the calling task until the answer is dropped, for
/// what is left to do after the run itself was dropped. `None` outside a run.
pub fn hold_run() -> Option<tokio::sync::mpsc::Sender<()>> {
    LIVE.try_with(Clone::clone).ok().flatten()
}

/// Resolves when the hub of a run ends it.
pub struct RunEnded(tokio::sync::watch::Receiver<bool>);

impl RunEnded {
    pub async fn wait(mut self) {
        let _ = self.0.wait_for(|ended| *ended).await;
    }
}

impl Runs {
    fn state(&self) -> std::sync::MutexGuard<'_, RunsState> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn open(&self) {
        self.state().closed = false;
    }

    pub fn start<F>(&self, run: impl FnOnce(RunEnded) -> F) -> tokio::task::JoinHandle<()>
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let (ended, live) = {
            let mut state = self.state();
            if state.closed {
                (tokio::sync::watch::channel(true).1, None)
            } else {
                let open = state.open.get_or_insert_with(|| {
                    let (live, gone) = tokio::sync::mpsc::channel(1);
                    OpenRuns {
                        end: tokio::sync::watch::channel(false).0,
                        live,
                        gone,
                    }
                });
                (open.end.subscribe(), Some(open.live.clone()))
            }
        };
        let run = run(RunEnded(ended));
        crate::running_bot::spawn(async move {
            let _live = live.clone();
            LIVE.scope(live, run).await;
        })
    }

    pub async fn end(&self) {
        let open = {
            let mut state = self.state();
            state.closed = true;
            state.open.take()
        };
        let Some(OpenRuns {
            end,
            live,
            mut gone,
        }) = open
        else {
            return;
        };
        drop(live);
        end.send_replace(true);
        if tokio::time::timeout(RUNS_END_WAIT, gone.recv())
            .await
            .is_err()
        {
            tracing::warn!("a cron run did not end with its hub in time");
        }
    }
}
