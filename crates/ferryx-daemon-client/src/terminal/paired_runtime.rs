//! In-memory native relay ownership. No PTY, shell, or SSH launcher exists here.

#[cfg(feature = "local-split-qa")]
use crate::scoped_contracts::Epoch;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RetryOwnedResult {
    pub admitted: bool,
    pub owner_unavailable: bool,
    pub stale_tuple: bool,
    pub blocked: bool,
    pub affirmative_exit: bool,
    /// The owner's own reason for blocking (`CONTROL_CONFLICT`, `PAIRED_HOST_UNAUTHORIZED`, ...).
    /// The boolean alone cannot distinguish a revoked pairing from a protocol rejection, so the
    /// UI could only ever say "identity conflict". Carried verbatim to the pane.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_code: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairedRecoveryOutcome {
    pub backend_session_id: String,
    pub daemon_epoch: String,
    pub incarnation: String,
    pub generation: Option<u64>,
    pub state: String,
    pub blocked_reason: Option<String>,
    /// Who controls the pane, when the host named them in its `CONTROL_CONFLICT` refusal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder: Option<String>,
    /// The host announced that a user may take the pane over from its holder.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub takeover: bool,
    /// When the holder's user took the pane; 0 for a holder that attached by itself, none from an
    /// older owner that does not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub taken_generation: Option<u64>,
    pub exit_code: Option<i32>,
}

impl PairedRecoveryOutcome {
    /// Whether another device controls the pane: its host refused this one, or gave it away.
    pub fn held_elsewhere(&self) -> bool {
        matches!(
            self.blocked_reason.as_deref(),
            Some("CONTROL_CONFLICT" | "SESSION_OWNERSHIP_CHANGED")
        )
    }

    /// This outcome in the connection terms SSH panes report.
    pub fn connection(
        &self,
    ) -> (
        super::remote::RemoteConnectionState,
        Option<super::remote::RemoteFailure>,
    ) {
        use super::remote::{RemoteConnectionState, RemoteFailure, RemoteFailureKind};
        if let Some(reason) = self
            .blocked_reason
            .as_deref()
            .filter(|code| is_remote_session_gone_code(code))
        {
            return (
                RemoteConnectionState::Expired,
                Some(RemoteFailure::new(RemoteFailureKind::Expired, reason)),
            );
        }
        let state = match self.state.as_str() {
            "proxy_attached" => RemoteConnectionState::Connected,
            "affirmative_exit" => RemoteConnectionState::Expired,
            "blocked" => RemoteConnectionState::Disconnected,
            _ => RemoteConnectionState::Reconnecting,
        };
        let reason = self
            .blocked_reason
            .clone()
            .or_else(|| (self.state == "blocked").then(|| "blocked".to_owned()));
        let failure = reason.map(|message| RemoteFailure {
            kind: RemoteFailureKind::Disconnected,
            message,
            holder: self.holder.clone(),
            takeover: self.takeover,
            taken_generation: self.taken_generation,
        });
        (state, failure)
    }
}

/// Connection status of a paired proxy, as `RemoteSessionDetails` answers it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairedSessionStatus {
    pub state: super::remote::RemoteConnectionState,
    pub generation: u64,
    pub failure: Option<super::remote::RemoteFailure>,
    /// Set when the target restored the pane under a new session: the client moves it there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replacement: Option<PairedReplacement>,
    /// Set when the target owns this pane and runs nothing for it: the pane ended there, and no
    /// client may resume it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_on_target: Option<TargetPaneEnd>,
    /// Set when the target still lists the pane but could not restore it, with the reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continuity: Option<crate::daemon::protocol::PaneContinuity>,
}

/// What a target that restores its panes recorded about one it no longer has.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TargetPaneEnd {
    /// The session's exit is on record.
    Ended,
    /// The target's records hold the pane as closed.
    Closed,
}

/// The paired proxy that now serves a pane whose target session was replaced.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairedReplacement {
    pub session_id: String,
    /// The target daemon's epoch, which a proxy pane is bound to.
    pub daemon_epoch: String,
    pub incarnation: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continuity: Option<crate::daemon::protocol::PaneContinuity>,
}

