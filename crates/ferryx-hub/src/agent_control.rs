use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error::{HubError, Result};
use crate::goals::types::SendOutcome;

/// One agent-control operation. The daemon adapter turns this into `AgentControlOp`.
///
/// Mutations carry the caller's request id through unchanged. The hub never mints a
/// replacement id after a dropped answer, so an outcome-unknown reply is not retried.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase")]
pub enum AgentOp {
    List,
    Read {
        session_id: String,
    },
    Send {
        session_id: String,
        text: String,
        request_id: String,
    },
    Answer {
        session_id: String,
        prompt_id: String,
        screen_revision: String,
        answer: Value,
        request_id: String,
    },
    Stop {
        session_id: String,
        request_id: String,
    },
    Wait {
        session_id: String,
        until: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        instance: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after_revision: Option<String>,
        #[serde(default, skip_serializing_if = "is_zero")]
        after: u64,
        timeout_ms: u64,
    },
    Events {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        instance: Option<String>,
        #[serde(default, skip_serializing_if = "is_zero")]
        after: u64,
    },
    /// The host's resource sample for lane placement (`placement::ResourceSample`). A read.
    HostResources,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

impl AgentOp {
    pub fn is_mutation(&self) -> bool {
        matches!(
            self,
            Self::Send { .. } | Self::Answer { .. } | Self::Stop { .. }
        )
    }
}

/// Backend the hub uses for every host, including this machine (`host_id` none or `"local"`).
#[async_trait]
pub trait AgentControl: Send + Sync {
    async fn execute(&self, host_id: Option<&str>, op: AgentOp) -> Result<Value>;

    /// Sends `text` once and reports whether the turn started. Never retries.
    ///
    /// This default cannot observe the pane, so an accepted send counts as `Started`. It
    /// serves fakes; the daemon bridge overrides it with a turn-start observation.
    async fn send_confirmed(
        &self,
        host_id: Option<&str>,
        session_id: &str,
        text: &str,
        request_id: &str,
    ) -> SendOutcome {
        let op = AgentOp::Send {
            session_id: session_id.to_owned(),
            text: text.to_owned(),
            request_id: request_id.to_owned(),
        };
        match self.execute(host_id, op).await {
            Ok(_) => SendOutcome::Started,
            Err(error) => send_error_outcome(&error.to_string()),
        }
    }

    /// Sends one supervisor dispatch once and reports what the target observed, stage by
    /// stage. Only a target-side receipt naming this request and session counts as a start;
    /// acceptance alone never does. Never retries.
    ///
    /// This default has no causal observer, so it sends nothing and reports
    /// [`OBSERVER_CAPABILITY_MISSING`]: a backend that cannot attribute a start to a request
    /// is a capability hold, never assumed success. The daemon bridge overrides it.
    async fn deliver(&self, _send: &WorkerSend) -> Delivery {
        Delivery::Unsupported {
            code: OBSERVER_CAPABILITY_MISSING.to_owned(),
        }
    }
}

/// Wire code of an unknown send outcome: the bytes may or may not have reached the pane.
pub const OPERATION_OUTCOME_UNKNOWN: &str = "OPERATION_OUTCOME_UNKNOWN";

/// Host id of this machine, in execution bindings, dispatcher wiring and PTY settles alike.
pub const LOCAL_HOST_ID: &str = "local";

/// The backend has no observer that can attribute a turn start to one request; nothing was
/// sent.
pub const OBSERVER_CAPABILITY_MISSING: &str = "OBSERVER_CAPABILITY_MISSING";

/// A paired host that does not advertise causal delivery receipts; nothing was sent to it.
pub const PAIRED_HOST_CAPABILITY_UNAVAILABLE: &str = "PAIRED_HOST_CAPABILITY_UNAVAILABLE";

/// A transport failure without a wire code: whether the bytes left is unknown.
pub const SEND_FAILED: &str = "SEND_FAILED";

/// A start receipt that names another request or session than the dispatch it answers.
pub const RECEIPT_MISMATCH: &str = "RECEIPT_MISMATCH";

/// The bound pane was not observed ready (its latest reading idle, with no prompt) before the
/// send, so a start could not be attributed to it; nothing was typed.
pub const PANE_NOT_READY: &str = "PANE_NOT_READY";

/// The executing daemon refused a supervisor request whose lease fence is below the highest
/// it has seen for the account: another machine holds the supervisor lease. Decided before
/// anything runs: nothing was typed.
pub const STALE_SUPERVISOR_FENCE: &str = "STALE_SUPERVISOR_FENCE";

/// The sending machine does not hold the supervisor lease right now (its deadline passed, a
/// clock jump is being re-checked, or it is standby), so nothing was sent. Not a stale fence:
/// no daemon refused this machine's fence, and the dispatch is retried once the lease is held.
pub const SUPERVISOR_NOT_HOLDER: &str = "SUPERVISOR_NOT_HOLDER";

/// A higher supervisor fence could not be stored by the executing daemon, so the request was
/// not executed: nothing was typed.
pub const SUPERVISOR_FENCE_UNAVAILABLE: &str = "SUPERVISOR_FENCE_UNAVAILABLE";

/// Refusal codes that prove nothing was typed: each is decided before the first byte is
/// written. Only these release a dispatch; any other failure code may follow a write.
pub const PRE_WRITE_REFUSALS: &[&str] = &[
    "CONTROL_CONFLICT",
    "INVALID_REQUEST",
    "NOT_FOUND",
    // Decided before typing: a multi-line message whose paste mode cannot be read, or a
    // paired host without the capability (forwarded as UNSUPPORTED).
    "UNSUPPORTED",
    PANE_NOT_READY,
    STALE_SUPERVISOR_FENCE,
    SUPERVISOR_NOT_HOLDER,
    SUPERVISOR_FENCE_UNAVAILABLE,
];

/// One supervisor dispatch to a bound worker: the stable request id, transmitted once, the
/// bound provider session and the host mapping it is bound on (`None` is this machine).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerSend {
    pub host_id: Option<String>,
    pub session_id: String,
    pub text: String,
    pub request_id: String,
}

