//! A supervisor message route over a scripted pane agent, for tests of what the supervisor is
//! asked: each handed message is answered at once by the script, as a pane agent would.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use sqlx::SqlitePool;

use crate::supervisor::core_tools::Registry;
use crate::supervisor::messages::{Messages, SessionDefaults};
use crate::supervisor::pane_host::tests::{launcher, FakeHost, TempDir};
use crate::supervisor::pane_host::TurnOutcome;
use crate::supervisor::pane_session::{PaneSessions, SessionChoice, DEFAULT_AGENT};
use crate::supervisor::pane_tools::{self, PaneTools, PaneWorkTools};
use crate::supervisor::work_router::{WorkScopeKind, WorkToolRouter};
use crate::supervisor::SupervisorRuntime;

/// What the scripted agent answers: `answer: <message>`, `NO_REPLY` to a message holding
/// `SAY_NOTHING`, the text set for a marker, nothing while a marker is held, or a failure.
#[derive(Default)]
pub struct ScriptedPane {
    replies: Mutex<Vec<(String, String)>>,
    held: Mutex<Vec<String>>,
    failing: AtomicBool,
    asked: tokio::sync::Notify,
    host: Arc<FakeHost>,
}

impl ScriptedPane {
    /// Every message handed to the agent, in order.
    pub fn messages(&self) -> Vec<String> {
        self.host.state().handed.iter().map(|(_, _, text)| text.clone()).collect()
    }

    /// A message containing `marker` is answered with `text`.
    pub fn reply(&self, marker: &str, text: &str) {
        self.lock(&self.replies).push((marker.to_owned(), text.to_owned()));
    }

    /// A message containing `marker` stays running.
    pub fn hold(&self, marker: &str) {
        self.lock(&self.held).push(marker.to_owned());
    }

    /// Waits until a message is handed to the agent (one wait per message).
    pub async fn asked(&self) {
        self.asked.notified().await;
    }

    /// Every later message fails.
    pub fn fail_runs(&self) {
        self.failing.store(true, Ordering::SeqCst);
    }

    fn lock<'a, T>(&self, mutex: &'a Mutex<T>) -> std::sync::MutexGuard<'a, T> {
        mutex.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn answer(&self, text: &str) -> Option<TurnOutcome> {
        self.asked.notify_one();
        if self.lock(&self.held).iter().any(|marker| text.contains(marker)) {
            return None;
        }
        if self.failing.load(Ordering::SeqCst) {
            return Some(TurnOutcome::Failed { code: "AGENT_FAILED".to_owned(), message: "the scripted agent failed".to_owned() });
        }
        let reply = self
            .lock(&self.replies)
            .iter()
            .rev()
            .find(|(marker, _)| text.contains(marker.as_str()))
            .map(|(_, reply)| reply.clone());
        let text = match reply {
            Some(reply) => reply,
            None if text.contains("SAY_NOTHING") => "NO_REPLY".to_owned(),
            None => format!("answer: {text}"),
        };
        Some(TurnOutcome::Finished { text, truncated: false, usage: None })
    }
}

/// A running route on `pool` whose pane agent is scripted; dropped with its folders.
pub struct ScriptedRoute {
    pub route: Arc<Messages>,
    pub pane: Arc<ScriptedPane>,
    _dirs: (TempDir, TempDir),
}

pub async fn route(pool: &SqlitePool) -> ScriptedRoute {
    let dir = TempDir::new("scripted-pane");
    let root = TempDir::new("scripted-pane-tools");
    let runtime = SupervisorRuntime::new();
    let registry: &'static Registry = Box::leak(Box::default());
    let mut router = WorkToolRouter::default();
    router.register(
        WorkScopeKind::PaneSession,
        Arc::new(PaneWorkTools::new(pool.clone(), Arc::clone(&runtime))),
    );
    registry.install(Arc::new(router));
    let tools = PaneTools::new(pool.clone(), Arc::clone(&runtime), registry, root.0.clone());
    let (tools, _) = pane_tools::install(tools).await.expect("pane tools");
    let host = Arc::new(FakeHost::default());
    let pane = Arc::new(ScriptedPane { host: Arc::clone(&host), ..ScriptedPane::default() });
    let script = Arc::clone(&pane);
    host.state().scripted = Some(Arc::new(move |text: &str| script.answer(text)));
    let sessions = Arc::new(PaneSessions::new(
        pool.clone(),
        runtime,
        Arc::new(launcher(pool, &dir, host)),
        tools,
        dir.0.clone(),
        "desktop:owner:default".to_owned(),
    ));
    let route = Arc::new(Messages::new(
        pool.clone(),
        sessions,
        None,
        SessionDefaults {
            cwd: std::env::temp_dir().to_string_lossy().into_owned(),
            choice: SessionChoice::agent(DEFAULT_AGENT),
        },
    ));
    crate::running_bot::spawn(Arc::clone(&route).run());
    ScriptedRoute { route, pane, _dirs: (dir, root) }
}
