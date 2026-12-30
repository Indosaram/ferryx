//! Test support for anything that drives panes through [`PaneHost`]: a daemon stand-in, a
//! temporary folder and a launcher over both.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;

use super::*;

/// A daemon stand-in: panes, hand-overs and turn results kept in memory.
#[derive(Default)]
pub struct FakeHost {
    pub inner: Mutex<FakeState>,
    /// Woken when a result is set or a pane goes, for [`PaneHost::wait_result`].
    pub changed: tokio::sync::Notify,
}

#[derive(Default)]
pub struct FakeState {
    pub launches: Vec<PaneLaunch>,
    pub by_request: HashMap<String, String>,
    pub panes: HashMap<String, PaneReading>,
    pub handed: Vec<(String, String, String)>,
    pub steered: Vec<(String, String, String)>,
    pub answers: VecDeque<Handover>,
    pub results: HashMap<String, TurnOutcome>,
    /// What [`PaneHost::later_answers`] names, by the message asked about.
    pub later: HashMap<String, Vec<super::LaterAnswer>>,
    pub interrupts: Vec<(String, String)>,
    /// The prompt answers given, as `(pane, prompt id, answer, request id)`.
    pub prompt_answers: Vec<(String, String, serde_json::Value, String)>,
    pub closed: Vec<String>,
    /// The closes among `closed` that were a stop of the pane's work.
    pub stopped: Vec<String>,
    pub refused_agents: HashSet<String>,
    pub no_read_only: HashSet<String>,
    /// Agents [`PaneHost::check_isolated`] refuses.
    pub not_isolated: HashSet<String>,
    pub failing_launches: usize,
    pub failing_resumes: bool,
    /// What [`PaneHost::agents`] lists.
    pub agents: Vec<HarnessInfo>,
    /// The sign-in variables per `(agent, account)`; any other pair is refused.
    pub accounts: HashMap<(String, String), Vec<(String, String)>>,
    /// Answers each handed message at once with what it returns; `None` leaves it running.
    pub scripted: Option<Script>,
    /// The agent goes on working after its interrupt key: the turn does not end by it.
    pub interrupt_ignored: bool,
    /// The interrupt call itself fails (a control conflict, a menu the observer cannot read).
    pub interrupt_fails: bool,
    /// The open question changes just before an answer reaches it, so the answer is refused.
    pub prompt_changes_on_answer: bool,
    /// The messages the daemon's queue held, by request id. The same message handed again is
    /// answered with what became of it and not queued twice, as the real queue does
    /// ([`FakeHost::type_queued`] types a queued one).
    pub queue: HashMap<String, (String, Handover)>,
}

/// A scripted pane agent: the outcome of one handed message's text.
pub type Script = Arc<dyn Fn(&str) -> Option<TurnOutcome> + Send + Sync>;

impl FakeHost {
    pub fn state(&self) -> std::sync::MutexGuard<'_, FakeState> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Replaces what reading `pane` answers; `None` makes it gone.
    pub fn set_reading(&self, pane: &str, reading: Option<PaneReading>) {
        let mut state = self.state();
        match reading {
            Some(reading) => state.panes.insert(pane.to_owned(), reading),
            None => state.panes.remove(pane),
        };
        drop(state);
        self.changed.notify_waiters();
    }

    /// Settles (or sets) the result of the message `request_id`.
    pub fn set_result(&self, request_id: &str, outcome: TurnOutcome) {
        self.state().results.insert(request_id.to_owned(), outcome);
        self.changed.notify_waiters();
    }

    pub fn live_reading(conversation: Option<&str>) -> PaneReading {
        PaneReading {
            running: true,
            agent_present: Some(true),
            agent: Some("maho".to_owned()),
            activity: PaneActivity::Idle,
            conversation: conversation.map(str::to_owned),
            prompt_open: false,
            prompt_id: None,
            prompt: None,
            compaction: None,
        }
    }

    fn answer(&self, kind: &str, session_id: &str, request_id: &str, text: &str) -> Handover {
        let mut state = self.state();
        if !state.panes.contains_key(session_id) {
            return Handover::Refused {
                code: "PANE_GONE".to_owned(),
                message: "no such pane".to_owned(),
            };
        }
        if kind == "hand" {
            if let Some((held, outcome)) = state.queue.get(request_id) {
                if held == text {
                    return outcome.clone();
                }
            }
        }
        let entry = (
            session_id.to_owned(),
            request_id.to_owned(),
            text.to_owned(),
        );
        if kind == "steer" {
            state.steered.push(entry);
        } else {
            state.handed.push(entry);
        }
        if let Some(outcome) = state.scripted.clone().and_then(|script| script(text)) {
            state.results.insert(request_id.to_owned(), outcome);
            self.changed.notify_waiters();
        }
        let outcome = state.answers.pop_front().unwrap_or(Handover::Typed);
        // Only a held message stays in the queue under its id; a refused one typed nothing and
        // is taken anew when offered again.
        if kind == "hand" && matches!(outcome, Handover::Queued { .. }) {
            state
                .queue
                .insert(request_id.to_owned(), (text.to_owned(), outcome.clone()));
        }
        outcome
    }