/// A target-side start receipt: the run the target attributes to one request on one session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartReceipt {
    pub request_id: String,
    pub session_id: String,
    pub run_id: String,
}

impl StartReceipt {
    /// Whether this receipt names exactly this dispatch: its request id and bound session.
    pub fn names(&self, send: &WorkerSend) -> bool {
        self.request_id == send.request_id && self.session_id == send.session_id
    }
}

/// The code of a refused delivery, and the target's own words for why, when it gave any.
///
/// The code is the decision: equality, ordering of holds and every `code == X` check read only
/// the code, and it displays as the bare code, so a hold detail written from it is unchanged.
/// The message is diagnostic (the daemon's `ScopeError` message, or a paired host's error
/// text): it rides along so the hub can log and persist why the pane refused, which the code
/// alone never said (5 of 5 production dispatches were stored as a bare `CONTROL_CONFLICT`).
/// It lives inside the code value so that `Delivery::Refused { code }` patterns keep their
/// shape. No wire format carries this type: a paired host's message arrives in its own error
/// frame or `DeliveryReport`.
#[derive(Debug, Clone, Default)]
pub struct RefusalCode {
    code: String,
    message: Option<String>,
}

/// Longest refusal message kept, in characters: a hold detail is shown to the owner.
pub const REFUSAL_MESSAGE_MAX_CHARS: usize = 400;

impl RefusalCode {
    pub fn new(code: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: None,
        }
    }

    /// The same code with the target's message; a blank message is none. Kept to
    /// [`REFUSAL_MESSAGE_MAX_CHARS`].
    pub fn with_message(mut self, message: Option<&str>) -> Self {
        self.message = message
            .map(str::trim)
            .filter(|message| !message.is_empty())
            .map(|message| message.chars().take(REFUSAL_MESSAGE_MAX_CHARS).collect());
        self
    }

    pub fn as_str(&self) -> &str {
        &self.code
    }

    /// Why the target refused, in its own words, when it said.
    pub fn message(&self) -> Option<&str> {
        self.message.as_deref()
    }

    /// `"<code>: <message>"`, or the bare code when there is no message.
    pub fn describe(&self) -> String {
        match &self.message {
            Some(message) => format!("{}: {message}", self.code),
            None => self.code.clone(),
        }
    }
}

impl std::ops::Deref for RefusalCode {
    type Target = str;
    fn deref(&self) -> &str {
        &self.code
    }
}

impl std::fmt::Display for RefusalCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.code)
    }
}

impl PartialEq for RefusalCode {
    fn eq(&self, other: &Self) -> bool {
        self.code == other.code
    }
}

impl Eq for RefusalCode {}

impl PartialEq<str> for RefusalCode {
    fn eq(&self, other: &str) -> bool {
        self.code == other
    }
}

