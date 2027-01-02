//! Pure supervisor wire DTOs, status-code mappings, panel contract, and push policy.

pub mod panel_contract;
pub mod push_policy;
pub mod recovery;

/// Capability name advertised when a peer supports coding-agent memory sync in peer exchange.
pub const SUPERVISOR_AGENT_MEMORY_SYNC_CAPABILITY: &str = "supervisorAgentMemorySyncV1";

use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::goals::RequirementSpec;
use crate::holder::{
    SUPERVISOR_DAEMON_TOO_OLD, SUPERVISOR_HOLDER_OUTDATED, SUPERVISOR_HOLDER_REPAIR_REQUIRED,
    SUPERVISOR_HOLDER_UNREACHABLE, SUPERVISOR_NOT_HOSTED, SUPERVISOR_PEER_TOO_OLD,
    SUPERVISOR_STANDBY,
};
use crate::supervisor_home::InvalidSupervisorId;
use crate::ProtoError;

/// One open reason why a goal does not move, as every client shows it. A client that does not
/// know a kind or an action leaves it out and shows the goal's detail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GoalBlock {
    pub kind: String,
    pub releaser: String,
    pub since_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub actions: Vec<String>,
}

pub const SETUP_CONFLICT: &str = "SETUP_CONFLICT";
pub const SESSION_ALREADY_BOUND: &str = "SESSION_ALREADY_BOUND";
pub const SUPERVISOR_OWNED: &str = "SUPERVISOR_OWNED";
pub const DEFAULT_STALL_SECS: i64 = 300;
pub const BATCH_WINDOW_SECS: i64 = 30;
pub const TURN_LIMIT: &str = "TURN_LIMIT";
pub const HOLD_UNCONFIRMED: &str = "HOLD_UNCONFIRMED";
pub const MEMORY_CONTENT_RETAINED: &str = "MEMORY_CONTENT_RETAINED";
pub const MEMORY_REFUSED: &str = "MEMORY_REFUSED";
pub const SUPERVISOR_CHECK_INVALID: &str = "SUPERVISOR_CHECK_INVALID";
pub const SCOPE_NEEDS_OWNER: &str = "SCOPE_NEEDS_OWNER";
pub const LEGACY_LANE_LIVE: &str = "LEGACY_LANE_LIVE";
pub const LEGACY_TERMS_CHANGED: &str = "LEGACY_TERMS_CHANGED";
pub const LEGACY_GOAL_OFF: &str = "LEGACY_GOAL_OFF";
pub const SUPERVISOR_GOAL_LIVE: &str = "SUPERVISOR_GOAL_LIVE";
pub const LEGACY_DONE_CHECK_INVALID: &str = "LEGACY_DONE_CHECK_INVALID";
pub const NOTHING_TO_RELEASE: &str = "NOTHING_TO_RELEASE";

/// How one execution target runs a worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionKind {
    Pty,
    Mhc,
}

impl ExecutionKind {
    pub const ALL: &[ExecutionKind] = &[ExecutionKind::Pty, ExecutionKind::Mhc];

    pub fn as_str(self) -> &'static str {
        match self {
            ExecutionKind::Pty => "pty",
            ExecutionKind::Mhc => "mhc",
        }
    }
}

impl std::fmt::Display for ExecutionKind {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for ExecutionKind {
    type Err = ProtoError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text {
            "pty" => Ok(ExecutionKind::Pty),
            "mhc" => Ok(ExecutionKind::Mhc),
            other => Err(ProtoError::Unknown {
                kind: "execution kind",
                value: other.to_owned(),
            }),
        }
    }
}

/// What a worker may do under a grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationClass {
    Edit,
    Test,
    /// A local commit. Pushing is [`OperationClass::Push`].
    Commit,
    Push,
    Publish,
    Spend,
    Destructive,
}

