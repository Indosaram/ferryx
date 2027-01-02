//! One piece of delegated agent work in a visible pane: the run queue's goal, repair and part
//! workers, the review of split goals and scheduled agent jobs all start and follow their agent
//! here, through the one [`PaneLauncher`].
//!
//! - **Start** opens a guarded pane of the role (or reuses the live pane of the work's previous
//!   attempt on the same agent) and hands it the work as one message whose request id is the run
//!   id. A launch the daemon may have made is asked again with the same spawn request id, which
//!   answers with the same pane, so a start is repeated but never doubled. What is still not known
//!   after that is [`Start::Uncertain`] and is never started again by itself.
//! - **Follow** reads the turn result of the current request id until it settles, the pane or its
//!   agent is gone, or the caller's deadline passes (then the turn is interrupted).
//! - **Start dialog.** A message the pane queued (the agent not ready for it) while the agent
//!   stands on a dialog of its own (a first-run question such as maho's "Trust project folder?")
//!   that stays open [`START_DIALOG_BOUND`] is reported once as [`Ended::StartDialog`]: no
//!   message can pass such a dialog, so the work is never left waiting on it silently. The
//!   caller may follow on: once the owner answers the dialog the queue types the work, and the
//!   turn is followed and settled under the same request, so it runs once. Only
//!   positive evidence counts: the daemon's queue, asked again for the same message, still holds
//!   it untyped. A sampled reading proves nothing (M2: an agent that took the work and asked a
//!   question between two samples is working, not stopped on a dialog).
//! - **Steer** types a correction into the running turn under its own request id, which becomes
//!   the one whose result counts.
//! - **Stop** is the agent's interrupt, then the pane's exit. A failed pane is kept for the owner.
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use super::super::command_guard::LiveRequest;
use super::super::pane_host::{
    AgentMemory, Handover, PaneClose, PaneError, PaneLaunch, PaneLauncher, PanePermission,
    PaneRole, TurnOutcome, AGENT_NOT_INSTALLED, AGENT_UNSUPPORTED, GUARD_UNAVAILABLE,
    LAUNCH_CHOICE_UNSUPPORTED,
};

/// The longest one wait for a turn result lasts before the pane itself is read again.
pub const WAIT_SLICE: Duration = Duration::from_secs(10);
/// Reads that fail in a row before the result counts as not knowable.
const READ_FAILURES: u32 = 30;
/// Tries of one launch request before its outcome counts as not knowable.
const LAUNCH_TRIES: u32 = 3;
/// A start whose pane or first message may exist; it is never repeated by itself.
pub const PANE_START_UNCERTAIN: &str = "PANE_START_UNCERTAIN";
/// The pane or its agent went away before the turn reported an end.
pub const PANE_GONE: &str = "PANE_GONE";
/// The turn's result could not be read.
pub const PANE_RESULT_UNREADABLE: &str = "PANE_RESULT_UNREADABLE";
/// The agent stood on a dialog of its own before it took the work.
pub const PANE_START_DIALOG: &str = "PANE_START_DIALOG";
/// How long a dialog may stay open in a pane whose work still waits in its queue before the work
/// counts as stopped on it. Short in this crate's tests, whose job tests run on the real clock
/// (a paused clock times the database pool out).
pub const START_DIALOG_BOUND: Duration = if cfg!(test) {
    Duration::from_millis(300)
} else {
    Duration::from_secs(60)
};

/// How long an agent may read idle with no end of its turn on record before the result counts as
/// not known: an agent does so between a failed model call and its next try.
const NO_END_BOUND: Duration = Duration::from_secs(60);

/// Whether `failure` says the agent cannot run here at all, so the same agent is not tried again.
/// A command guard that is not armed yet (`GUARD_UNAVAILABLE`, a hub still starting) says nothing
/// about the agent: the work waits and runs on the same agent ([`super::GUARD_WAIT`]).
pub fn refused_agent(failure: &str) -> bool {
    [
        AGENT_UNSUPPORTED,
        AGENT_NOT_INSTALLED,
        LAUNCH_CHOICE_UNSUPPORTED,
    ]
    .iter()
    .any(|code| failure.contains(code))
}

/// The daemon spawn request id of the launch of `request_id`.
pub fn launch_request(request_id: &str) -> String {
    format!("{request_id}:launch")
}