impl PartialEq<&str> for RefusalCode {
    fn eq(&self, other: &&str) -> bool {
        self.code == *other
    }
}

impl PartialEq<String> for RefusalCode {
    fn eq(&self, other: &String) -> bool {
        &self.code == other
    }
}

impl From<String> for RefusalCode {
    fn from(code: String) -> Self {
        Self::new(code)
    }
}

impl From<&str> for RefusalCode {
    fn from(code: &str) -> Self {
        Self::new(code)
    }
}

impl From<RefusalCode> for String {
    fn from(code: RefusalCode) -> Self {
        code.code
    }
}

/// What one [`AgentControl::deliver`] learned. Accepted and started are separate facts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Delivery {
    /// Nothing was sent: the target cannot report a causal start (a capability hold).
    Unsupported { code: String },
    /// Nothing was typed; the target refused the send. `code` also carries the target's
    /// message ([`RefusalCode::message`]).
    Refused { code: RefusalCode },
    /// The target accepted the bytes and attributes this run to the request. The caller still
    /// checks [`StartReceipt::names`] before recording a start.
    Started(StartReceipt),
    /// No start can be attributed to the request. `accepted` when the target confirmed it
    /// took the bytes. Never resend.
    Uncertain { accepted: bool, code: String },
}

impl Delivery {
    /// The delivery a failed transport call reports, from its wire code. An unknown outcome
    /// and a failure without a code are uncertain; a paired host without the receipt
    /// capability, or a target without an observer, is a capability hold; a code that proves
    /// nothing was typed ([`PRE_WRITE_REFUSALS`]) is a refusal. Every other code (an internal
    /// error after the host may have executed, a timeout, an unknown code) is uncertain: a
    /// dispatch is released only when nothing can have been typed.
    pub fn from_error_code(code: Option<&str>) -> Self {
        Self::from_error(code, None)
    }

    /// [`Delivery::from_error_code`], keeping the failure's own message on a refusal.
    pub fn from_error(code: Option<&str>, message: Option<&str>) -> Self {
        match code.map(str::trim).filter(|code| !code.is_empty()) {
            None => Delivery::Uncertain {
                accepted: false,
                code: SEND_FAILED.to_owned(),
            },
            Some(code) if code.contains(OPERATION_OUTCOME_UNKNOWN) => Delivery::Uncertain {
                accepted: false,
                code: OPERATION_OUTCOME_UNKNOWN.to_owned(),
            },
            Some(
                code @ (PAIRED_HOST_CAPABILITY_UNAVAILABLE
                | crate::goals::loop_driver::OBSERVER_UNAVAILABLE),
            ) => Delivery::Unsupported {
                code: code.to_owned(),
            },
            Some(code) if PRE_WRITE_REFUSALS.contains(&code) => Delivery::Refused {
                code: RefusalCode::new(code).with_message(message),
            },
            Some(code) => Delivery::Uncertain {
                accepted: false,
                code: code.to_owned(),
            },
        }
    }

    /// The legacy confirmed-send outcome of this delivery. A start counts only when its
    /// receipt names `send`; a capability hold typed nothing.
    pub fn send_outcome(&self, send: &WorkerSend) -> SendOutcome {
        match self {
            Delivery::Started(receipt) if receipt.names(send) => SendOutcome::Started,
            Delivery::Started(_) => SendOutcome::Uncertain {
                code: RECEIPT_MISMATCH.to_owned(),
            },
            Delivery::Uncertain { code, .. } => SendOutcome::Uncertain { code: code.clone() },
            Delivery::Refused { code } => SendOutcome::Refused {
                code: code.as_str().to_owned(),
            },
            Delivery::Unsupported { code } => SendOutcome::Refused { code: code.clone() },
        }
    }

    /// Why a refused delivery was refused, in the target's words, when it said.
    pub fn refusal_message(&self) -> Option<&str> {
        match self {
            Delivery::Refused { code } => code.message(),
            _ => None,
        }
    }
}

/// Run id of a PTY turn: the pane's session, the observer epoch of the target daemon (its
/// sequences restart with the daemon) and the sequence of the reading that started the turn.
/// The target mints it; the hub reads the epoch and sequence back to order a settle.
pub fn pty_run_id(session_id: &str, instance: &str, sequence: u64) -> String {
    format!("pty:{session_id}:{instance}:{sequence}")
}

