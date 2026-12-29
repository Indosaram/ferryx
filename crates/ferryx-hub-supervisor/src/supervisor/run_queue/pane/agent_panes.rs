//! For tests: a pane host whose panes run each handed-over message as one run of an
//! [`AgentHost`], so the scripted harness hosts of the run queue and review tests drive worker
//! panes. A run's end becomes the message's turn result; a question it asks stays open in the
//! pane, and the turn stays running, as an agent in a real pane waits for its person.
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;

use super::super::super::orchestration::{AgentHost, HarnessInfo, RunEnd, RunEvent, RunRequest};
use super::super::super::pane_host::{
    Handover, LaunchedPane, PaneActivity, PaneError, PaneHost, PaneLaunch, PaneReading, TurnOutcome,
};

#[derive(Default)]
struct State {
    launches: Vec<PaneLaunch>,
    by_request: HashMap<String, String>,
    panes: HashMap<String, Pane>,
    results: HashMap<String, TurnOutcome>,
    /// A request steered into a pane's running turn, with that pane: its result is the turn's.
    steered: HashMap<String, String>,
    interrupts: Vec<(String, String)>,
    closed: Vec<String>,
    lose_handovers: usize,
    /// Every launch is refused with this code while set.
    refuse_launches: Option<String>,
}

impl State {
    /// The result of `request_id`; a request steered into a running turn has that turn's.
    fn result(&self, request_id: &str) -> Option<TurnOutcome> {
        match self.steered.get(request_id) {
            Some(session_id) => self.results.get(&format!("turn:{session_id}")),
            None => self.results.get(request_id),
        }
        .cloned()
    }
}

struct Pane {
    launch: PaneLaunch,
    thread: Option<String>,
    prompt_open: bool,
}

/// Panes over `host`.
pub struct AgentPanes {
    host: Arc<dyn AgentHost>,
    state: Arc<Mutex<State>>,
    settled: Arc<tokio::sync::Notify>,
}

