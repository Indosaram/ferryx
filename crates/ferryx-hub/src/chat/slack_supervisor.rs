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
//! - The conversation may call the typed work tools. The shared chat tools
//!   ([`super::work_tools::ChatWorkTools`]) answer them with the actor of the Slack turn in
//!   flight for that scope, never with anything the model supplied.
//! - Owner learning is recorded separately: only the owner's own text (no forwarded block,
//!   no quoted thread root, no attachment contents) is appended to the owner-message log, once
//!   per source message, and learned by the periodic owner-memory digest. Third-party context
//!   reaches the conversation fenced as untrusted.
//! - The reply never shows work as accepted unless admission persisted a goal in this turn:
//!   acknowledgments are rendered from the persisted outcome ([`super::owner_reply::render_reply`]).
use serde_json::Value;
use sqlx::SqlitePool;

use super::owner_turn::Conversation;
use super::slack_turn::{Admitted, SlackTurnConfig};
use super::{discord_supervisor, fence, owner_turn, router, slack_turn, transcript, turns};
use crate::supervisor::scope::ConversationScope;
use crate::supervisor::ChannelProvider;

mod ingress;
mod reply_text;
mod routing;

pub use ingress::*;
pub use reply_text::*;
pub use routing::*;

/// The error a supervisor conversation turn ends with when `/omo-stop` interrupts it.
const STOPPED: &str = "supervisor turn stopped by /omo-stop";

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
