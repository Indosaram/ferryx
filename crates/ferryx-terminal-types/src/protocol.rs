//! Daemon protocol types that both terminals use. `daemon::protocol` re-exports them.

use serde::{Deserialize, Serialize};

/// The authoritative 7-field attach/presentation tuple connecting visual state to PTY backend:
/// (backendSessionId, incarnation, daemonEpoch, frontendSessionId, paneIdentity, bindingKey, attemptGeneration)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PaneAttachTuple {
    pub backend_session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incarnation: Option<String>,
    pub daemon_epoch: String,
    pub frontend_session_id: String,
    pub pane_identity: String,
    pub binding_key: String,
    pub attempt_generation: u64,
}

impl PaneAttachTuple {
    pub fn is_recoverable_legacy(&self) -> bool {
        self.incarnation.is_none()
    }

    pub fn matches_presentation(&self, other: &PaneAttachTuple) -> bool {
        self.backend_session_id == other.backend_session_id
            && self.incarnation == other.incarnation
            && self.daemon_epoch == other.daemon_epoch
            && self.frontend_session_id == other.frontend_session_id
            && self.pane_identity == other.pane_identity
            && self.binding_key == other.binding_key
            && self.attempt_generation == other.attempt_generation
    }
}

/// Emitted strictly upon positive render completion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PanePresentationReceipt {
    pub attach_tuple: PaneAttachTuple,
    pub presented: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presentation_time_unix_ms: Option<u64>,
}

/// Who owns VT query replies (such as DSR/CPR, DA, DECRQM) for an attached session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum VtQueryOwnership {
    /// Legacy or unspecified: the attaching native surface answers live queries and, on fresh
    /// startup, also answers queries in the initial history snapshot.
    #[default]
    Client,
    /// The daemon already answered every VT query in the attached history snapshot, and hands live
    /// query ownership to the attaching native surface from `end_sequence` onward.
    ClientLiveOnly,
    /// The PTY-owning host answers both history and live VT queries; the attaching client must keep
    /// PTY writes suppressed so it never emits duplicate replies.
    Host,
}

impl VtQueryOwnership {
    pub fn is_default(&self) -> bool {
        matches!(self, Self::Client)
    }
}