impl OperationClass {
    pub const ALL: &[OperationClass] = &[
        OperationClass::Edit,
        OperationClass::Test,
        OperationClass::Commit,
        OperationClass::Push,
        OperationClass::Publish,
        OperationClass::Spend,
        OperationClass::Destructive,
    ];

    /// What an owner's natural-language execution request grants by itself. Push, publication,
    /// spending and destructive changes always need an explicit owner choice.
    pub const BASELINE: &[OperationClass] = &[
        OperationClass::Edit,
        OperationClass::Test,
        OperationClass::Commit,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            OperationClass::Edit => "edit",
            OperationClass::Test => "test",
            OperationClass::Commit => "commit",
            OperationClass::Push => "push",
            OperationClass::Publish => "publish",
            OperationClass::Spend => "spend",
            OperationClass::Destructive => "destructive",
        }
    }
}

/// The model's `submit_work` arguments. Untrusted: they can narrow the work, never widen it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct SubmitWork {
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub host_id: Option<String>,
    #[serde(default)]
    pub kind: Option<ExecutionKind>,
    pub title: String,
    /// The first worker instruction. The owner's verbatim request and the grant are appended.
    pub instruction: String,
    pub requirements: Vec<RequirementSpec>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub operations: Vec<OperationClass>,
    #[serde(default)]
    pub turn_limit: Option<u32>,
}

/// An explicit adoption of one legacy lane. Nothing is revived without it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct AdoptWork {
    pub lane_key: String,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub host_id: Option<String>,
    #[serde(default)]
    pub requirements: Vec<RequirementSpec>,
}

/// An explicit adoption of one old channel session as one new goal contract.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct AdoptSession {
    pub session_key: String,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub host_id: Option<String>,
    pub title: String,
    pub instruction: String,
    pub requirements: Vec<RequirementSpec>,
    #[serde(default)]
    pub operations: Vec<OperationClass>,
}

/// The supported supervisor request actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Message,
    Submit,
    Adopt,
    Correct,
    Pause,
    Resume,
    Cancel,
    Approve,
    Retry,
    ResolveDelivery,
    Teach,
    Forget,
    Depend,
    LessonsList,
    LessonRetire,
    LessonPin,
    ReportRulesList,
    ReportRuleClose,
}

impl Action {
    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "message" => Self::Message,
            "submit" => Self::Submit,
            "adopt" => Self::Adopt,
            "correct" => Self::Correct,
            "pause" => Self::Pause,
            "resume" => Self::Resume,
            "cancel" => Self::Cancel,
            "approve" => Self::Approve,
            "retry" => Self::Retry,
            "resolve_delivery" => Self::ResolveDelivery,
            "teach" => Self::Teach,
            "forget" => Self::Forget,
            "depend" => Self::Depend,
            "lessons_list" => Self::LessonsList,
            "lesson_retire" => Self::LessonRetire,
            "lesson_pin" => Self::LessonPin,
            "report_rules_list" => Self::ReportRulesList,
            "report_rule_close" => Self::ReportRuleClose,
            _ => return None,
        })
    }

    pub fn needs_owner_authority(self) -> bool {
        self.targets_goal()
            || matches!(
                self,
                Self::Teach
                    | Self::Forget
                    | Self::LessonsList
                    | Self::LessonRetire
                    | Self::LessonPin
                    | Self::ReportRulesList
                    | Self::ReportRuleClose
            )
    }

    pub fn targets_goal(self) -> bool {
        matches!(
            self,
            Self::Correct
                | Self::Pause
                | Self::Resume
                | Self::Cancel
                | Self::Approve
                | Self::Retry
                | Self::ResolveDelivery
                | Self::Depend
        )
    }
}

