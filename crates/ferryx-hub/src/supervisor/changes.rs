//! Change notification for the supervisor views. Every store write that changes what a goal
//! receipt shows (run state, revision, waits, next trigger, dispatch stage) announces the goal
//! id here after its commit, whoever made it: an owner request, the dispatcher, a worker
//! receipt, the wake scheduler or restart reconciliation. An app request the hub runs again
//! announces the transcript rows it stores the same way. The daemon forwards announcements
//! to the desktop and phone as `supervisor_changed` (see `hub_runtime`), so a view refetches
//! when the hub changes something by itself, not only after the owner's own action.
//!
//! One hub generation owns one [`Changes`] (in its [`super::runtime::SupervisorRuntime`]): its
//! writers announce on it and its forwarder subscribes to it, so a forwarder of a later
//! generation hears that generation's writes and an ended one hears nothing more.
//!
//! In-process only: a write made in another process (`ferryx-cli mcp`) is not announced here;
//! the owner-request adapters publish for theirs. Without a subscriber an announcement is
//! dropped, which is correct: the views read durable rows when they refetch.
use tokio::sync::broadcast;

/// Announcements a slow forwarder may fall behind by before it is told it lagged (and then
/// refetches everything once).
const CAPACITY: usize = 256;

/// What changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// The receipt of the goal with this id.
    Goal(String),
    /// The app transcript, by the app request with this id.
    Converse(String),
}

/// One generation's change channel.
pub struct Changes(broadcast::Sender<Change>);

impl Changes {
    pub(crate) fn new() -> Self {
        Self(broadcast::channel(CAPACITY).0)
    }

    /// Subscribe before reading state, so a change committed after the read is not lost.
    pub fn subscribe(&self) -> broadcast::Receiver<Change> {
        self.0.subscribe()
    }

    /// Announce that `goal_id`'s receipt may have changed. Call only after the write committed.
    pub fn announce(&self, goal_id: &str) {
        // No receiver is not an error: nobody is showing the goal.
        let _ = self.0.send(Change::Goal(goal_id.to_owned()));
    }

    /// Announce that the app request `request_id` stored a transcript row.
    pub(crate) fn announce_converse(&self, request_id: &str) {
        let _ = self.0.send(Change::Converse(request_id.to_owned()));
    }
}