/// The observer epoch and start sequence of a [`pty_run_id`] minted for `session_id`. A
/// sequence is only comparable with readings of the same epoch.
pub fn pty_run_start<'a>(run_id: &'a str, session_id: &str) -> Option<(&'a str, u64)> {
    let rest = run_id.strip_prefix("pty:")?;
    let (rest, sequence) = rest.rsplit_once(':')?;
    let (session, instance) = rest.rsplit_once(':')?;
    if session != session_id || instance.is_empty() {
        return None;
    }
    Some((instance, sequence.parse().ok()?))
}

/// Maps a failed send's error text (`"{CODE} {message}"` from the daemon bridge) to an
/// outcome. An unknown outcome is uncertain; every other failure typed nothing.
pub fn send_error_outcome(message: &str) -> SendOutcome {
    if message.contains(OPERATION_OUTCOME_UNKNOWN) {
        return SendOutcome::Uncertain {
            code: OPERATION_OUTCOME_UNKNOWN.to_owned(),
        };
    }
    let first = message.split_whitespace().next().unwrap_or("");
    let is_code = !first.is_empty()
        && first
            .chars()
            .all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit() || ch == '_');
    SendOutcome::Refused {
        code: if is_code {
            first.to_owned()
        } else {
            "SEND_FAILED".to_owned()
        },
    }
}

/// In-memory backend for hub tests and for a host the fleet should treat as failed or hung.
#[derive(Debug)]
pub struct RecordingControl {
    pub ops: Mutex<Vec<(Option<String>, AgentOp)>>,
    pub result: Mutex<Value>,
    pub hang: AtomicBool,
    pub fail_hosts: Mutex<HashSet<String>>,
    /// The answer to `AgentOp::HostResources` when set; `result` otherwise.
    pub host_resources: Mutex<Option<Value>>,
    /// What [`AgentControl::deliver`] reports. `None` (the default) is the trait default: no
    /// causal observer, nothing recorded or sent.
    pub receipts: Mutex<Option<ReceiptScript>>,
}

/// How a [`RecordingControl`] target answers a delivery after recording its send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReceiptScript {
    /// The target attributes a new run to exactly the request and session it was sent.
    Echo,
    /// The target answers with this delivery, whatever was sent.
    Fixed(Delivery),
}

impl Default for RecordingControl {
    fn default() -> Self {
        Self {
            ops: Mutex::new(Vec::new()),
            result: Mutex::new(json!({"ok": true})),
            hang: AtomicBool::new(false),
            fail_hosts: Mutex::new(HashSet::new()),
            host_resources: Mutex::new(None),
            receipts: Mutex::new(None),
        }
    }
}

impl RecordingControl {
    /// The observer epoch of every run id this target mints.
    pub const EPOCH: &'static str = "rc0";

    pub fn ops(&self) -> Vec<(Option<String>, AgentOp)> {
        self.ops.lock().expect("ops").clone()
    }

    /// A target that reports a causal start receipt for every delivery it records.
    pub fn observing() -> Self {
        Self::scripted(ReceiptScript::Echo)
    }

    pub fn scripted(script: ReceiptScript) -> Self {
        let control = Self::default();
        *control.receipts.lock().expect("receipts") = Some(script);
        control
    }
}

#[async_trait]
impl AgentControl for RecordingControl {
    async fn execute(&self, host_id: Option<&str>, op: AgentOp) -> Result<Value> {
        if self.hang.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        if let Some(host) = host_id {
            if self.fail_hosts.lock().expect("fail").contains(host) {
                return Err(HubError::message(format!("host {host} failed")));
            }
        }
        let resources = matches!(op, AgentOp::HostResources)
            .then(|| self.host_resources.lock().expect("host resources").clone())
            .flatten();
        self.ops
            .lock()
            .expect("ops")
            .push((host_id.map(str::to_owned), op));
        Ok(resources.unwrap_or_else(|| self.result.lock().expect("result").clone()))
    }

