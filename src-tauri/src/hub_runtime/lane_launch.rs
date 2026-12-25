//! The daemon side of a supervisor lane launch: the host readings its resource admission
//! checks ([`DaemonResourceProbe`]), and what happens to a new lane pane before the hub may
//! send it a brief ([`settle_new_pane`]):
//!
//! - **Trust handshake.** Claude Code opens a folder it was never told to trust on its trust
//!   dialog ("Quick safety check ... ❯ No, exit / Yes, I trust this folder"). When the hub's
//!   rule allows it ([`ferryx_hub::supervisor::lane_launch::auto_trust`]: the hub's own
//!   worktree of a repository the owner already trusts), the launcher waits, bounded, for the
//!   observer to read exactly this pane as blocked on that dialog, checks that the dialog names
//!   exactly that worktree, answers "Yes, I trust this folder" through the ordinary prompt
//!   answer (which re-reads the screen revision before it types), and waits for the idle
//!   composer. Any mismatch types nothing and holds the goal with the reason. Claude Code's
//!   own trust store (`~/.claude.json`) is only read, never written: a running Claude Code
//!   rewrites that whole file, so a write from here could be lost or clobber its own.
//!   codex gets the same handshake for its own dialog ("> You are in <dir> ... Do you trust
//!   the contents of this directory? ... 1. Yes, continue", the codex `trust_directory` rule),
//!   with its own trust store (`~/.codex/config.toml`, `[projects."<dir>"] trust_level =
//!   "trusted"`, read only). Every other agent gets none.
//! - **Model readback.** With a pinned lane model the agent starts with its `--model` flag and
//!   must report that same model in its own SessionStart hook
//!   ([`crate::agent_control::model_readback`]) within the start window; otherwise the brief
//!   is not sent.
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ferryx_hub::agent_control::LaneLaunch;
use ferryx_hub::supervisor::lane_admission::{HostReadings, ResourceProbe};
use ferryx_hub::supervisor::lane_launch as rules;
use serde_json::Value;

use crate::agent_control::{AgentControlOp, AgentControlState};
use crate::remote::RemoteGatewayState;

/// How long a new lane pane may take to show its trust dialog (or its idle composer), and
/// separately to report its model.
pub(crate) const LANE_START_WINDOW: Duration = Duration::from_secs(20);

/// The longest single wait between two looks at a new pane. A reading on the pane's bus wakes
/// it sooner; a hook report that publishes no reading is seen at the next look.
pub(crate) const LOOK_INTERVAL: Duration = Duration::from_millis(500);

/// One agent's folder-trust dialog: the detection rule that reads it (its manifest is the
/// agent's id) and the option labels that accept it, lowercase.
#[derive(Debug)]
pub(crate) struct TrustDialog {
    pub agent: &'static str,
    pub rule: &'static str,
    pub answers: &'static [&'static str],
}

/// The trust dialogs a lane launch answers: Claude Code's (current and 1.x) and codex's.
pub(crate) const TRUST_DIALOGS: [TrustDialog; 2] = [
    TrustDialog {
        agent: "claude",
        rule: "trust_folder_blocked",
        answers: &["yes, i trust this folder", "yes, proceed"],
    },
    TrustDialog {
        agent: "codex",
        rule: "trust_directory",
        answers: &["yes, continue", "trust and continue"],
    },
];

/// `agent`'s trust dialog, when a lane launch answers one.
pub(crate) fn trust_dialog(agent: &str) -> Option<&'static TrustDialog> {
    TRUST_DIALOGS.iter().find(|dialog| dialog.agent == agent)
}

/// Live panes on this machine that run a coding agent, from the agent-control list.
pub(crate) async fn live_agent_panes(state: &Arc<RemoteGatewayState>) -> Option<u64> {
    let listed = crate::remote::server::agent_control_service::handle(state, AgentControlOp::List)
        .await
        .ok()?;
    agent_panes_of(&listed)
}

/// The running panes with a coding agent in an agent-control list reply.
pub(crate) fn agent_panes_of(listed: &Value) -> Option<u64> {
    let sessions = listed.get("sessions")?.as_array()?;
    Some(
        sessions
            .iter()
            .filter(|session| {
                session.get("running").and_then(Value::as_bool) == Some(true)
                    && session
                        .get("agent")
                        .and_then(Value::as_str)
                        .is_some_and(|agent| !agent.trim().is_empty())
            })
            .count() as u64,
    )
}