/// What to start.
pub struct WorkerSpec {
    /// The message request id of the work: the run id.
    pub request_id: String,
    pub agent: String,
    pub cwd: String,
    pub role: PaneRole,
    pub title: String,
    /// Values may be secrets: they never reach a log.
    pub env: BTreeMap<String, String>,
    pub vault: bool,
    /// The agent's own memory: the folder's for work the owner ordered, else none.
    pub memory: AgentMemory,
    /// Appended to the agent's command line (a job's tool limits).
    pub args: Vec<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub permission: Option<PanePermission>,
    /// The provider conversation to continue in a new pane.
    pub resume: Option<String>,
    /// The live pane of the previous attempt on the same agent, and its guard: the work is handed
    /// to it instead of a new pane.
    pub reuse: Option<(String, String)>,
    /// The goal a worker works for; its branch rules hold between turns.
    pub goal_id: Option<String>,
}

/// How a start ended.
pub enum Start {
    Started(WorkerPane),
    /// Nothing was started or typed; trying again is safe.
    Refused(PaneError),
    /// The pane or the work's message may exist. `pane` is the pane, when one is known.
    Uncertain {
        pane: Option<WorkerPane>,
        why: String,
    },
}

/// How following a turn ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ended {
    Settled(TurnOutcome),
    /// The pane or its agent is gone and the turn reported no end.
    Gone(String),
    /// The deadline passed; the turn was asked to stop.
    TimedOut,
    /// The agent stood on a dialog of its own ([`PANE_START_DIALOG`]) for [`START_DIALOG_BOUND`]
    /// while the work still waited for it; the text says which. Nothing of the work ran.
    StartDialog(String),
}

/// A pane that works on one piece of work.
pub struct WorkerPane {
    launcher: Arc<PaneLauncher>,
    session_id: String,
    guard_id: String,
    request: String,
    conversation: Option<String>,
    live: Arc<Mutex<Option<String>>>,
    closed: AtomicBool,
    /// The work waits in the pane's queue: the agent has not been seen working since.
    waiting: bool,
    /// The message handed while the agent was not ready, as it was handed (request, text,
    /// conversation): asking the queue for it again tells whether it is still untyped.
    queued: Option<(String, String, Option<String>)>,
    /// Since when a dialog has been open while the work waits.
    dialog_since: Option<tokio::time::Instant>,
    /// Since when the agent reads idle with no end of its turn on record.
    no_end_since: Option<tokio::time::Instant>,
}

fn live_cell(request: &str) -> (Arc<Mutex<Option<String>>>, LiveRequest) {
    let cell = Arc::new(Mutex::new(Some(request.to_owned())));
    let read = Arc::clone(&cell);
    let live: LiveRequest =
        Arc::new(move || read.lock().unwrap_or_else(PoisonError::into_inner).clone());
    (cell, live)
}

/// Starts `spec` with `prompt` as its one message: [`open`], then [`hand`].
pub async fn start(launcher: &Arc<PaneLauncher>, spec: WorkerSpec, prompt: &str) -> Start {
    match open(launcher, spec).await {
        Ok(opened) => hand(opened, prompt).await,
        Err(start) => start,
    }
}

/// A pane opened (or the previous attempt's, reused) for a piece of work that is not handed to it
/// yet, so its owner can record it before anything is typed.
pub struct Opened {
    pane: WorkerPane,
    /// Opened for this work, not reused.
    fresh: bool,
}

impl Opened {
    pub fn pane(&self) -> &WorkerPane {
        &self.pane
    }

    /// Gives the pane up without handing it anything: one opened for this work is closed, a reused
    /// one stays as it was.
    pub async fn discard(self) -> bool {
        if !self.fresh {
            self.pane.end_turn();
            return false;
        }
        match self.pane.close().await {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(%error, session = %self.pane.session_id, "an unused worker pane was not closed");
                false
            }
        }
    }
}