    async fn deliver(&self, send: &WorkerSend) -> Delivery {
        let script = self.receipts.lock().expect("receipts").clone();
        let Some(script) = script else {
            return Delivery::Unsupported {
                code: OBSERVER_CAPABILITY_MISSING.to_owned(),
            };
        };
        // A target that cannot observe, or that refuses, types nothing: nothing is recorded.
        if let ReceiptScript::Fixed(
            delivery @ (Delivery::Unsupported { .. } | Delivery::Refused { .. }),
        ) = script
        {
            return delivery;
        }
        let op = AgentOp::Send {
            session_id: send.session_id.clone(),
            text: send.text.clone(),
            request_id: send.request_id.clone(),
        };
        if let Err(error) = self.execute(send.host_id.as_deref(), op).await {
            let text = error.to_string();
            return Delivery::from_error(text.split_whitespace().next(), Some(text.as_str()));
        }
        match script {
            ReceiptScript::Echo => {
                let sequence = self.ops.lock().expect("ops").len() as u64;
                Delivery::Started(StartReceipt {
                    request_id: send.request_id.clone(),
                    session_id: send.session_id.clone(),
                    run_id: pty_run_id(&send.session_id, Self::EPOCH, sequence),
                })
            }
            ReceiptScript::Fixed(delivery) => delivery,
        }
    }
}

/// A pane opened on a paired host: its host-side session id and working directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemotePane {
    pub session_id: String,
    pub cwd: String,
}

/// Code of a lane launch that found no coding agent to start: nothing was launched and
/// nothing was typed, so the goal is held instead of being sent to a shell.
pub const AGENT_LAUNCH_UNAVAILABLE: &str = "AGENT_LAUNCH_UNAVAILABLE";

/// A pane opened with a coding agent as its foreground process: the agent's id and the
/// daemon session id the pane was created under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchedAgent {
    pub agent: String,
    pub session_id: String,
    /// Set when the pane exists but must not be sent the brief (its trust dialog could not be
    /// answered, or its model was not read back as the pinned one). The dispatcher binds the
    /// pane, so it is not launched again, and holds the goal for the owner with this reason.
    pub hold: Option<String>,
}

/// A lane launch the hub held after the pane opened ([`LaunchedAgent::hold`]).
pub const LANE_LAUNCH_HELD: &str = "LANE_LAUNCH_HELD";

/// A worktree the hub itself created for a lane (`lane_owned_worktrees`, registered, on its
/// `lane/<key>` branch): its canonical path and the source repository's top level.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedWorktree {
    pub path: String,
    pub repo: String,
    /// The paired host the tree lives on, which reported creating it; `None` is this machine.
    pub host_id: Option<String>,
}

/// What the dispatcher knows about the lane a worker pane opens for, read from the hub's own
/// store, so a launcher can act on facts it did not have to guess from the path.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaneLaunch {
    /// The hub-created worktree the pane opens in, when its cwd is one.
    pub owned_worktree: Option<OwnedWorktree>,
    /// The goal's supervisor project is mapped on this host to that worktree's source
    /// repository: the owner registered it for supervised work.
    pub registered_project: bool,
    /// The owner's pinned lane model (`FERRYX_HUB_LANE_MODEL`). `None` pins nothing.
    pub model: Option<String>,
}

/// A pinned lane model this launcher cannot start an agent with, or could not read back from
/// the agent before its start window closed.
pub const LANE_MODEL_UNVERIFIED: &str = "LANE_MODEL_UNVERIFIED";

/// Launches a pane and returns its daemon session id. The lane runner uses this
/// instead of the gateway's SSH/tmux runner.
#[async_trait]
pub trait TaskLauncher: Send + Sync {
    async fn launch_pane(&self, cwd: &str, command: &[String]) -> Result<String>;

    /// Launches a supervisor worker pane in `cwd` that runs a coding agent, through the same
    /// launch path an owner's agent pane uses. A supervisor types its instruction into this
    /// pane, so it must never be a bare shell: a launcher that cannot start an agent refuses
    /// here ([`AGENT_LAUNCH_UNAVAILABLE`]) instead of opening a shell pane.
    ///
    /// This default refuses, so a launcher that predates the agent launch never opens a shell
    /// for a supervisor goal.
    async fn launch_agent_pane(&self, _cwd: &str) -> Result<LaunchedAgent> {
        Err(HubError::message(format!(
            "{AGENT_LAUNCH_UNAVAILABLE}: this launcher cannot start a coding agent in a pane"
        )))
    }

    /// [`TaskLauncher::launch_agent_pane`] for a supervisor lane, with what the hub knows about
    /// it ([`LaneLaunch`]): the daemon bridge answers a hub-created worktree's trust dialog and
    /// pins the lane model. This default can do neither: without a pinned model it opens the
    /// pane as before, and with one it refuses ([`LANE_MODEL_UNVERIFIED`]) rather than start a
    /// worker on an unverified model.
    async fn launch_lane_agent_pane(&self, cwd: &str, lane: &LaneLaunch) -> Result<LaunchedAgent> {
        if let Some(model) = &lane.model {
            return Err(HubError::message(format!(
                "{LANE_MODEL_UNVERIFIED}: this launcher cannot pin the lane model {model}"
            )));
        }
        self.launch_agent_pane(cwd).await
    }