    /// The daemon's queue types the message it held under `request_id`.
    pub fn type_queued(&self, request_id: &str) {
        if let Some((_, outcome)) = self.state().queue.get_mut(request_id) {
            *outcome = Handover::Typed;
        }
    }
}

#[async_trait]
impl PaneHost for FakeHost {
    fn check_agent(
        &self,
        agent: &str,
        _model: Option<&str>,
        _effort: Option<&str>,
    ) -> Result<(), PaneError> {
        if self.state().refused_agents.contains(agent) {
            return Err(PaneError::new(
                AGENT_UNSUPPORTED,
                format!("{agent} gives no turn-end signal"),
            ));
        }
        Ok(())
    }

    fn check_read_only(&self, agent: &str) -> Result<(), PaneError> {
        if self.state().no_read_only.contains(agent) {
            return Err(PaneError::new(
                AGENT_UNSUPPORTED,
                format!("{agent} has no proven read-only launch"),
            ));
        }
        Ok(())
    }

    fn check_isolated(&self, agent: &str, with_tools: bool) -> Result<(), PaneError> {
        if self.state().not_isolated.contains(agent) {
            return Err(PaneError::new(
                AGENT_UNSUPPORTED,
                super::isolation_refusal(agent, with_tools),
            ));
        }
        Ok(())
    }

    async fn agents(&self) -> Result<Vec<HarnessInfo>, PaneError> {
        Ok(self.state().agents.clone())
    }

    async fn account_env(
        &self,
        agent: &str,
        account: &str,
    ) -> Result<Vec<(String, String)>, PaneError> {
        self.state()
            .accounts
            .get(&(agent.to_owned(), account.to_owned()))
            .cloned()
            .ok_or_else(|| {
                PaneError::new(
                    AGENT_UNSUPPORTED,
                    format!("{agent} has no enabled account {account}"),
                )
            })
    }

    async fn launch(&self, launch: &PaneLaunch) -> Result<LaunchedPane, PaneError> {
        let mut state = self.state();
        state.launches.push(launch.clone());
        if let Some(pane) = state.by_request.get(&launch.launch_request) {
            return Ok(LaunchedPane {
                session_id: pane.clone(),
                agent: launch.agent.clone(),
            });
        }
        if state.failing_launches > 0 {
            state.failing_launches -= 1;
            return Err(PaneError::new(
                PANE_HOST_FAILED,
                "the daemon did not answer",
            ));
        }
        if launch.resume.is_some() && state.failing_resumes {
            return Err(PaneError::new(PANE_HOST_FAILED, "the conversation is gone"));
        }
        let pane = format!("pane-{}", state.launches.len());
        state
            .by_request
            .insert(launch.launch_request.clone(), pane.clone());
        let conversation = launch
            .resume
            .clone()
            .unwrap_or_else(|| format!("conversation-{pane}"));
        state
            .panes
            .insert(pane.clone(), Self::live_reading(Some(&conversation)));
        Ok(LaunchedPane {
            session_id: pane,
            agent: launch.agent.clone(),
        })
    }

    async fn read(&self, session_id: &str) -> Result<Option<PaneReading>, PaneError> {
        Ok(self.state().panes.get(session_id).cloned())
    }

    async fn hand_over(
        &self,
        session_id: &str,
        request_id: &str,
        text: &str,
        _conversation: Option<&str>,
    ) -> Handover {
        self.answer("hand", session_id, request_id, text)
    }

    async fn steer(
        &self,
        session_id: &str,
        request_id: &str,
        text: &str,
        _conversation: Option<&str>,
    ) -> Handover {
        self.answer("steer", session_id, request_id, text)
    }

    async fn turn_result(&self, request_id: &str) -> Result<TurnOutcome, PaneError> {
        Ok(self
            .state()
            .results
            .get(request_id)
            .cloned()
            .unwrap_or(TurnOutcome::Running))
    }

    async fn later_answers(&self, request_id: &str) -> Result<Vec<super::LaterAnswer>, PaneError> {
        Ok(self
            .state()
            .later
            .get(request_id)
            .cloned()
            .unwrap_or_default())
    }