/// Wire HTTP status code for a supervisor refusal code.
pub fn status_for_code(code: &str) -> u16 {
    match code {
        "INVALID_REQUEST"
        | "WAIT_CYCLE"
        | "CROSS_OWNER"
        | InvalidSupervisorId::CODE
        | LEGACY_DONE_CHECK_INVALID => 400,
        "SUPERVISOR_INSTRUCTION_REQUIRED" | SUPERVISOR_CHECK_INVALID => 400,
        "UNAUTHORIZED" | "FORBIDDEN" => 403,
        "NOT_FOUND" => 404,
        HOLD_UNCONFIRMED => 503,
        "REVISION_CONFLICT"
        | "NO_LIVE_RUN"
        | "DISPATCH_IN_FLIGHT"
        | "SUPERSEDED"
        | "REQUEST_CONFLICT"
        | "ILLEGAL_TRANSITION"
        | "GOAL_CLOSED"
        | "STALE_GENERATION"
        | "DISPATCH_PENDING"
        | "NOT_CLAIMABLE"
        | "RECEIPT_OUT_OF_ORDER"
        | "RUN_MISMATCH"
        | "SESSION_MISMATCH"
        | "TURN_IN_FLIGHT"
        | "HARNESS_IN_USE"
        | NOTHING_TO_RELEASE
        | "INSTRUCTION_TOO_LONG"
        | MEMORY_CONTENT_RETAINED
        | MEMORY_REFUSED
        | SUPERVISOR_OWNED
        | SETUP_CONFLICT
        | SCOPE_NEEDS_OWNER
        | LEGACY_LANE_LIVE
        | LEGACY_TERMS_CHANGED
        | LEGACY_GOAL_OFF
        | SUPERVISOR_STANDBY
        | SUPERVISOR_NOT_HOSTED
        | SUPERVISOR_DAEMON_TOO_OLD
        | SUPERVISOR_PEER_TOO_OLD
        | SUPERVISOR_HOLDER_OUTDATED
        | SUPERVISOR_HOLDER_REPAIR_REQUIRED
        | "REMOTE_HOST_UNMAPPED"
        | "SUPERVISOR_SESSION_UNKNOWN"
        | "SUPERVISOR_SESSION_NOT_OWNED"
        | "SUPERVISOR_PROJECT_UNKNOWN"
        | "SUPERVISOR_IDENTITY_MISSING"
        | SUPERVISOR_GOAL_LIVE
        | TURN_LIMIT => 409,
        "INVALID_STATE" => 409,
        "STORAGE" | "INTERNAL" => 500,
        "CAPABILITY_UNAVAILABLE" | "HUB_FEATURE_NOT_COMPILED" => 501,
        "SUPERVISOR_UNAVAILABLE"
        | "JUDGE_UNAVAILABLE"
        | "INVENTORY_INCOMPLETE"
        | SUPERVISOR_HOLDER_UNREACHABLE => 503,
        "SUPERVISOR_FLEET_UNAVAILABLE" | "SUPERVISOR_SESSIONS_UNAVAILABLE" => 503,
        // A reply wait ended by a daemon handover: retryable with the same request id.
        "SUPERVISOR_REPLY_HANDED_OVER" => 503,
        code if code.starts_with("MHC_") || code.starts_with("MEMORY_") => 503,
        "HISTORY_THREAD_NOT_FOUND" => 404,
        crate::supervisor_chat::CHAT_TURN_RETIRED => 410,
        "HISTORY_NOT_CONTINUABLE"
        | "HISTORY_FOLDER_GONE"
        | "HISTORY_FOLDER_UNSHOWABLE"
        | "PANE_AGENT_UNSUPPORTED"
        | "PANE_AGENT_NOT_INSTALLED"
        | "PANE_LAUNCH_CHOICE_UNSUPPORTED" => 409,
        "PANE_HOST_FAILED" => 503,
        _ => 500,
    }
}

/// One owner message sent to the supervisor's app-channel conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ConverseInput {
    pub text: String,
    /// `@session` mentions: SessionRefs the owner's text addresses.
    #[serde(default)]
    pub mentions: Vec<String>,
    pub request_id: String,
    #[serde(default)]
    pub question_id: Option<String>,
}