    /// Paired hosts that can take a lane now (machine grant, paired, online).
    async fn remote_hosts(&self) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    /// Opens a lane pane on `host_id` in a new worktree of the project whose git remote
    /// matches the repository at the local `cwd`.
    async fn launch_remote_pane(
        &self,
        host_id: &str,
        _cwd: &str,
        _lane_key: &str,
    ) -> Result<RemotePane> {
        Err(HubError::message(format!(
            "this launcher cannot open a pane on {host_id}"
        )))
    }
}

#[derive(Debug, Default)]
pub struct FixedLauncher {
    pub session_id: Mutex<String>,
    pub launched: Mutex<Vec<(String, Vec<String>)>>,
    /// The cwd of every agent pane this launcher opened.
    pub agents: Mutex<Vec<String>>,
    /// When set, [`TaskLauncher::launch_agent_pane`] fails with this text instead of opening
    /// an agent pane (a host with no installed agent).
    pub agent_refusal: Mutex<Option<String>>,
    /// The lane context of every lane launch.
    pub lanes: Mutex<Vec<LaneLaunch>>,
    /// When set, a lane launch opens its pane and reports this hold reason.
    pub hold: Mutex<Option<String>>,
}

impl FixedLauncher {
    pub fn new(session_id: impl Into<String>) -> Self {
        Self {
            session_id: Mutex::new(session_id.into()),
            launched: Mutex::new(Vec::new()),
            agents: Mutex::new(Vec::new()),
            agent_refusal: Mutex::new(None),
            lanes: Mutex::new(Vec::new()),
            hold: Mutex::new(None),
        }
    }

    /// A launcher whose agent pane launch is refused, as on a host with no coding agent.
    pub fn without_agent(session_id: impl Into<String>, refusal: impl Into<String>) -> Self {
        let launcher = Self::new(session_id);
        *launcher.agent_refusal.lock().expect("refusal") = Some(refusal.into());
        launcher
    }
}

#[async_trait]
impl TaskLauncher for FixedLauncher {
    async fn launch_pane(&self, cwd: &str, command: &[String]) -> Result<String> {
        self.launched
            .lock()
            .expect("launched")
            .push((cwd.to_owned(), command.to_vec()));
        Ok(self.session_id.lock().expect("session").clone())
    }

    async fn launch_agent_pane(&self, cwd: &str) -> Result<LaunchedAgent> {
        if let Some(refusal) = self.agent_refusal.lock().expect("refusal").clone() {
            return Err(HubError::message(refusal));
        }
        self.agents.lock().expect("agents").push(cwd.to_owned());
        Ok(LaunchedAgent {
            agent: "fixed".to_owned(),
            session_id: self.session_id.lock().expect("session").clone(),
            hold: None,
        })
    }