/// This daemon's readings for a lane launch: free disk on the lane directory's volume and the
/// host's memory from the platform sampler (on a blocking thread), and the live agent panes
/// from agent control. A reading it cannot take is `None`, which holds the launch.
pub(crate) struct DaemonResourceProbe {
    pub gateway: Option<Arc<RemoteGatewayState>>,
}

#[async_trait]
impl ResourceProbe for DaemonResourceProbe {
    async fn read(&self, cwd: &str) -> HostReadings {
        let path = std::path::PathBuf::from(cwd);
        let host = ferryx_foundation::blocking::run_blocking(move || {
            Ok(crate::daemon::resource_usage::admission_reading(&path))
        })
        .await
        .unwrap_or_default();
        let live_agent_panes = match &self.gateway {
            Some(gateway) => live_agent_panes(gateway).await,
            None => None,
        };
        HostReadings {
            disk_free_bytes: host.disk_free_bytes,
            memory_total_bytes: host.memory_total_bytes,
            memory_available_bytes: host.memory_available_bytes,
            live_agent_panes,
        }
    }
}

/// One look at a pane: the observer's state, its screen and the open prompt on it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PaneView {
    pub state: Option<AgentControlState>,
    pub screen: Option<String>,
    pub revision: Option<String>,
    /// The open prompt's id and its option labels, in order.
    pub prompt: Option<(String, Vec<String>)>,
}

/// What a lane launch does to a pane, behind a seam so the handshake runs against a fake pane.
#[async_trait]
pub(crate) trait LanePane: Send + Sync {
    async fn view(&self, session_id: &str) -> Result<PaneView, String>;
    /// Returns when the pane may have changed, or after `wait` at the latest.
    async fn changed(&self, session_id: &str, wait: Duration);
    async fn answer(
        &self,
        session_id: &str,
        prompt_id: &str,
        revision: &str,
        option: u32,
    ) -> Result<(), String>;
    fn reported_model(&self, session_id: &str) -> Option<String>;
}

/// What the screen shows, by the shipped detection rules: (manifest, rule, state).
fn detected(screen: &str) -> Option<(String, String, crate::agent_detect::AgentActivity)> {
    let input = crate::agent_detect::ScreenInput {
        rows: screen.lines().map(str::to_string).collect(),
        title: String::new(),
    };
    crate::agent_detect::default_engine()
        .detect(&input, None)
        .map(|found| (found.manifest_id, found.rule_id, found.state))
}

/// Whether one screen line is exactly `path`, once the dialog's indent, box bars and codex's
/// "> You are in" lead are gone.
fn names_exactly(screen: &str, path: &str) -> bool {
    let path = path.trim_end_matches(['/', '\\']);
    screen.lines().any(|line| {
        let line = line
            .trim()
            .trim_matches(|ch: char| ch == '│' || ch == '|')
            .trim();
        let line = line
            .strip_prefix("> You are in ")
            .or_else(|| line.strip_prefix("You are in "))
            .unwrap_or(line);
        line.trim().trim_end_matches(['/', '\\']) == path
    })
}

fn describe(view: &PaneView) -> String {
    let state = view
        .state
        .map(|state| format!("{state:?}").to_ascii_lowercase())
        .unwrap_or_else(|| "unread".to_owned());
    match view.screen.as_deref().and_then(detected) {
        Some((manifest, rule, _)) => format!("the pane was {state} ({manifest} {rule})"),
        None => format!("the pane was {state}"),
    }
}

/// How the trust step ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TrustStep {
    /// The agent came up idle without asking.
    NoDialog,
    /// The dialog named this worktree and was accepted; the agent is idle.
    Accepted,
}