impl AgentPanes {
    pub fn new(host: Arc<dyn AgentHost>) -> Self {
        Self {
            host,
            state: Arc::default(),
            settled: Arc::default(),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Every launch asked for, in order.
    pub fn launches(&self) -> Vec<PaneLaunch> {
        self.state().launches.clone()
    }

    /// Every interrupt as (pane, request id).
    pub fn interrupts(&self) -> Vec<(String, String)> {
        self.state().interrupts.clone()
    }

    /// Every pane closed.
    pub fn closed(&self) -> Vec<String> {
        self.state().closed.clone()
    }

    /// The next `count` hand-overs reach the pane, but their answer is lost.
    pub fn lose_handovers(&self, count: usize) {
        self.state().lose_handovers = count;
    }

    /// Refuses every launch with `code` (as the launcher does without a command guard, say) until
    /// called with `None`.
    pub fn refuse_launches(&self, code: Option<&str>) {
        self.state().refuse_launches = code.map(str::to_owned);
    }

    /// Ends the pane as if its process exited.
    pub fn exit(&self, session_id: &str) {
        self.state().panes.remove(session_id);
        self.settled.notify_waiters();
    }

    fn follow(
        &self,
        session_id: String,
        request_id: String,
        mut events: tokio::sync::mpsc::Receiver<RunEvent>,
    ) {
        let state = Arc::clone(&self.state);
        let settled = Arc::clone(&self.settled);
        crate::running_bot::spawn(async move {
            let mut usage = None;
            let outcome = loop {
                let Some(event) = events.recv().await else {
                    break TurnOutcome::Unknown {
                        reason: Some("the run ended without a result".to_owned()),
                    };
                };
                let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
                match event {
                    RunEvent::Started { thread } => {
                        if let Some(pane) = state.panes.get_mut(&session_id) {
                            pane.thread = Some(thread);
                        }
                    }
                    RunEvent::NeedsAnswer { .. } => {
                        if let Some(pane) = state.panes.get_mut(&session_id) {
                            pane.prompt_open = true;
                        }
                    }
                    RunEvent::Usage { tokens } => usage = Some(usage.unwrap_or(0) + tokens),
                    RunEvent::Ended(RunEnd::Succeeded { response }) => {
                        break TurnOutcome::Finished {
                            text: response,
                            truncated: false,
                            usage,
                        }
                    }
                    RunEvent::Ended(RunEnd::Failed { code, message }) => {
                        break TurnOutcome::Failed { code, message }
                    }
                    RunEvent::Ended(RunEnd::Stopped) => break TurnOutcome::Stopped,
                    RunEvent::Text(_) | RunEvent::Tool { .. } => {}
                }
            };
            let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
            state
                .results
                .insert(format!("turn:{session_id}"), outcome.clone());
            state.results.entry(request_id).or_insert(outcome);
            drop(state);
            settled.notify_waiters();
        });
    }
}

#[async_trait]
impl PaneHost for AgentPanes {
    fn check_agent(
        &self,
        _agent: &str,
        _model: Option<&str>,
        _effort: Option<&str>,
    ) -> Result<(), PaneError> {
        Ok(())
    }

    fn check_read_only(&self, _agent: &str) -> Result<(), PaneError> {
        Ok(())
    }

    /// The scripted host's harnesses stand for the installed agents.
    async fn agents(&self) -> Result<Vec<HarnessInfo>, PaneError> {
        self.host
            .harnesses()
            .await
            .map_err(|error| PaneError::new("AGENTS_UNLISTED", error.to_string()))
    }

    async fn account_env(
        &self,
        agent: &str,
        account: &str,
    ) -> Result<Vec<(String, String)>, PaneError> {
        self.host
            .account_env(agent, account)
            .await
            .map_err(|error| PaneError::new("ACCOUNT_REFUSED", error.to_string()))
    }

    async fn launch(&self, launch: &PaneLaunch) -> Result<LaunchedPane, PaneError> {
        let mut state = self.state();
        state.launches.push(launch.clone());
        if let Some(code) = &state.refuse_launches {
            return Err(PaneError::new(code, "the launch was refused"));
        }
        if let Some(pane) = state.by_request.get(&launch.launch_request) {
            return Ok(LaunchedPane {
                session_id: pane.clone(),
                agent: launch.agent.clone(),
            });
        }
        let session_id = format!("pane-{}", state.launches.len());
        state
            .by_request
            .insert(launch.launch_request.clone(), session_id.clone());
        state.panes.insert(
            session_id.clone(),
            Pane {
                launch: launch.clone(),
                thread: launch.resume.clone(),
                prompt_open: false,
            },
        );
        Ok(LaunchedPane {
            session_id,
            agent: launch.agent.clone(),
        })
    }

    async fn read(&self, session_id: &str) -> Result<Option<PaneReading>, PaneError> {
        Ok(self.state().panes.get(session_id).map(|pane| PaneReading {
            running: true,
            agent_present: Some(true),
            agent: Some(pane.launch.agent.clone()),
            activity: if pane.prompt_open {
                PaneActivity::Blocked
            } else {
                PaneActivity::Idle
            },
            conversation: pane.thread.clone(),
            prompt_open: pane.prompt_open,
            prompt_id: None,
            compaction: None,
        }))
    }

    async fn hand_over(
        &self,
        session_id: &str,
        request_id: &str,
        text: &str,
        conversation: Option<&str>,
    ) -> Handover {
        let request = {
            let mut state = self.state();
            if state.lose_handovers > 0 {
                state.lose_handovers -= 1;
                return Handover::Unknown {
                    code: "PANE_HOST_FAILED".to_owned(),
                    message: "the daemon did not answer".to_owned(),
                };
            }
            let Some(pane) = state.panes.get(session_id) else {
                return Handover::Refused {
                    code: "PANE_GONE".to_owned(),
                    message: format!("no pane {session_id}"),
                };
            };
            RunRequest {
                run_id: request_id.to_owned(),
                harness_id: pane.launch.agent.clone(),
                model: pane.launch.model.clone(),
                cwd: pane.launch.cwd.clone(),
                prompt: text.to_owned(),
                thread: conversation
                    .map(str::to_owned)
                    .or_else(|| pane.thread.clone()),
                image_paths: Vec::new(),
                env: pane
                    .launch
                    .env
                    .iter()
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect(),
                permission: None,
                effort: pane.launch.effort.clone(),
                vault_access: pane.launch.vault,
            }
        };
        match self.host.run(request).await {
            Ok(events) => {
                self.follow(session_id.to_owned(), request_id.to_owned(), events);
                Handover::Typed
            }
            Err(error) => Handover::Refused {
                code: "RUN_REFUSED".to_owned(),
                message: error.to_string(),
            },
        }
    }

    async fn steer(
        &self,
        session_id: &str,
        request_id: &str,
        text: &str,
        _conversation: Option<&str>,
    ) -> Handover {
        let thread = self
            .state()
            .panes
            .get(session_id)
            .map(|pane| pane.thread.clone().unwrap_or_else(|| session_id.to_owned()));
        let Some(thread) = thread else {
            return Handover::Refused {
                code: "PANE_GONE".to_owned(),
                message: format!("no pane {session_id}"),
            };
        };
        match self.host.steer(&thread, text).await {
            Ok(()) => {
                let mut state = self.state();
                // The running turn's result is still to come; an earlier turn's is not it.
                state.results.remove(&format!("turn:{session_id}"));
                state
                    .steered
                    .insert(request_id.to_owned(), session_id.to_owned());
                Handover::Typed
            }
            Err(error) => Handover::Refused {
                code: "STEER_REFUSED".to_owned(),
                message: error.to_string(),
            },
        }
    }

    async fn turn_result(&self, request_id: &str) -> Result<TurnOutcome, PaneError> {
        Ok(self
            .state()
            .result(request_id)
            .unwrap_or(TurnOutcome::Running))
    }

    async fn wait_result(
        &self,
        session_id: &str,
        request_id: &str,
        timeout: Duration,
    ) -> Result<TurnOutcome, PaneError> {
        let settled = self.settled.notified();
        tokio::pin!(settled);
        settled.as_mut().enable();
        {
            let state = self.state();
            if let Some(outcome) = state.result(request_id) {
                return Ok(outcome);
            }
            if !state.panes.contains_key(session_id) {
                return Ok(TurnOutcome::PaneGone);
            }
        }
        if tokio::time::timeout(timeout, settled).await.is_err() {
            return Ok(TurnOutcome::Running);
        }
        let state = self.state();
        Ok(match state.result(request_id) {
            Some(outcome) => outcome,
            None if !state.panes.contains_key(session_id) => TurnOutcome::PaneGone,
            None => TurnOutcome::Running,
        })
    }

    async fn interrupt(&self, session_id: &str, request_id: &str) -> Result<(), PaneError> {
        let thread = {
            let mut state = self.state();
            state
                .interrupts
                .push((session_id.to_owned(), request_id.to_owned()));
            state
                .panes
                .get(session_id)
                .and_then(|pane| pane.thread.clone())
        };
        if let Some(thread) = thread {
            self.host
                .stop(&thread)
                .await
                .map_err(|error| PaneError::new("INTERRUPT_FAILED", error.to_string()))?;
        }
        Ok(())
    }

    async fn close(&self, session_id: &str) -> Result<(), PaneError> {
        let thread = {
            let mut state = self.state();
            state.closed.push(session_id.to_owned());
            state.panes.remove(session_id).and_then(|pane| pane.thread)
        };
        self.settled.notify_waiters();
        if let Some(thread) = thread {
            self.host
                .close(&thread)
                .await
                .map_err(|error| PaneError::new("CLOSE_FAILED", error.to_string()))?;
        }
        Ok(())
    }
}

/// Serves a hub control socket in `dir` for this test process and names it to the command
/// guard, as the hub daemon does before it launches panes: without one every pane launch is
/// refused with `GUARD_UNAVAILABLE`. It only accepts connections; no test runs a guarded command.
pub fn serve_control(dir: &std::path::Path) {
    use super::super::super::command_guard;
    std::fs::create_dir_all(dir).expect("the control socket's folder");
    let socket = dir.join("c.sock");
    // A fixture that builds its workers more than once serves the same socket: the first
    // listener keeps answering.
    #[cfg(unix)]
    match std::os::unix::net::UnixListener::bind(&socket) {
        Ok(listener) => {
            std::thread::spawn(crate::running_bot::carry_blocking(move || {
                for connection in listener.incoming() {
                    drop(connection);
                }
            }));
        }
        Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {}
        Err(error) => panic!("a test control socket: {error}"),
    }
    #[cfg(windows)]
    {
        let pipe = command_guard::windows::ControlPipe::new(&socket).expect("a test control pipe");
        // The first instance of an existing pipe is refused: that pipe already answers.
        if let Ok(mut server) = pipe.instance(true) {
            crate::running_bot::spawn(async move {
                while server.connect().await.is_ok() {
                    match pipe.instance(false) {
                        Ok(next) => server = next,
                        Err(_) => break,
                    }
                }
            });
        }
    }
    command_guard::set_control(socket, std::env::current_exe());
}

/// [`super::super::Workers`] over `host`, whose panes run on [`AgentPanes`] with guards in
/// `state_dir`, under a control socket there ([`serve_control`]).
pub fn workers(
    host: Arc<dyn AgentHost>,
    pool: &sqlx::SqlitePool,
    state_dir: &std::path::Path,
) -> (super::super::Workers, Arc<AgentPanes>) {
    serve_control(state_dir);
    let panes = Arc::new(AgentPanes::new(host));
    let launcher = super::super::super::pane_host::PaneLauncher::new(
        Arc::clone(&panes) as Arc<dyn PaneHost>,
        super::super::super::pane_host::GuardContext {
            pool: pool.clone(),
            state_dir: state_dir.to_path_buf(),
            search_path: std::env::var_os("PATH").unwrap_or_default(),
        },
    );
    let workers = super::super::Workers::default().with_panes(Arc::new(launcher));
    (workers, panes)
}