    async fn launch_lane_agent_pane(&self, cwd: &str, lane: &LaneLaunch) -> Result<LaunchedAgent> {
        self.lanes.lock().expect("lanes").push(lane.clone());
        let mut launched = self.launch_agent_pane(cwd).await?;
        launched.hold = self.hold.lock().expect("hold").clone();
        Ok(launched)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A backend whose every operation fails with one error text.
    struct FailingControl(&'static str);

    #[async_trait]
    impl AgentControl for FailingControl {
        async fn execute(&self, _host_id: Option<&str>, _op: AgentOp) -> Result<Value> {
            Err(HubError::message(self.0))
        }
    }

    #[tokio::test]
    async fn the_default_confirmed_send_maps_an_accepted_send_to_started() {
        let control = RecordingControl::default();
        let outcome = control
            .send_confirmed(None, "pane-1", "next step", "hub-goal-lane-a-1")
            .await;
        assert_eq!(outcome, SendOutcome::Started);
        assert_eq!(
            control.ops(),
            vec![(
                None,
                AgentOp::Send {
                    session_id: "pane-1".into(),
                    text: "next step".into(),
                    request_id: "hub-goal-lane-a-1".into(),
                }
            )]
        );
    }

    #[tokio::test]
    async fn the_default_confirmed_send_maps_failures_without_retrying() {
        let unknown = FailingControl("OPERATION_OUTCOME_UNKNOWN the writer did not answer");
        assert_eq!(
            unknown
                .send_confirmed(None, "pane-1", "x", "hub-goal-a-1")
                .await,
            SendOutcome::Uncertain {
                code: OPERATION_OUTCOME_UNKNOWN.into()
            }
        );
        let typing = FailingControl("CONTROL_CONFLICT a person typed in this pane");
        assert_eq!(
            typing
                .send_confirmed(None, "pane-1", "x", "hub-goal-a-1")
                .await,
            SendOutcome::Refused {
                code: "CONTROL_CONFLICT".into()
            }
        );
        let plain = FailingControl("host remote failed");
        assert_eq!(
            plain
                .send_confirmed(None, "pane-1", "x", "hub-goal-a-1")
                .await,
            SendOutcome::Refused {
                code: "SEND_FAILED".into()
            }
        );
    }

    fn send() -> WorkerSend {
        WorkerSend {
            host_id: None,
            session_id: "pane-1".into(),
            text: "next step".into(),
            request_id: "sv-goal-r1-d1".into(),
        }
    }

    #[tokio::test]
    async fn the_default_delivery_sends_nothing_and_legacy_sends_are_unchanged() {
        let control = RecordingControl::default();
        assert_eq!(
            control.deliver(&send()).await,
            Delivery::Unsupported {
                code: OBSERVER_CAPABILITY_MISSING.into()
            }
        );
        assert!(control.ops().is_empty(), "no observer, no transmission");
        // The legacy confirmed send keeps its accepted-is-started default for its callers.
        assert_eq!(
            control
                .send_confirmed(None, "pane-1", "next step", "hub-goal-lane-a-1")
                .await,
            SendOutcome::Started
        );
        assert_eq!(control.ops().len(), 1);
    }

    #[test]
    fn only_a_receipt_naming_the_request_and_session_is_a_start() {
        let send = send();
        let receipt = |request_id: &str, session_id: &str| {
            Delivery::Started(StartReceipt {
                request_id: request_id.into(),
                session_id: session_id.into(),
                run_id: pty_run_id(session_id, "e1", 4),
            })
        };
        assert_eq!(
            receipt("sv-goal-r1-d1", "pane-1").send_outcome(&send),
            SendOutcome::Started
        );
        for wrong in [
            receipt("sv-goal-r1-d2", "pane-1"),
            receipt("sv-goal-r1-d1", "pane-2"),
        ] {
            assert_eq!(
                wrong.send_outcome(&send),
                SendOutcome::Uncertain {
                    code: RECEIPT_MISMATCH.into()
                }
            );
        }
        let accepted = Delivery::Uncertain {
            accepted: true,
            code: "TURN_NOT_OBSERVED".into(),
        };
        assert_eq!(
            accepted.send_outcome(&send),
            SendOutcome::Uncertain {
                code: "TURN_NOT_OBSERVED".into()
            }
        );
    }

    #[test]
    fn transport_error_codes_map_to_delivery_stages() {
        assert_eq!(
            Delivery::from_error_code(Some(OPERATION_OUTCOME_UNKNOWN)),
            Delivery::Uncertain {
                accepted: false,
                code: OPERATION_OUTCOME_UNKNOWN.into()
            }
        );
        assert_eq!(
            Delivery::from_error_code(None),
            Delivery::Uncertain {
                accepted: false,
                code: SEND_FAILED.into()
            }
        );
        assert_eq!(
            Delivery::from_error_code(Some(PAIRED_HOST_CAPABILITY_UNAVAILABLE)),
            Delivery::Unsupported {
                code: PAIRED_HOST_CAPABILITY_UNAVAILABLE.into()
            }
        );
        assert_eq!(
            Delivery::from_error_code(Some("CONTROL_CONFLICT")),
            Delivery::Refused {
                code: "CONTROL_CONFLICT".into()
            }
        );
        assert_eq!(
            Delivery::from_error_code(Some(crate::goals::loop_driver::OBSERVER_UNAVAILABLE)),
            Delivery::Unsupported {
                code: crate::goals::loop_driver::OBSERVER_UNAVAILABLE.into()
            }
        );
        for code in [
            "INVALID_REQUEST",
            "NOT_FOUND",
            "UNSUPPORTED",
            PANE_NOT_READY,
        ] {
            assert_eq!(
                Delivery::from_error_code(Some(code)),
                Delivery::Refused { code: code.into() },
                "{code} is decided before the first byte"
            );
        }
        // A code that can follow a write is never a refusal: the row is not released.
        for code in [
            "INTERNAL",
            "TIMEOUT",
            "REQUEST_CONFLICT",
            "HOST_UNAVAILABLE",
        ] {
            assert_eq!(
                Delivery::from_error_code(Some(code)),
                Delivery::Uncertain {
                    accepted: false,
                    code: code.into()
                },
                "{code} may follow a write"
            );
        }
    }

    /// A launcher that only knows how to open an agent pane.
    struct PlainLauncher;

    #[async_trait]
    impl TaskLauncher for PlainLauncher {
        async fn launch_pane(&self, _cwd: &str, _command: &[String]) -> Result<String> {
            Ok("shell".into())
        }

        async fn launch_agent_pane(&self, _cwd: &str) -> Result<LaunchedAgent> {
            Ok(LaunchedAgent {
                agent: "claude".into(),
                session_id: "pane".into(),
                hold: None,
            })
        }
    }

    // A launcher that cannot pin a model opens the lane pane as before when none is pinned, and
    // refuses (opening nothing) when one is.
    #[tokio::test]
    async fn a_launcher_that_cannot_pin_refuses_a_pinned_lane_model() {
        let plain = LaneLaunch::default();
        assert_eq!(
            PlainLauncher
                .launch_lane_agent_pane("/repo", &plain)
                .await
                .unwrap()
                .session_id,
            "pane"
        );
        let pinned = LaneLaunch {
            model: Some("claude-opus-5-5".into()),
            ..LaneLaunch::default()
        };
        let error = PlainLauncher
            .launch_lane_agent_pane("/repo", &pinned)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains(LANE_MODEL_UNVERIFIED), "{error}");
        assert!(error.contains("claude-opus-5-5"), "{error}");
    }

    // A refusal keeps the target's own words beside its code; the code alone still decides.
    #[test]
    fn a_refusal_carries_its_message_without_changing_its_code() {
        let refused = Delivery::from_error(
            Some("CONTROL_CONFLICT"),
            Some("  the pane holds a blocked prompt: Accessing workspace  "),
        );
        let Delivery::Refused { code } = &refused else {
            panic!("CONTROL_CONFLICT is a pre-write refusal: {refused:?}");
        };
        assert_eq!(code, "CONTROL_CONFLICT");
        assert_eq!(code.to_string(), "CONTROL_CONFLICT");
        assert_eq!(
            refused.refusal_message(),
            Some("the pane holds a blocked prompt: Accessing workspace")
        );
        assert_eq!(
            code.describe(),
            "CONTROL_CONFLICT: the pane holds a blocked prompt: Accessing workspace"
        );
        // Equal to the bare refusal: holds and tests compare decisions, not wording.
        assert_eq!(
            refused,
            Delivery::Refused {
                code: "CONTROL_CONFLICT".into()
            }
        );
        assert_eq!(
            refused.send_outcome(&send()),
            SendOutcome::Refused {
                code: "CONTROL_CONFLICT".into()
            }
        );
        // A message never turns an uncertain code into a refusal, and a blank one is none.
        assert_eq!(
            Delivery::from_error(Some("TIMEOUT"), Some("typed?")),
            Delivery::Uncertain {
                accepted: false,
                code: "TIMEOUT".into()
            }
        );
        assert_eq!(
            Delivery::from_error(Some("NOT_FOUND"), Some("   ")).refusal_message(),
            None
        );
        let long = "x".repeat(REFUSAL_MESSAGE_MAX_CHARS + 50);
        assert_eq!(
            Delivery::from_error(Some("NOT_FOUND"), Some(&long))
                .refusal_message()
                .map(|message| message.chars().count()),
            Some(REFUSAL_MESSAGE_MAX_CHARS)
        );
    }

    #[test]
    fn a_pty_run_id_names_its_session_epoch_and_start_reading() {
        let run = pty_run_id("sess:a", "e7", 42);
        assert_eq!(run, "pty:sess:a:e7:42");
        assert_eq!(pty_run_start(&run, "sess:a"), Some(("e7", 42)));
        assert_eq!(pty_run_start(&run, "sess"), None);
        assert_eq!(pty_run_start("sv-goal-r1-d1", "sess:a"), None);
        // A run id without an epoch cannot be ordered against any reading.
        assert_eq!(pty_run_start("pty:sess:42", "sess"), None);
    }
}