/// Waits up to `window` for the agent in `session_id` to either show its idle composer or
/// its trust dialog (`dialog`) for exactly `worktree`, answers that dialog with its accepting
/// option once ("Yes, I trust this folder"), and waits for the idle composer. Types nothing
/// unless the observer reads the pane blocked on that dialog, the dialog names exactly
/// `worktree`, and the open prompt offers the accepting answer; any other screen, or no settled
/// screen in time, is an error.
pub(crate) async fn accept_trust_dialog(
    pane: &dyn LanePane,
    dialog: &TrustDialog,
    session_id: &str,
    worktree: &str,
    window: Duration,
) -> Result<TrustStep, String> {
    let agent = dialog.agent;
    let until = tokio::time::Instant::now() + window;
    let mut answered = false;
    let mut last = "the pane has not been read yet".to_owned();
    loop {
        match pane.view(session_id).await {
            Ok(view) => {
                let found = view.screen.as_deref().and_then(detected);
                let trust = found
                    .as_ref()
                    .is_some_and(|(manifest, rule, _)| manifest == agent && rule == dialog.rule);
                let idle = found.as_ref().is_some_and(|(manifest, _, state)| {
                    manifest == agent && *state == crate::agent_detect::AgentActivity::Idle
                });
                if trust && answered {
                    last = "the trust dialog was still open after it was answered".to_owned();
                } else if trust {
                    let screen = view.screen.as_deref().unwrap_or_default();
                    if !names_exactly(screen, worktree) {
                        return Err(format!(
                            "{agent}'s trust dialog does not name the hub's worktree {worktree}; it was left unanswered"
                        ));
                    }
                    let accept = view.prompt.as_ref().and_then(|(id, labels)| {
                        labels
                            .iter()
                            .position(|label| {
                                dialog
                                    .answers
                                    .contains(&label.trim().to_ascii_lowercase().as_str())
                            })
                            .map(|index| (id.clone(), index))
                    });
                    match (view.state, accept, view.revision.as_deref()) {
                        (
                            Some(AgentControlState::Blocked),
                            Some((prompt_id, index)),
                            Some(revision),
                        ) => {
                            let option = u32::try_from(index).map_err(|error| error.to_string())?;
                            pane.answer(session_id, &prompt_id, revision, option)
                                .await
                                .map_err(|error| {
                                    format!("answering {agent}'s trust dialog for {worktree} failed: {error}")
                                })?;
                            tracing::info!(
                                session_id,
                                worktree,
                                agent,
                                "accepted the agent's trust dialog for a hub-created lane worktree"
                            );
                            answered = true;
                        }
                        _ => {
                            last = format!(
                                "the trust dialog was on screen but not yet read as an open prompt ({})",
                                describe(&view)
                            );
                        }
                    }
                } else if idle && view.state == Some(AgentControlState::Idle) {
                    return Ok(if answered {
                        TrustStep::Accepted
                    } else {
                        TrustStep::NoDialog
                    });
                } else {
                    last = describe(&view);
                }
            }
            Err(error) => last = error,
        }
        let now = tokio::time::Instant::now();
        if now >= until {
            return Err(format!(
                "{agent} showed neither its trust dialog for {worktree} nor its idle prompt within {}s; {last}",
                window.as_secs()
            ));
        }
        pane.changed(session_id, until - now).await;
    }
}

/// Waits up to `window` for the agent in `session_id` to report its model, and checks it is
/// `pinned`.
pub(crate) async fn read_back_model(
    pane: &dyn LanePane,
    session_id: &str,
    pinned: &str,
    window: Duration,
) -> Result<String, String> {
    let until = tokio::time::Instant::now() + window;
    loop {
        if let Some(model) = pane.reported_model(session_id) {
            if rules::model_matches(pinned, &model) {
                return Ok(model);
            }
            return Err(format!(
                "{}: the agent reported model {model}, not the pinned {pinned}",
                ferryx_hub::agent_control::LANE_MODEL_UNVERIFIED
            ));
        }
        let now = tokio::time::Instant::now();
        if now >= until {
            let state = pane
                .view(session_id)
                .await
                .map(|view| describe(&view))
                .unwrap_or_else(|error| error);
            return Err(format!(
                "{}: the agent reported no model within {}s of its start, so the pinned {pinned} is unconfirmed (is the Ferryx agent hook installed?); {state}",
                ferryx_hub::agent_control::LANE_MODEL_UNVERIFIED,
                window.as_secs()
            ));
        }
        pane.changed(session_id, until - now).await;
    }
}