    async fn wait_result(
        &self,
        session_id: &str,
        request_id: &str,
        timeout: std::time::Duration,
    ) -> Result<TurnOutcome, PaneError> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            // Registered before the state is read, so a change in between is not missed.
            changed.as_mut().enable();
            {
                let state = self.state();
                if let Some(outcome) = state.results.get(request_id) {
                    return Ok(outcome.clone());
                }
                if !state.panes.contains_key(session_id) {
                    return Ok(TurnOutcome::PaneGone);
                }
            }
            if tokio::time::timeout_at(deadline, changed).await.is_err() {
                return Ok(TurnOutcome::Running);
            }
        }
    }

    /// Records the answer and closes the prompt, as the agent does once it is answered.
    async fn answer(
        &self,
        session_id: &str,
        prompt: &crate::supervisor::pane_prompt::OpenPrompt,
        answer: serde_json::Value,
        request_id: &str,
    ) -> Result<(), PaneError> {
        let mut state = self.state();
        if state.prompt_changes_on_answer {
            // The agent replaced its question between the read and the answer.
            if let Some(open) = state
                .panes
                .get_mut(session_id)
                .and_then(|reading| reading.prompt.as_mut())
            {
                open.id = format!("{}-next", open.id);
            }
        }
        let reading = state
            .panes
            .get_mut(session_id)
            .filter(|reading| reading.prompt.as_ref().map(|open| &open.id) == Some(&prompt.id))
            .ok_or_else(|| PaneError::new("PROMPT_GONE", "that prompt is no longer open"))?;
        reading.prompt = None;
        reading.prompt_open = false;
        reading.prompt_id = None;
        state.prompt_answers.push((
            session_id.to_owned(),
            prompt.id.clone(),
            answer,
            request_id.to_owned(),
        ));
        Ok(())
    }

    async fn interrupt(&self, session_id: &str, request_id: &str) -> Result<(), PaneError> {
        let mut state = self.state();
        state
            .interrupts
            .push((session_id.to_owned(), request_id.to_owned()));
        if state.interrupt_fails {
            return Err(PaneError::new(
                "CONTROL_CONFLICT",
                "the pane refused the stop",
            ));
        }
        if !state.interrupt_ignored {
            state
                .results
                .insert(request_id.to_owned(), TurnOutcome::Stopped);
        }
        drop(state);
        self.changed.notify_waiters();
        Ok(())
    }

    async fn close(&self, session_id: &str, how: PaneClose) -> Result<(), PaneError> {
        let mut state = self.state();
        state.panes.remove(session_id);
        state.closed.push(session_id.to_owned());
        if how == PaneClose::Stop {
            state.stopped.push(session_id.to_owned());
        }
        drop(state);
        self.changed.notify_waiters();
        Ok(())
    }
}

pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("{name}-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&path).expect("temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.0) {
            if error.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(%error, "a test folder was not removed");
            }
        }
    }
}

/// Serves a hub control socket for this test process, once, and names it to the command guard,
/// as the hub daemon does before it launches panes: without one every pane launch is refused with
/// `GUARD_UNAVAILABLE`. It accepts and drops every connection; no command is decided here.
pub fn serve_test_control() {
    static SERVED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    SERVED.get_or_init(|| {
        let socket = test_control_dir().join("c.sock");
        accept_test_control(&socket);
        crate::supervisor::command_guard::set_control(socket, std::env::current_exe());
    });
}

/// What every test control folder's name starts with; the process id follows.
const TEST_CONTROL_PREFIX: &str = "fxg-";

/// This test process's own short folder for its control socket. A socket address holds 104 bytes
/// on macOS and 108 on Linux, too few for a path under macOS's temporary folder, so it lies right
/// under `/tmp`; one folder per process keeps parallel test processes apart, and the folders of
/// processes that ended are removed first, so none is left behind for long.
#[cfg(unix)]
fn test_control_dir() -> std::path::PathBuf {
    let root = std::path::Path::new("/tmp");
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(pid) = name
                .to_str()
                .and_then(|name| name.strip_prefix(TEST_CONTROL_PREFIX))
                .and_then(|pid| pid.parse::<libc::pid_t>().ok())
            else {
                continue;
            };
            // SAFETY: signal 0 only asks whether the process exists.
            let gone = unsafe { libc::kill(pid, 0) } != 0
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
            if gone {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }
    let dir = root.join(format!("{TEST_CONTROL_PREFIX}{}", std::process::id()));
    // A folder of an earlier process that had this id.
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("the test control socket's folder");
    dir
}

