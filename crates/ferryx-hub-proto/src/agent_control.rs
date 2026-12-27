//! Shared agent-control wire constants, delivery receipts, and PTY run-id helpers.

use serde::{Deserialize, Serialize};

use crate::goals::SendOutcome;

/// Wire code of an unknown send outcome: the bytes may or may not have reached the pane.
pub const OPERATION_OUTCOME_UNKNOWN: &str = "OPERATION_OUTCOME_UNKNOWN";

/// Host id of this machine, in execution bindings, dispatcher wiring and PTY settles alike.
pub const LOCAL_HOST_ID: &str = "local";

/// The backend has no observer that can attribute a turn start to one request; nothing was sent.
pub const OBSERVER_CAPABILITY_MISSING: &str = "OBSERVER_CAPABILITY_MISSING";

/// Observer unavailable refusal code from the goal loop driver.
pub const OBSERVER_UNAVAILABLE: &str = "OBSERVER_UNAVAILABLE";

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
/// it has seen for the account: another machine holds the supervisor lease.
pub const STALE_SUPERVISOR_FENCE: &str = "STALE_SUPERVISOR_FENCE";

/// The sending machine does not hold the supervisor lease right now, so nothing was sent.
pub const SUPERVISOR_NOT_HOLDER: &str = "SUPERVISOR_NOT_HOLDER";

/// A higher supervisor fence could not be stored by the executing daemon, so the request was
/// not executed: nothing was typed.
pub const SUPERVISOR_FENCE_UNAVAILABLE: &str = "SUPERVISOR_FENCE_UNAVAILABLE";

/// Agent launch unavailable refusal code.
pub const AGENT_LAUNCH_UNAVAILABLE: &str = "AGENT_LAUNCH_UNAVAILABLE";

/// Request-id prefix of a lane oversight reminder or interrupt.
pub const LANE_OVERSIGHT_REQUEST_PREFIX: &str = "lane-oversight-";

/// Refusal codes that prove nothing was typed: each is decided before the first byte is
/// written. Only these release a dispatch; any other failure code may follow a write.
pub const PRE_WRITE_REFUSALS: &[&str] = &[
    "CONTROL_CONFLICT",
    "INVALID_REQUEST",
    "NOT_FOUND",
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

/// Longest refusal message kept, in characters: a hold detail is shown to the owner.
pub const REFUSAL_MESSAGE_MAX_CHARS: usize = 400;

/// The code of a refused delivery, and the target's own words for why, when it gave any.
#[derive(Debug, Clone, Default)]
pub struct RefusalCode {
    code: String,
    message: Option<String>,
}

impl RefusalCode {
    pub fn new(code: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: None,
        }
    }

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

    pub fn message(&self) -> Option<&str> {
        self.message.as_deref()
    }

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

/// What one delivery learned. Accepted and started are separate facts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Delivery {
    Unsupported { code: String },
    Refused { code: RefusalCode },
    Started(StartReceipt),
    Uncertain { accepted: bool, code: String },
}

impl Delivery {
    pub fn from_error_code(code: Option<&str>) -> Self {
        Self::from_error(code, None)
    }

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
            Some(code @ (PAIRED_HOST_CAPABILITY_UNAVAILABLE | OBSERVER_UNAVAILABLE)) => {
                Delivery::Unsupported {
                    code: code.to_owned(),
                }
            }
            Some(code) if PRE_WRITE_REFUSALS.contains(&code) => Delivery::Refused {
                code: RefusalCode::new(code).with_message(message),
            },
            Some(code) => Delivery::Uncertain {
                accepted: false,
                code: code.to_owned(),
            },
        }
    }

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

    pub fn refusal_message(&self) -> Option<&str> {
        match self {
            Delivery::Refused { code } => code.message(),
            _ => None,
        }
    }
}

/// Run id of a PTY turn: the pane's session, the observer epoch of the target daemon and the
/// sequence of the reading that started the turn.
pub fn pty_run_id(session_id: &str, instance: &str, sequence: u64) -> String {
    format!("pty:{session_id}:{instance}:{sequence}")
}

/// The observer epoch and start sequence of a [`pty_run_id`] minted for `session_id`.
pub fn pty_run_start<'a>(run_id: &'a str, session_id: &str) -> Option<(&'a str, u64)> {
    let rest = run_id.strip_prefix("pty:")?;
    let (rest, sequence) = rest.rsplit_once(':')?;
    let (session, instance) = rest.rsplit_once(':')?;
    if session != session_id || instance.is_empty() {
        return None;
    }
    Some((instance, sequence.parse().ok()?))
}

/// Maps a failed send's error text (`"{CODE} {message}"` from the daemon bridge) to an outcome.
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
            SEND_FAILED.to_owned()
        },
    }
}