/// Whether codex's config marks exactly `repo` trusted (`[projects."<repo>"] trust_level =
/// "trusted"`). Read only.
pub(crate) fn codex_trusts(config: &toml::Value, repo: &str) -> bool {
    let repo = repo.trim_end_matches(['/', '\\']);
    let Some(projects) = config.get("projects").and_then(toml::Value::as_table) else {
        return false;
    };
    let forward = repo.replace('\\', "/");
    [repo, forward.as_str()].iter().any(|key| {
        projects
            .get(*key)
            .and_then(|project| project.get("trust_level"))
            .and_then(toml::Value::as_str)
            == Some("trusted")
    })
}

/// Whether `agent`'s own trust store marks `repo` trusted: Claude Code's `.claude.json`
/// (`CLAUDE_CONFIG_DIR`, else home), codex's `config.toml` (`CODEX_HOME`, else `~/.codex`).
/// Read only, on a blocking thread; an unreadable or absent store trusts nothing.
pub(crate) async fn agent_trusts_repo(agent: &str, repo: &str) -> bool {
    let home = ferryx_hub::hub_env::home_dir();
    let path = match agent {
        "claude" => rules::claude_config_path(
            ferryx_hub::hub_env::var("CLAUDE_CONFIG_DIR")
                .ok()
                .as_deref(),
            home.as_deref(),
        ),
        "codex" => ferryx_hub::hub_env::var("CODEX_HOME")
            .ok()
            .filter(|dir| !dir.trim().is_empty())
            .map(std::path::PathBuf::from)
            .or_else(|| home.map(|home| home.join(".codex")))
            .map(|dir| dir.join("config.toml")),
        _ => None,
    };
    let Some(path) = path else {
        return false;
    };
    let (agent, repo) = (agent.to_owned(), repo.to_owned());
    ferryx_foundation::blocking::run_blocking(move || {
        let Ok(text) = std::fs::read_to_string(&path) else {
            return Ok(false);
        };
        Ok(match agent.as_str() {
            "claude" => serde_json::from_str::<Value>(&text)
                .is_ok_and(|config| rules::claude_trusts(&config, &repo)),
            _ => toml::from_str::<toml::Value>(&text)
                .is_ok_and(|config| codex_trusts(&config, &repo)),
        })
    })
    .await
    .unwrap_or(false)
}

/// Everything a new lane pane must pass before the hub may send it a brief: the trust
/// handshake (claude in a hub-created worktree the owner trusts) and the model readback (a
/// pinned lane model). `agent_trusts` is the agent's own trust store's answer for the
/// worktree's source repository. `Err` is the hold reason; the pane stays open and bound.
pub(crate) async fn settle_new_pane(
    pane: &dyn LanePane,
    agent: &str,
    session_id: &str,
    cwd: &str,
    lane: &LaneLaunch,
    agent_trusts: bool,
) -> Result<(), String> {
    if let Some(dialog) = trust_dialog(agent) {
        match rules::auto_trust(lane, cwd, agent_trusts) {
            Ok(tree) => {
                accept_trust_dialog(pane, dialog, session_id, &tree.path, LANE_START_WINDOW)
                    .await?;
            }
            Err(why) => {
                if lane.owned_worktree.is_some() {
                    tracing::info!(session_id, cwd, agent, %why, "the agent's trust dialog, if shown, is left for the owner");
                }
            }
        }
    }
    if let Some(model) = &lane.model {
        read_back_model(pane, session_id, model, LANE_START_WINDOW).await?;
    }
    Ok(())
}

/// The new pane as the in-process gateway sees it.
pub(crate) struct GatewayPane {
    pub state: Arc<RemoteGatewayState>,
}

#[async_trait]
impl LanePane for GatewayPane {
    async fn view(&self, session_id: &str) -> Result<PaneView, String> {
        let read = crate::remote::server::agent_control_service::handle(
            &self.state,
            AgentControlOp::Read {
                session_id: session_id.to_owned(),
            },
        )
        .await
        .map_err(|error| error.message)?;
        Ok(pane_view(&read))
    }