/// On Windows the socket is a named pipe, whose name has room.
#[cfg(windows)]
fn test_control_dir() -> std::path::PathBuf {
    std::env::temp_dir().join(format!("{TEST_CONTROL_PREFIX}{}", std::process::id()))
}

#[cfg(unix)]
fn accept_test_control(socket: &std::path::Path) {
    let listener = std::os::unix::net::UnixListener::bind(socket).expect("test control socket");
    std::thread::spawn(crate::running_bot::carry_blocking(move || {
        for stream in listener.incoming() {
            drop(stream);
        }
    }));
}

#[cfg(windows)]
fn accept_test_control(socket: &std::path::Path) {
    use crate::supervisor::command_guard::windows::ControlPipe;
    let pipe = ControlPipe::new(socket).expect("test control pipe");
    let (ready, bound) = std::sync::mpsc::channel();
    std::thread::spawn(crate::running_bot::carry_blocking(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test control runtime");
        runtime.block_on(async move {
            let mut server = pipe.instance(true).expect("test control pipe instance");
            ready.send(()).expect("test control ready");
            loop {
                if server.connect().await.is_err() {
                    continue;
                }
                let next = pipe.instance(false).expect("test control pipe instance");
                drop(std::mem::replace(&mut server, next));
            }
        });
    }));
    bound.recv().expect("test control pipe bound");
}

pub fn launcher(pool: &SqlitePool, dir: &TempDir, host: Arc<FakeHost>) -> PaneLauncher {
    serve_test_control();
    PaneLauncher::new(
        host,
        GuardContext {
            pool: pool.clone(),
            state_dir: dir.0.clone(),
            search_path: std::env::join_paths([dir.0.join("bin")]).expect("path"),
        },
    )
}

pub fn plain_launch(request: &str) -> PaneLaunch {
    PaneLaunch {
        launch_request: request.to_owned(),
        agent: "maho".to_owned(),
        cwd: std::env::temp_dir().to_string_lossy().into_owned(),
        role: PaneRole::Worker,
        title: "worker".to_owned(),
        instructions_file: None,
        mcp_servers: Vec::new(),
        permission: Some(PanePermission::Auto),
        env: BTreeMap::from([("WORKER".to_owned(), "1".to_owned())]),
        vault: false,
        memory: AgentMemory::Folder,
        args: Vec::new(),
        model: None,
        effort: None,
        resume: None,
        prompt: None,
    }
}

#[cfg(test)]
mod cases {
    use super::*;

    fn no_turn() -> LiveRequest {
        Arc::new(|| None)
    }

    #[tokio::test]
    async fn a_launch_puts_the_guard_first_on_path_and_keeps_the_agent_env() {
        let pool = crate::storage::memory().await.unwrap();
        let dir = TempDir::new("pane-host");
        let host = Arc::new(FakeHost::default());
        let launcher = launcher(&pool, &dir, Arc::clone(&host));

        let launched = launcher
            .launch(plain_launch("spawn-1"), None, no_turn())
            .await
            .unwrap();

        let sent = host.state().launches[0].clone();
        let path = sent.env.get("PATH").expect("PATH is set");
        let first = std::env::split_paths(path).next().expect("one entry");
        assert_ne!(
            first,
            dir.0.join("bin"),
            "the guard's shims come before the agent's PATH"
        );
        assert!(std::env::split_paths(path).any(|entry| entry == dir.0.join("bin")));
        assert_eq!(sent.env.get("WORKER").map(String::as_str), Some("1"));
        assert!(
            launched.guard_id.starts_with("pane-"),
            "a pane without a goal gets a free guard id"
        );
    }

    #[tokio::test]
    async fn an_agent_without_a_turn_end_signal_is_refused_before_any_guard_or_pane() {
        let pool = crate::storage::memory().await.unwrap();
        let dir = TempDir::new("pane-host");
        let host = Arc::new(FakeHost::default());
        host.state().refused_agents.insert("maho".to_owned());
        let launcher = launcher(&pool, &dir, Arc::clone(&host));

        let refused = launcher
            .launch(plain_launch("spawn-1"), None, no_turn())
            .await
            .unwrap_err();

        assert_eq!(refused.code, AGENT_UNSUPPORTED);
        assert!(host.state().launches.is_empty());
    }