/// Opens the pane of `spec`, or takes the previous attempt's live pane it names. `Err` is how the
/// start ended without a pane to hand the work to.
pub async fn open(launcher: &Arc<PaneLauncher>, spec: WorkerSpec) -> Result<Opened, Start> {
    let (live, live_request) = live_cell(&spec.request_id);
    let (session_id, guard_id, fresh, conversation) = match &spec.reuse {
        Some((session, guard)) => {
            let conversation = match launcher.host().read(session).await {
                Ok(Some(reading)) if reading.agent_alive() => reading.conversation,
                Ok(_) => {
                    return Err(Start::Refused(PaneError::new(
                        PANE_GONE,
                        format!("the pane {session} of the previous attempt has no agent any more"),
                    )))
                }
                Err(error) => return Err(Start::Refused(error)),
            };
            (session.clone(), guard.clone(), false, conversation)
        }
        None => {
            let launch = PaneLaunch {
                launch_request: launch_request(&spec.request_id),
                agent: spec.agent.clone(),
                cwd: spec.cwd.clone(),
                role: spec.role,
                title: spec.title.clone(),
                instructions_file: None,
                mcp_servers: Vec::new(),
                permission: spec.permission,
                env: spec.env.clone(),
                vault: spec.vault,
                memory: spec.memory.clone(),
                args: spec.args.clone(),
                model: spec.model.clone(),
                effort: spec.effort.clone(),
                resume: spec.resume.clone(),
                prompt: None,
            };
            match launch_once(launcher, launch, spec.goal_id.clone(), live_request).await {
                Ok((session, guard)) => (session, guard, true, None),
                Err(LaunchFailure::Refused(error)) => return Err(Start::Refused(error)),
                Err(LaunchFailure::Unknown(why)) => {
                    return Err(Start::Uncertain { pane: None, why });
                }
            }
        }
    };
    let pane = WorkerPane {
        launcher: Arc::clone(launcher),
        session_id,
        guard_id,
        request: spec.request_id.clone(),
        conversation,
        live,
        closed: AtomicBool::new(false),
        waiting: false,
        queued: None,
        dialog_since: None,
        no_end_since: None,
    };
    Ok(Opened { pane, fresh })
}

/// Hands `prompt`, the work's one message, to the pane `opened`.
pub async fn hand(opened: Opened, prompt: &str) -> Start {
    let handed = opened
        .pane
        .launcher
        .host()
        .hand_over(
            &opened.pane.session_id,
            &opened.pane.request,
            prompt,
            opened.pane.conversation.as_deref(),
        )
        .await;
    match handed {
        Handover::Typed => Start::Started(opened.pane),
        Handover::Queued { .. } => {
            let mut pane = opened.pane;
            pane.waiting = true;
            pane.queued = Some((
                pane.request.clone(),
                prompt.to_owned(),
                pane.conversation.clone(),
            ));
            Start::Started(pane)
        }
        Handover::Refused { code, message } => {
            // A pane opened for this work that took nothing is closed; a reused one stays.
            opened.discard().await;
            Start::Refused(PaneError::new(&code, message))
        }
        Handover::Unknown { code, message } => Start::Uncertain {
            pane: Some(opened.pane),
            why: format!("{code}: {message}"),
        },
    }
}

enum LaunchFailure {
    Refused(PaneError),
    Unknown(String),
}

/// One launch request, asked again while the daemon's answer is not known. The checks before the
/// spawn (agent, choice, guard) refuse at once: nothing was started.
async fn launch_once(
    launcher: &Arc<PaneLauncher>,
    launch: PaneLaunch,
    goal_id: Option<String>,
    live_request: LiveRequest,
) -> Result<(String, String), LaunchFailure> {
    let mut last = String::new();
    for attempt in 0..LAUNCH_TRIES {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_secs(1 << attempt)).await;
        }
        match launcher
            .launch(launch.clone(), goal_id.clone(), Arc::clone(&live_request))
            .await
        {
            Ok(launched) => return Ok((launched.pane.session_id, launched.guard_id)),
            Err(error) if refused_agent(&error.code) || error.code == GUARD_UNAVAILABLE => {
                return Err(LaunchFailure::Refused(error));
            }
            Err(error) => last = error.to_string(),
        }
    }
    Err(LaunchFailure::Unknown(format!(
        "{PANE_START_UNCERTAIN}: the pane may have been opened ({last})"
    )))
}