impl PairedSessionStatus {
    /// The target's daemon is known but no proxy runs for it here; a retry installs one.
    pub fn owner_unavailable() -> Self {
        Self {
            state: super::remote::RemoteConnectionState::Disconnected,
            generation: 0,
            failure: Some(super::remote::RemoteFailure::new(
                super::remote::RemoteFailureKind::Disconnected,
                "OWNER_UNAVAILABLE",
            )),
            replacement: None,
            ended_on_target: None,
            continuity: None,
        }
    }
}

/// Codes proving the remote daemon no longer holds this exact target session (e.g. remote host
/// rebooted, daemon restarted with a new epoch, or PTY was reaped). Retrying attach can never
/// succeed; the UI transitions the pane to `REMOTE_SESSION_GONE` so it can auto-resume or respawn.
pub fn is_remote_session_gone_code(code: &str) -> bool {
    matches!(
        code,
        "SESSION_EXPIRED" | "SESSION_NOT_FOUND" | "STALE_EPOCH"
    )
}

impl From<&PairedRecoveryOutcome> for PairedSessionStatus {
    fn from(outcome: &PairedRecoveryOutcome) -> Self {
        use super::remote::RemoteConnectionState;
        let (mut state, failure) = outcome.connection();
        if state == RemoteConnectionState::Connected && outcome.generation.is_none() {
            state = RemoteConnectionState::Reconnecting;
        }
        Self {
            state,
            generation: outcome.generation.unwrap_or(0),
            failure,
            replacement: None,
            ended_on_target: None,
            continuity: None,
        }
    }
}

#[cfg(feature = "local-split-qa")]
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairedDialAudit {
    pub identity: PairedRecoveryOutcome,
    pub pending_dial: bool,
    pub cancellation_count: u64,
    pub recovery_attempts: u64,
    pub replay_cursor: Option<Epoch>,
    pub recovery_event_start_sequence: u64,
    pub recovery_events: Vec<PairedRecoveryAttemptReceipt>,
}

#[cfg(feature = "local-split-qa")]
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairedRecoveryAttemptReceipt {
    pub sequence: u64,
    pub backend_session_id: String,
    pub host_id: String,
    pub target: crate::remote::machine_protocol::RemoteTerminalTarget,
    pub incarnation: String,
    pub generation: Option<u64>,
    pub replay_cursor: Option<Epoch>,
    pub kind: String,
    pub failure_code: Option<String>,
}

impl RetryOwnedResult {
    pub fn admitted() -> Self {
        Self {
            admitted: true,
            owner_unavailable: false,
            stale_tuple: false,
            blocked: false,
            affirmative_exit: false,
            blocked_code: None,
        }
    }
    pub fn owner_unavailable() -> Self {
        Self {
            admitted: false,
            owner_unavailable: true,
            stale_tuple: false,
            blocked: false,
            affirmative_exit: false,
            blocked_code: None,
        }
    }
    pub fn stale_tuple() -> Self {
        Self {
            admitted: false,
            owner_unavailable: false,
            stale_tuple: true,
            blocked: false,
            affirmative_exit: false,
            blocked_code: None,
        }
    }
    pub fn blocked(code: &str) -> Self {
        Self {
            admitted: false,
            owner_unavailable: false,
            stale_tuple: false,
            blocked: true,
            affirmative_exit: false,
            blocked_code: Some(code.to_owned()),
        }
    }
    pub fn affirmative_exit() -> Self {
        Self {
            admitted: false,
            owner_unavailable: false,
            stale_tuple: false,
            blocked: false,
            affirmative_exit: true,
            blocked_code: None,
        }
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn protocol_flags_valid(&self) -> bool {
        [
            self.admitted,
            self.owner_unavailable,
            self.stale_tuple,
            self.blocked,
            self.affirmative_exit,
        ]
        .into_iter()
        .filter(|flag| *flag)
        .count()
            == 1
    }
}