    #[tokio::test]
    async fn a_failed_launch_drops_its_guard() {
        let pool = crate::storage::memory().await.unwrap();
        let dir = TempDir::new("pane-host");
        let host = Arc::new(FakeHost::default());
        host.state().failing_launches = 1;
        let launcher = launcher(&pool, &dir, Arc::clone(&host));

        let failed = launcher
            .launch(plain_launch("spawn-1"), None, no_turn())
            .await
            .unwrap_err();

        assert_eq!(failed.code, PANE_HOST_FAILED);
        assert!(
            launcher.lock().is_empty(),
            "nothing is guarded for a pane that never started"
        );
        assert!(launcher.renew_all().await.is_empty());
    }

    #[tokio::test]
    async fn a_repeated_spawn_request_returns_the_same_pane() {
        let pool = crate::storage::memory().await.unwrap();
        let dir = TempDir::new("pane-host");
        let host = Arc::new(FakeHost::default());
        let launcher = launcher(&pool, &dir, Arc::clone(&host));

        let first = launcher
            .launch(plain_launch("spawn-1"), None, no_turn())
            .await
            .unwrap();
        let again = launcher
            .launch(plain_launch("spawn-1"), None, no_turn())
            .await
            .unwrap();

        assert_eq!(first.pane.session_id, again.pane.session_id);
        assert_eq!(host.state().panes.len(), 1);
    }

    #[tokio::test]
    async fn closing_a_pane_ends_its_guard_and_renewal_keeps_live_ones() {
        let pool = crate::storage::memory().await.unwrap();
        let dir = TempDir::new("pane-host");
        let host = Arc::new(FakeHost::default());
        let launcher = launcher(&pool, &dir, Arc::clone(&host));
        let kept = launcher
            .launch(plain_launch("spawn-1"), None, no_turn())
            .await
            .unwrap();
        let closed = launcher
            .launch(plain_launch("spawn-2"), None, no_turn())
            .await
            .unwrap();

        launcher.close(&closed.pane.session_id).await.unwrap();

        assert!(launcher.renew_all().await.is_empty());
        let held: Vec<String> = launcher.lock().keys().cloned().collect();
        assert_eq!(held, vec![kept.pane.session_id.clone()]);
        assert!(
            guard::renew(&closed.guard_id, launcher.spec("/", None, no_turn()))
                .await
                .is_none(),
            "the closed pane's guard is gone for good"
        );
    }

    #[tokio::test]
    async fn a_sessions_memory_is_its_own_and_the_owners_is_one_named_identity() {
        let pool = crate::storage::memory().await.unwrap();
        let dir = TempDir::new("pane-host");
        let host = Arc::new(FakeHost::default());
        let launcher = launcher(&pool, &dir, Arc::clone(&host));
        let with = |request: &str, memory: AgentMemory| PaneLaunch {
            memory,
            ..plain_launch(request)
        };

        for (request, memory) in [
            ("spawn-a", AgentMemory::Session("channel:a".to_owned())),
            ("spawn-b", AgentMemory::Session("channel:b".to_owned())),
            ("spawn-o", AgentMemory::Owner),
            ("spawn-f", AgentMemory::Folder),
        ] {
            launcher
                .launch(with(request, memory), None, no_turn())
                .await
                .unwrap();
        }

        let launches = host.state().launches.clone();
        let root = |index: usize| launches[index].env.get("MAHO_MEMORY_HOME").cloned();
        assert!(root(0).is_some() && root(1).is_some());
        assert_ne!(root(0), root(1), "two sessions never share a memory");
        assert_eq!(root(2), None, "the owner keeps his own memory root");
        let config = std::path::Path::new(&launches[2].cwd)
            .join(".omo")
            .join("omo.jsonc");
        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(config).unwrap()).unwrap();
        assert_eq!(written["memory"]["agent"], OWNER_MEMORY_AGENT);
        assert_eq!(root(3), None);
        assert_eq!(
            launches[3].cwd,
            plain_launch("x").cwd,
            "a folder agent runs where it is"
        );
    }

    #[tokio::test]
    async fn an_agent_whose_memory_cannot_be_bound_runs_only_as_a_folder_agent() {
        let pool = crate::storage::memory().await.unwrap();
        let dir = TempDir::new("pane-host");
        let host = Arc::new(FakeHost::default());
        let launcher = launcher(&pool, &dir, Arc::clone(&host));
        let claude = |request: &str, memory: AgentMemory| PaneLaunch {
            agent: "claude".to_owned(),
            memory,
            ..plain_launch(request)
        };

        let refused = launcher
            .launch(claude("spawn-1", AgentMemory::Off), None, no_turn())
            .await
            .unwrap_err();
        launcher
            .launch(claude("spawn-2", AgentMemory::Folder), None, no_turn())
            .await
            .unwrap();

        assert_eq!(refused.code, AGENT_UNSUPPORTED);
        assert_eq!(host.state().launches.len(), 1);
    }
}