    async fn changed(&self, session_id: &str, wait: Duration) {
        let bus = &self.state.agent_events;
        let after = bus.head();
        let _ = crate::agent_control::events::wait_for(
            bus,
            session_id,
            "any",
            after,
            None,
            wait.min(LOOK_INTERVAL),
        )
        .await;
    }

    async fn answer(
        &self,
        session_id: &str,
        prompt_id: &str,
        revision: &str,
        option: u32,
    ) -> Result<(), String> {
        crate::remote::server::agent_control_service::handle(
            &self.state,
            AgentControlOp::Answer {
                session_id: session_id.to_owned(),
                prompt_id: prompt_id.to_owned(),
                screen_revision: revision.to_owned(),
                answer: crate::remote::reference_chat::types::ReferencePromptAnswer {
                    option_index: Some(option),
                    ..Default::default()
                },
                // A supervisor request id: the owner's answer history never learns it.
                request_id: Some(format!(
                    "{}lane-trust-{}",
                    ferryx_hub::supervisor::adapters::SUPERVISOR_REQUEST_PREFIX,
                    uuid::Uuid::new_v4().simple()
                )),
            },
        )
        .await
        .map(|_| ())
        .map_err(|error| error.message)
    }

    fn reported_model(&self, session_id: &str) -> Option<String> {
        crate::agent_control::model_readback::reported(session_id)
    }
}