impl WorkerPane {
    /// A pane a previous hub process started for this work. Its guard is adopted with the
    /// returned live request, which names `request` until the work ends here.
    pub fn adopted(
        launcher: Arc<PaneLauncher>,
        session_id: String,
        guard_id: String,
        request: String,
        conversation: Option<String>,
    ) -> (Self, LiveRequest) {
        let (live, live_request) = live_cell(&request);
        let pane = Self {
            launcher,
            session_id,
            guard_id,
            request,
            conversation,
            live,
            closed: AtomicBool::new(false),
            waiting: false,
            queued: None,
            dialog_since: None,
            no_end_since: None,
        };
        (pane, live_request)
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn guard_id(&self) -> &str {
        &self.guard_id
    }

    /// The request id whose result counts now.
    pub fn request(&self) -> &str {
        &self.request
    }

    /// The provider conversation the agent was last read in.
    pub fn conversation(&self) -> Option<&str> {
        self.conversation.as_deref()
    }

    /// Reads the current request's result once: `None` while it runs.
    async fn read_once(&mut self) -> Result<Option<Ended>, PaneError> {
        let host = Arc::clone(self.launcher.host());
        let outcome = host
            .wait_result(&self.session_id, &self.request, WAIT_SLICE)
            .await?;
        match outcome {
            TurnOutcome::PaneGone => {
                return Ok(Some(Ended::Gone(format!(
                    "the pane {} is gone",
                    self.session_id
                ))))
            }
            TurnOutcome::Running => self.no_end_since = None,
            TurnOutcome::Unknown { reason: None } => {
                let now = tokio::time::Instant::now();
                let since = *self.no_end_since.get_or_insert(now);
                if now.duration_since(since) >= NO_END_BOUND {
                    return Ok(Some(Ended::Settled(outcome)));
                }
                // This answer comes at once: the next read waits a slice.
                tokio::time::sleep(WAIT_SLICE / 5).await;
            }
            settled => return Ok(Some(Ended::Settled(settled))),
        }
        let gone = match host.read(&self.session_id).await? {
            None => Some(format!("the pane {} is gone", self.session_id)),
            Some(reading) => {
                if let Some(conversation) = reading.conversation.clone() {
                    self.conversation = Some(conversation);
                }
                if let Some(dialog) = self.start_dialog(&reading).await {
                    return Ok(Some(Ended::StartDialog(dialog)));
                }
                (!reading.agent_alive())
                    .then(|| format!("the agent left the pane {}", self.session_id))
            }
        };
        let Some(why) = gone else {
            return Ok(None);
        };
        // The end may have been recorded between the two reads.
        let outcome = host.turn_result(&self.request).await?;
        Ok(Some(match outcome {
            TurnOutcome::Running | TurnOutcome::PaneGone => Ended::Gone(why),
            settled => Ended::Settled(settled),
        }))
    }

    /// What the agent's own dialog says once it has stood open [`START_DIALOG_BOUND`] while the
    /// daemon's queue still holds the work untyped; `None` before that, and for good once the
    /// agent worked or the queue no longer holds it.
    async fn start_dialog(
        &mut self,
        reading: &super::super::pane_host::PaneReading,
    ) -> Option<String> {
        if reading.activity == super::super::pane_host::PaneActivity::Working {
            self.waiting = false;
        }
        // What the prompt is called says nothing about when it came: maho's "Trust project
        // folder?" reads as an approval. Only the queue tells, below, whether the work was taken.
        if !self.waiting || !reading.prompt_open || !reading.agent_alive() {
            self.dialog_since = None;
            return None;
        }
        let now = tokio::time::Instant::now();
        let since = *self.dialog_since.get_or_insert(now);
        if now.duration_since(since) < START_DIALOG_BOUND {
            return None;
        }
        if !self.still_queued().await {
            // The agent took the work: the dialog is its turn's own.
            self.waiting = false;
            self.dialog_since = None;
            return None;
        }
        // Told once: a follow that goes on waits for the queue to type the work.
        self.waiting = false;
        self.dialog_since = None;
        let question = reading
            .prompt
            .as_ref()
            .map(|prompt| prompt.question.trim().to_owned())
            .filter(|question| !question.is_empty())
            .unwrap_or_else(|| "a question of the agent itself".to_owned());
        Some(format!(
            "{PANE_START_DIALOG}: the agent stood on its own dialog (\"{question}\") in the pane {} for {}s before it took the work, so nothing of it ran; open that pane in Ferryx on this computer to answer it",
            self.session_id,
            START_DIALOG_BOUND.as_secs()
        ))
    }

    /// Whether the daemon's queue still holds the current request untyped: the same message asked
    /// for again is answered with what became of it, and only `Queued` says it was never typed.
    /// Anything else (typed, refused, not known, or a request that was not queued here) is no
    /// proof that the agent never took it.
    async fn still_queued(&self) -> bool {
        let Some((request, text, conversation)) = &self.queued else {
            return false;
        };
        if *request != self.request {
            return false;
        }
        let asked = self
            .launcher
            .host()
            .hand_over(&self.session_id, request, text, conversation.as_deref())
            .await;
        // A row being typed this instant is answered as queued "DISPATCHING": not untyped.
        matches!(asked, Handover::Queued { reason } if reason != "DISPATCHING")
    }

    /// One reading for a caller that also waits on other things: `Ok(None)` while the turn runs,
    /// `Err` once reads failed [`READ_FAILURES`] times in a row (the result is not knowable).
    pub async fn poll(&mut self, failures: &mut u32) -> Result<Option<Ended>, String> {
        match self.read_once().await {
            Ok(None) => {
                *failures = 0;
                // A host that answers "running" at once must not starve the caller's deadline.
                tokio::task::yield_now().await;
                Ok(None)
            }
            Ok(ended) => {
                *failures = 0;
                Ok(ended)
            }
            Err(error) => {
                *failures += 1;
                if *failures >= READ_FAILURES {
                    Err(format!("{PANE_RESULT_UNREADABLE}: {error}"))
                } else {
                    tracing::warn!(%error, session = %self.session_id, "a worker's turn result was not read");
                    // A host that cannot be asked answers at once: the next read waits a slice.
                    tokio::time::sleep(WAIT_SLICE / 5).await;
                    Ok(None)
                }
            }
        }
    }

    /// Follows the current turn to its end. Past `deadline` the turn is interrupted and the pane
    /// left open. `Err` says the result could not be read.
    pub async fn follow(&mut self, deadline: Option<Duration>) -> Result<Ended, String> {
        let until = deadline.map(|deadline| tokio::time::Instant::now() + deadline);
        let mut failures = 0;
        loop {
            let read = match until {
                Some(until) => {
                    tokio::select! {
                        read = self.poll(&mut failures) => Some(read),
                        () = tokio::time::sleep_until(until) => None,
                    }
                }
                None => Some(self.poll(&mut failures).await),
            };
            match read {
                None => {
                    if let Err(error) = self.interrupt().await {
                        tracing::warn!(%error, session = %self.session_id, "a worker past its deadline was not interrupted");
                    }
                    self.end_turn();
                    return Ok(Ended::TimedOut);
                }
                Some(read) => {
                    if let Some(ended) = read? {
                        self.end_turn();
                        return Ok(ended);
                    }
                }
            }
        }
    }

    /// Types `text` into the running turn under `request_id`. Once handed over (typed, queued, or
    /// not known) it is the request whose result counts; the earlier one is returned when the
    /// correction waits for its turn to end, so its own turn still counts.
    pub async fn steer(&mut self, request_id: &str, text: &str) -> (Handover, Option<String>) {
        let handed = self
            .launcher
            .host()
            .steer(
                &self.session_id,
                request_id,
                text,
                self.conversation.as_deref(),
            )
            .await;
        let earlier = match &handed {
            Handover::Refused { .. } => return (handed, None),
            Handover::Queued { .. } => Some(self.request.clone()),
            Handover::Typed | Handover::Unknown { .. } => None,
        };
        self.request = request_id.to_owned();
        *self.live.lock().unwrap_or_else(PoisonError::into_inner) = Some(request_id.to_owned());
        (handed, earlier)
    }

    async fn interrupt(&self) -> Result<(), PaneError> {
        self.launcher
            .host()
            .interrupt(&self.session_id, &format!("{}:stop", self.request))
            .await
    }

    /// No turn of this work is live any more: the guard allows only the owner's rules.
    fn end_turn(&self) {
        *self.live.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// Stops the work: the agent's interrupt, then the pane's exit with what the agent started.
    pub async fn stop(&self) -> Result<(), PaneError> {
        self.end_turn();
        if self.closed.load(Ordering::SeqCst) {
            return Ok(());
        }
        // Keys that could not be sent leave the close to end the work.
        if let Err(error) = self.interrupt().await {
            tracing::warn!(%error, session = %self.session_id, "a worker's interrupt failed; its pane is closed anyway");
        }
        self.end(PaneClose::Stop).await
    }

    /// Closes the pane once the work's result is stored. Closing it again does nothing.
    pub async fn close(&self) -> Result<(), PaneError> {
        self.end(PaneClose::Done).await
    }

    async fn end(&self, how: PaneClose) -> Result<(), PaneError> {
        self.end_turn();
        if self.closed.load(Ordering::SeqCst) {
            return Ok(());
        }
        match how {
            PaneClose::Done => self.launcher.close(&self.session_id).await?,
            PaneClose::Stop => self.launcher.stop(&self.session_id).await?,
        }
        self.closed.store(true, Ordering::SeqCst);
        Ok(())
    }

    /// Leaves the pane open for the owner to read and dismiss.
    pub fn keep(&self) {
        self.end_turn();
    }
}

#[cfg(any(test, feature = "test-support"))]
pub mod agent_panes;
#[cfg(test)]
mod tests;
