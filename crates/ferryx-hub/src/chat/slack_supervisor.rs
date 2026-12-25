//! Slack as a supervisor conversation and work entry (plan todo 11).
//!
//! An authenticated owner's Slack DM, or a message in a channel/thread the owner bound to the
//! supervisor (`supervisor_channel_bindings`), runs as a turn of the retained mhc conversation
//! for that scope instead of the omo app-server, also when no engine can take it (the owner is
//! told so). Every other allowed user keeps the omo path.
//!
//! - An owner-led thread binds itself: the owner's message that addresses the
//!   bot (an `app_mention`) and roots its thread (a top-level message, or a reply whose
//!   `parent_user_id` is the owner) creates the thread-scoped binding of that thread, never a
//!   channel-wide one. Nobody else's message creates or uses it.
//!
//! - Authorization is never widened: the message already passed `slack_turn::admit` (owner
//!   allowlist, channel scoping), and the sender must additionally be the owner of a
//!   supervisor identity (`slack:<team>:<user>`). A non-owner or an unbound channel returns
//!   `None`: no goal, no learned fact.
//! - The conversation may call the typed work tools. [`SlackWorkTools`] answers them through
//!   [`admission::handle_message`] with the actor of the Slack turn in flight for that scope,
//!   never with anything the model supplied.
//! - Owner learning is recorded separately: only the owner's own text (no forwarded block,
//!   no quoted thread root, no attachment contents) is appended to the owner-message log, once
//!   per source message, and learned by the periodic owner-memory digest. Third-party context
//!   reaches the conversation fenced as untrusted.
//! - The reply never shows work as accepted unless admission persisted a goal in this turn:
//!   acknowledgments are rendered from the persisted outcome ([`render_reply`]).
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use async_trait::async_trait;
use regex::Regex;
use serde_json::{json, Value};
use sqlx::SqlitePool;

use super::owner_turn::Conversation;
use super::slack_turn::{Admitted, SlackTurnConfig};
use super::{
    discord_supervisor, fence, owner_turn, reply, report_claims, router, slack_turn, transcript,
    turns,
};
use crate::meta::mhc_profile::ConversationScope;
use crate::meta::mhc_supervisor::{
    SessionTools, WorkToolCall, WorkToolHandler, WorkToolRejection, WorkToolRequest,
};
use crate::supervisor::admission::{self, ActorContext, OwnerChoices, SubmitOutcome};
use crate::supervisor::app_work::{submit_from_call, QuestionAnswer};
use crate::supervisor::{goal_of, ChannelProvider, RunState, SupervisorGoal};

mod ingress;
mod reply_text;
mod routing;
mod tools;
mod turn_records;

pub use ingress::*;
pub use reply_text::*;
pub use routing::*;
pub use turn_records::*;

/// Added to a reply that claims work was accepted, or that follows a tried submit, when
/// nothing was persisted.
pub const NO_GOAL_NOTICE: &str =
    "No work was registered for this message, so nothing was started. Ask again with the task you want done.";

/// The error a supervisor conversation turn ends with when `/omo-stop` interrupts it.
const STOPPED: &str = "supervisor turn stopped by /omo-stop";

/// A Slack turn in flight: its authenticated actor and what the work tools did for it.
struct TurnActor {
    actor: ActorContext,
    generation: u64,
    record: TurnRecord,
    question: Option<QuestionAnswer>,
}

/// Registers the actor of one Slack turn for its conversation scope; dropped with the turn.
/// Drop removes only its own registration, never a newer turn's.
struct TurnGuard {
    key: String,
    generation: u64,
}

/// The supervisor's typed work tools for Slack conversations. A request from a scope with no
/// Slack turn in flight is rejected: there is no authenticated actor to act for.
pub struct SlackWorkTools {
    pool: SqlitePool,
    /// The hub generation the tools act in: admissions and corrections write through it.
    runtime: Arc<crate::supervisor::SupervisorRuntime>,
    sessions: Option<Arc<SessionTools>>,
}

/// The owner's Slack message a profile routes to a lane pane:
/// it keeps its routing (it is addressed to that lane), and the owner still gets a read
/// receipt, an obligation and an answer saying where it went.
pub(crate) struct LaneMessage {
    channel: String,
    ts: String,
    thread: String,
    request: crate::supervisor::obligations::OpenRequest,
    pane: String,
    language: crate::supervisor::obligations::OwnerLanguage,
}

#[cfg(test)]
mod tests;