/// A [`PaneView`] from an agent-control read reply (`{session:{state, screen, pending}}`).
pub(crate) fn pane_view(read: &Value) -> PaneView {
    let session = read.get("session").cloned().unwrap_or(Value::Null);
    let state = session
        .get("state")
        .cloned()
        .and_then(|state| serde_json::from_value::<AgentControlState>(state).ok());
    let screen = session.get("screen").filter(|screen| !screen.is_null());
    let prompt = session
        .get("pending")
        .filter(|pending| !pending.is_null())
        .and_then(|pending| {
            let id = pending.get("id")?.as_str()?.to_owned();
            let labels: Vec<String> = pending
                .get("options")?
                .as_array()?
                .iter()
                .map(|option| {
                    option
                        .get("label")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned()
                })
                .collect();
            Some((id, labels))
        });
    PaneView {
        state,
        screen: screen
            .and_then(|screen| screen.get("text"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        revision: screen
            .and_then(|screen| screen.get("revision"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        prompt,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferryx_hub::agent_control::OwnedWorktree;
    use std::sync::Mutex;

    const TREE: &str = "/Users/owner/code/project-lanes/lane-7";
    const TRUST: &str = include_str!(
        "../../../crates/ferryx-agent-detect/src/fixtures/screens/claude/trust.screen"
    );
    const IDLE: &str =
        include_str!("../../../crates/ferryx-agent-detect/src/fixtures/screens/claude/idle.screen");
    const CODEX_IDLE: &str =
        include_str!("../../../crates/ferryx-agent-detect/src/fixtures/screens/codex/idle.screen");
    /// codex's folder-trust dialog in the shape the codex `trust_directory` rule reads.
    const CODEX_TRUST: &str = "> You are in /Users/owner/code/project-lanes/lane-7\n\n  Do you trust the contents of this directory? Working with untrusted contents comes with higher risk of prompt injection.\n\n› 1. Yes, continue\n  2. No, quit\n\n  Press enter to continue\n";

    /// A pane that shows `screens` in turn: each `changed` moves to the next one, and an
    /// answer moves past the dialog to the screen after it.
    #[derive(Default)]
    struct FakePane {
        screens: Mutex<Vec<PaneView>>,
        answers: Mutex<Vec<(String, String, u32)>>,
        model: Mutex<Option<String>>,
        /// The model is reported once this many `changed` calls have happened.
        model_after: usize,
        changes: Mutex<usize>,
    }

    impl FakePane {
        fn showing(screens: Vec<PaneView>) -> Self {
            Self {
                screens: Mutex::new(screens),
                ..Self::default()
            }
        }
    }

    #[async_trait]
    impl LanePane for FakePane {
        async fn view(&self, _session_id: &str) -> Result<PaneView, String> {
            self.screens
                .lock()
                .unwrap()
                .first()
                .cloned()
                .ok_or_else(|| "the pane is gone".to_owned())
        }

        async fn changed(&self, _session_id: &str, wait: Duration) {
            let advanced = {
                let mut screens = self.screens.lock().unwrap();
                let advanced = screens.len() > 1;
                if advanced {
                    screens.remove(0);
                }
                advanced
            };
            if !advanced {
                tokio::time::sleep(wait.min(LOOK_INTERVAL)).await;
            }
            *self.changes.lock().unwrap() += 1;
        }

        async fn answer(
            &self,
            _session_id: &str,
            prompt_id: &str,
            revision: &str,
            option: u32,
        ) -> Result<(), String> {
            self.answers
                .lock()
                .unwrap()
                .push((prompt_id.to_owned(), revision.to_owned(), option));
            let mut screens = self.screens.lock().unwrap();
            if screens.len() > 1 {
                screens.remove(0);
            }
            Ok(())
        }

        fn reported_model(&self, _session_id: &str) -> Option<String> {
            (*self.changes.lock().unwrap() >= self.model_after)
                .then(|| self.model.lock().unwrap().clone())
                .flatten()
        }
    }

    fn claude() -> &'static TrustDialog {
        trust_dialog("claude").unwrap()
    }

    fn trust_view(screen: &str) -> PaneView {
        PaneView {
            state: Some(AgentControlState::Blocked),
            screen: Some(screen.to_owned()),
            revision: Some("rev-trust".into()),
            prompt: Some((
                "prompt-trust".into(),
                vec!["No, exit".into(), "Yes, I trust this folder".into()],
            )),
        }
    }

    fn idle_view() -> PaneView {
        PaneView {
            state: Some(AgentControlState::Idle),
            screen: Some(IDLE.to_owned()),
            revision: Some("rev-idle".into()),
            prompt: None,
        }
    }

    fn booting() -> PaneView {
        PaneView {
            state: None,
            screen: Some(String::new()),
            revision: Some("rev-0".into()),
            prompt: None,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_dialog_for_exactly_the_hub_worktree_is_accepted_then_idle() {
        let pane = FakePane::showing(vec![booting(), trust_view(TRUST), idle_view()]);
        assert_eq!(
            accept_trust_dialog(&pane, claude(), "pane-1", TREE, LANE_START_WINDOW).await,
            Ok(TrustStep::Accepted)
        );
        assert_eq!(
            pane.answers.lock().unwrap().clone(),
            vec![("prompt-trust".to_owned(), "rev-trust".to_owned(), 1)],
            "the accepting row, answered once, against the revision it was read on"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_agent_that_never_asks_is_left_alone() {
        let pane = FakePane::showing(vec![booting(), idle_view()]);
        assert_eq!(
            accept_trust_dialog(&pane, claude(), "pane-1", TREE, LANE_START_WINDOW).await,
            Ok(TrustStep::NoDialog)
        );
        assert!(pane.answers.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_dialog_for_another_folder_is_never_answered() {
        let elsewhere = TRUST.replace(TREE, "/Users/owner/code/project");
        let pane = FakePane::showing(vec![trust_view(&elsewhere), idle_view()]);
        let error = accept_trust_dialog(&pane, claude(), "pane-1", TREE, LANE_START_WINDOW)
            .await
            .unwrap_err();
        assert!(
            error.contains("does not name the hub's worktree"),
            "{error}"
        );
        assert!(pane.answers.lock().unwrap().is_empty());
        // A longer path that only starts with the worktree's is another folder too.
        let deeper = TRUST.replace(TREE, &format!("{TREE}/sub"));
        let pane = FakePane::showing(vec![trust_view(&deeper)]);
        assert!(
            accept_trust_dialog(&pane, claude(), "pane-1", TREE, LANE_START_WINDOW)
                .await
                .is_err()
        );
        assert!(pane.answers.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn nothing_is_typed_unless_the_observer_reads_the_dialog_as_an_open_prompt() {
        // On screen, but the observer has not read it blocked with a prompt: wait, then give up.
        let mut unread = trust_view(TRUST);
        unread.state = Some(AgentControlState::Idle);
        unread.prompt = None;
        let pane = FakePane::showing(vec![unread]);
        let error = accept_trust_dialog(&pane, claude(), "pane-1", TREE, LANE_START_WINDOW)
            .await
            .unwrap_err();
        assert!(error.contains("not yet read as an open prompt"), "{error}");
        assert!(pane.answers.lock().unwrap().is_empty());
        // A prompt without the accepting answer is not answered either.
        let mut other = trust_view(TRUST);
        other.prompt = Some(("p".into(), vec!["No, exit".into()]));
        let pane = FakePane::showing(vec![other]);
        assert!(
            accept_trust_dialog(&pane, claude(), "pane-1", TREE, LANE_START_WINDOW)
                .await
                .is_err()
        );
        assert!(pane.answers.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_dialog_that_stays_open_after_its_answer_is_answered_once_and_held() {
        let pane = FakePane::showing(vec![trust_view(TRUST)]);
        let error = accept_trust_dialog(&pane, claude(), "pane-1", TREE, LANE_START_WINDOW)
            .await
            .unwrap_err();
        assert!(
            error.contains("still open after it was answered"),
            "{error}"
        );
        assert_eq!(pane.answers.lock().unwrap().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_pane_that_never_settles_is_held_after_the_window() {
        let pane = FakePane::showing(vec![booting()]);
        let started = tokio::time::Instant::now();
        let error = accept_trust_dialog(&pane, claude(), "pane-1", TREE, LANE_START_WINDOW)
            .await
            .unwrap_err();
        assert!(error.contains("within 20s"), "{error}");
        assert!(started.elapsed() >= LANE_START_WINDOW);
        assert!(started.elapsed() < LANE_START_WINDOW + LOOK_INTERVAL * 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_pinned_model_must_be_read_back_as_itself() {
        let pane = FakePane {
            model: Mutex::new(Some("claude-opus-5-5".into())),
            model_after: 2,
            ..FakePane::showing(vec![idle_view()])
        };
        assert_eq!(
            read_back_model(&pane, "pane-1", "claude-opus-5-5", LANE_START_WINDOW).await,
            Ok("claude-opus-5-5".to_owned())
        );
        let other = FakePane {
            model: Mutex::new(Some("claude-haiku-5-5".into())),
            ..FakePane::showing(vec![idle_view()])
        };
        let error = read_back_model(&other, "pane-1", "claude-opus-5-5", LANE_START_WINDOW)
            .await
            .unwrap_err();
        assert!(error.contains("reported model claude-haiku-5-5"), "{error}");
        let silent = FakePane::showing(vec![idle_view()]);
        let error = read_back_model(&silent, "pane-1", "claude-opus-5-5", LANE_START_WINDOW)
            .await
            .unwrap_err();
        assert!(error.contains("reported no model within 20s"), "{error}");
    }

    fn owned_lane(model: Option<&str>) -> LaneLaunch {
        LaneLaunch {
            owned_worktree: Some(OwnedWorktree {
                path: TREE.into(),
                repo: "/Users/owner/code/project".into(),
                host_id: None,
            }),
            registered_project: false,
            model: model.map(str::to_owned),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_new_pane_is_settled_only_by_the_rules_that_apply_to_it() {
        // Trusted by Claude Code's own store: the dialog is accepted.
        let pane = FakePane::showing(vec![trust_view(TRUST), idle_view()]);
        assert_eq!(
            settle_new_pane(&pane, "claude", "pane-1", TREE, &owned_lane(None), true).await,
            Ok(())
        );
        assert_eq!(pane.answers.lock().unwrap().len(), 1);

        // Not trusted by the owner: the dialog is left alone, nothing is typed, nothing held
        // here (the delivery then refuses with the pane's reason).
        let pane = FakePane::showing(vec![trust_view(TRUST)]);
        assert_eq!(
            settle_new_pane(&pane, "claude", "pane-1", TREE, &owned_lane(None), false).await,
            Ok(())
        );
        assert!(pane.answers.lock().unwrap().is_empty());

        // codex answers its own dialog the same way.
        let codex_trust = PaneView {
            state: Some(AgentControlState::Blocked),
            screen: Some(CODEX_TRUST.to_owned()),
            revision: Some("rev-codex".into()),
            prompt: Some((
                "prompt-codex".into(),
                vec!["Yes, continue".into(), "No, quit".into()],
            )),
        };
        let codex_idle = PaneView {
            state: Some(AgentControlState::Idle),
            screen: Some(CODEX_IDLE.to_owned()),
            revision: Some("rev-codex-idle".into()),
            prompt: None,
        };
        let pane = FakePane::showing(vec![codex_trust, codex_idle]);
        assert_eq!(
            settle_new_pane(&pane, "codex", "pane-1", TREE, &owned_lane(None), true).await,
            Ok(())
        );
        assert_eq!(
            pane.answers.lock().unwrap().clone(),
            vec![("prompt-codex".to_owned(), "rev-codex".to_owned(), 0)]
        );

        // An agent without a known dialog gets no handshake; nothing pinned, nothing to read.
        let pane = FakePane::showing(vec![booting()]);
        assert_eq!(
            settle_new_pane(&pane, "opencode", "pane-1", TREE, &owned_lane(None), true).await,
            Ok(())
        );

        // A pinned model is read back after the trust step.
        let pane = FakePane {
            model: Mutex::new(Some("claude-opus-5-5".into())),
            ..FakePane::showing(vec![trust_view(TRUST), idle_view()])
        };
        assert_eq!(
            settle_new_pane(
                &pane,
                "claude",
                "pane-1",
                TREE,
                &owned_lane(Some("claude-opus-5-5")),
                true
            )
            .await,
            Ok(())
        );
        let unpinned = FakePane::showing(vec![idle_view()]);
        let error = settle_new_pane(
            &unpinned,
            "codex",
            "pane-1",
            "/repo",
            &LaneLaunch {
                model: Some("gpt-5.6".into()),
                ..LaneLaunch::default()
            },
            false,
        )
        .await
        .unwrap_err();
        assert!(
            error.contains(ferryx_hub::agent_control::LANE_MODEL_UNVERIFIED),
            "{error}"
        );
    }

    #[test]
    fn a_read_reply_becomes_a_pane_view() {
        let read = serde_json::json!({"session": {
            "state": "blocked",
            "screen": {"text": "s", "revision": "r1"},
            "pending": {"id": "p1", "options": [{"label": "No, exit"}, {"label": "Yes, I trust this folder"}]}
        }});
        assert_eq!(
            pane_view(&read),
            PaneView {
                state: Some(AgentControlState::Blocked),
                screen: Some("s".into()),
                revision: Some("r1".into()),
                prompt: Some((
                    "p1".into(),
                    vec!["No, exit".into(), "Yes, I trust this folder".into()]
                )),
            }
        );
        assert_eq!(
            pane_view(
                &serde_json::json!({"session": {"state": "idle", "screen": null, "pending": null}})
            ),
            PaneView {
                state: Some(AgentControlState::Idle),
                ..PaneView::default()
            }
        );
    }

    #[test]
    fn codexs_trust_is_read_for_exactly_the_repository() {
        let config: toml::Value = toml::from_str(
            "model = \"gpt-5.6\"\n[projects.\"/code/app\"]\ntrust_level = \"trusted\"\n[projects.\"/code/half\"]\ntrust_level = \"untrusted\"\n",
        )
        .unwrap();
        assert!(codex_trusts(&config, "/code/app"));
        assert!(codex_trusts(&config, "/code/app/"));
        assert!(!codex_trusts(&config, "/code/half"));
        assert!(!codex_trusts(&config, "/code/app/sub"));
        assert!(!codex_trusts(
            &toml::Value::Table(Default::default()),
            "/code/app"
        ));
    }

    #[test]
    fn the_worktree_must_be_a_whole_line_of_the_dialog() {
        assert!(names_exactly(CODEX_TRUST, TREE));
        assert!(names_exactly(TRUST, TREE));
        assert!(names_exactly(TRUST, &format!("{TREE}/")));
        assert!(!names_exactly(TRUST, "/Users/owner/code/project-lanes"));
        assert!(!names_exactly(
            TRUST,
            "/Users/owner/code/project-lanes/lane"
        ));
        let boxed = "│ /Users/owner/code/project-lanes/lane-7      │";
        assert!(names_exactly(boxed, TREE));
    }
}
