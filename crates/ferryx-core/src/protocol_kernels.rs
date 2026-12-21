//! Pure state-transition kernels for:
//! 1. `SessionLifecycleRegistry` (deterministic timestamp-based idle/hibernation decisions)
//! 2. `AgentState` origin-precedence transitions
//! 3. `RemoteDesktopLock` epoch fencing

use std::collections::BTreeMap;
use std::fmt;

#[cfg(all(feature = "serde", not(kani)))]
use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// 1. Session Lifecycle Kernel
// ---------------------------------------------------------------------------

/// Resource lifecycle of a logical terminal/agent session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(all(feature = "serde", not(kani)), derive(Serialize, Deserialize))]
#[cfg_attr(all(feature = "serde", not(kani)), serde(rename_all = "camelCase"))]
pub enum SessionProcessState {
    Standby,
    Running,
    Hibernated,
    Suspended,
}

impl Default for SessionProcessState {
    fn default() -> Self {
        Self::Standby
    }
}

/// Deterministic lifecycle record parameterized by an opaque monotonic timestamp (`u64` ms/ns).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionLifecycleRecordKernel {
    pub state: SessionProcessState,
    pub active: bool,
    pub idle_since: Option<u64>,
}

impl Default for SessionLifecycleRecordKernel {
    fn default() -> Self {
        Self {
            state: SessionProcessState::Standby,
            active: false,
            idle_since: None,
        }
    }
}

/// Pure, deterministic session lifecycle registry using caller-supplied `u64` timestamps.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SessionLifecycleRegistryKernel {
    records: BTreeMap<String, SessionLifecycleRecordKernel>,
}

impl SessionLifecycleRegistryKernel {
    pub fn insert_standby(&mut self, session_id: impl Into<String>) {
        self.records
            .insert(session_id.into(), SessionLifecycleRecordKernel::default());
    }

    pub fn mark_running(&mut self, session_id: impl Into<String>) {
        let record = self.records.entry(session_id.into()).or_default();
        record.state = SessionProcessState::Running;
        record.idle_since = None;
    }

    pub fn mark_hibernated(&mut self, session_id: impl Into<String>) {
        let record = self.records.entry(session_id.into()).or_default();
        record.state = SessionProcessState::Hibernated;
        record.idle_since = None;
    }

    pub fn mark_suspended(&mut self, session_id: impl Into<String>) {
        let record = self.records.entry(session_id.into()).or_default();
        record.state = SessionProcessState::Suspended;
        record.idle_since = None;
    }

    pub fn set_active(&mut self, session_id: &str, active: bool) {
        let record = self.records.entry(session_id.to_owned()).or_default();
        record.active = active;
    }

    pub fn mark_idle_at(&mut self, session_id: &str, now: u64) {
        let record = self.records.entry(session_id.to_owned()).or_default();
        if record.state == SessionProcessState::Running && record.idle_since.is_none() {
            record.idle_since = Some(now);
        }
    }

    pub fn mark_busy(&mut self, session_id: &str) {
        if let Some(record) = self.records.get_mut(session_id) {
            record.idle_since = None;
        }
    }

    pub fn state(&self, session_id: &str) -> Option<SessionProcessState> {
        self.records.get(session_id).map(|record| record.state)
    }

    pub fn remove(&mut self, session_id: &str) -> Option<SessionLifecycleRecordKernel> {
        self.records.remove(session_id)
    }

    pub fn hibernation_candidates_at(&self, now: u64, idle_timeout: u64) -> Vec<String> {
        self.records
            .iter()
            .filter_map(|(session_id, record)| {
                let idle_since = record.idle_since?;
                (record.state == SessionProcessState::Running
                    && !record.active
                    && now.saturating_sub(idle_since) >= idle_timeout)
                    .then(|| session_id.clone())
            })
            .collect()
    }
}

// ---------------------------------------------------------------------------
// 2. Agent State Origin-Precedence Kernel
// ---------------------------------------------------------------------------

/// Who produced an agent-state report or release.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[cfg_attr(all(feature = "serde", not(kani)), derive(Serialize, Deserialize))]
#[cfg_attr(all(feature = "serde", not(kani)), serde(rename_all = "camelCase"))]
pub enum AgentStateOrigin {
    /// The agent reported its own state through the Ferryx extension. Authoritative.
    #[default]
    Agent,
    /// The daemon observed the agent process leave this PTY; the reported state is a release.
    ProcessReleased,
    /// The daemon observed an agent process running in this PTY again. Carries no new activity.
    ProcessObserved,
    /// The user reset this session's activity by hand.
    ManualReset,
}

impl AgentStateOrigin {
    /// A frame from the agent itself is the wire default, so it is omitted when serializing and
    /// absence decodes back to it.
    pub fn is_self_reported(&self) -> bool {
        matches!(self, AgentStateOrigin::Agent)
    }

    /// Returns whether observing a foreground agent process should re-arm screen inference
    /// given the session's previous state origin.
    pub fn should_rearm_on_foreground_observed(self) -> bool {
        matches!(self, AgentStateOrigin::ProcessReleased)
    }
}

/// Pure decision returned by [`resolve_agent_state_origin_transition`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentStateTransitionDecision {
    /// Accept the incoming origin as the new authoritative state origin.
    Accept(AgentStateOrigin),
    /// Ignore the incoming update and retain the previous state unchanged.
    Ignore,
}

/// Resolves whether an incoming state update with `incoming_origin` should replace
/// `previous_origin`.
///
/// Precedence rules matching `src-tauri/src/daemon/agent_state.rs`:
/// - `Agent`, `ManualReset`, and `ProcessReleased` are always accepted canonically.
/// - `ProcessObserved` only transitions out of `ProcessReleased` so authoritative
///   self-reported or manually reset states are never clobbered by a process sighting.
pub fn resolve_agent_state_origin_transition(
    previous_origin: Option<AgentStateOrigin>,
    incoming_origin: AgentStateOrigin,
) -> AgentStateTransitionDecision {
    match incoming_origin {
        AgentStateOrigin::ProcessObserved => match previous_origin {
            Some(prev) if prev.should_rearm_on_foreground_observed() => {
                AgentStateTransitionDecision::Accept(AgentStateOrigin::ProcessObserved)
            }
            _ => AgentStateTransitionDecision::Ignore,
        },
        other => AgentStateTransitionDecision::Accept(other),
    }
}

/// Resolves a legacy (predecessor) baseline frame: accepted only when no state
/// has been retained for the session yet.
pub fn resolve_legacy_baseline_transition(
    has_existing: bool,
    incoming_origin: AgentStateOrigin,
) -> AgentStateTransitionDecision {
    if has_existing {
        AgentStateTransitionDecision::Ignore
    } else {
        AgentStateTransitionDecision::Accept(incoming_origin)
    }
}

/// Pure agent state machine pairing producer origin with derived `running` state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AgentStateMachine {
    origin: Option<AgentStateOrigin>,
    running: bool,
}

impl AgentStateMachine {
    pub const fn new() -> Self {
        Self {
            origin: None,
            running: false,
        }
    }

    pub const fn origin(&self) -> Option<AgentStateOrigin> {
        self.origin
    }

    pub const fn running(&self) -> bool {
        self.running
    }

    pub fn apply_transition(
        &mut self,
        incoming_origin: AgentStateOrigin,
    ) -> AgentStateTransitionDecision {
        let decision = resolve_agent_state_origin_transition(self.origin, incoming_origin);
        if let AgentStateTransitionDecision::Accept(accepted) = decision {
            self.origin = Some(accepted);
            self.running = matches!(
                accepted,
                AgentStateOrigin::Agent | AgentStateOrigin::ProcessObserved
            );
        }
        decision
    }

    pub fn apply_legacy_baseline(
        &mut self,
        incoming_origin: AgentStateOrigin,
    ) -> AgentStateTransitionDecision {
        let decision = resolve_legacy_baseline_transition(self.origin.is_some(), incoming_origin);
        if let AgentStateTransitionDecision::Accept(accepted) = decision {
            self.origin = Some(accepted);
            self.running = matches!(
                accepted,
                AgentStateOrigin::Agent | AgentStateOrigin::ProcessObserved
            );
        }
        decision
    }
}

/// Pure transition function returning both the decision and the updated
/// `(origin, running)` state machine snapshot.
pub fn apply_agent_state_transition(
    current: AgentStateMachine,
    incoming_origin: AgentStateOrigin,
) -> (AgentStateTransitionDecision, AgentStateMachine) {
    let mut next = current;
    let decision = next.apply_transition(incoming_origin);
    (decision, next)
}

// ---------------------------------------------------------------------------
// 3. RemoteDesktopLock Epoch Fencing Kernel
// ---------------------------------------------------------------------------

/// Errors returned when an epoch-fenced desktop lock operation is rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EpochFenceError {
    StaleEpoch { current: u64, received: u64 },
    AlreadyLocked { current: u64 },
    NotLocked,
}

impl fmt::Display for EpochFenceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StaleEpoch { current, received } => {
                write!(f, "stale epoch: current is {current}, received {received}")
            }
            Self::AlreadyLocked { current } => {
                write!(f, "lock already held at epoch {current}")
            }
            Self::NotLocked => write!(f, "lock is not currently held"),
        }
    }
}

impl std::error::Error for EpochFenceError {}

/// Pure epoch-fencing state machine for remote desktop ownership / pairing publication.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemoteDesktopLock {
    current_epoch: u64,
    locked_epoch: Option<u64>,
}

impl Default for RemoteDesktopLock {
    fn default() -> Self {
        Self::new(0)
    }
}

impl RemoteDesktopLock {
    pub const fn new(initial_epoch: u64) -> Self {
        Self {
            current_epoch: initial_epoch,
            locked_epoch: None,
        }
    }

    pub const fn current_epoch(&self) -> u64 {
        self.current_epoch
    }

    pub const fn locked_epoch(&self) -> Option<u64> {
        self.locked_epoch
    }

    pub const fn is_locked(&self) -> bool {
        self.locked_epoch.is_some()
    }

    /// Acquires the lock for `epoch`, strictly rejecting stale epochs or double acquisition.
    pub fn acquire(&mut self, epoch: u64) -> Result<(), EpochFenceError> {
        if epoch < self.current_epoch {
            return Err(EpochFenceError::StaleEpoch {
                current: self.current_epoch,
                received: epoch,
            });
        }
        if let Some(holder) = self.locked_epoch {
            if holder >= epoch {
                return Err(EpochFenceError::AlreadyLocked { current: holder });
            }
        }
        self.current_epoch = epoch;
        self.locked_epoch = Some(epoch);
        Ok(())
    }

    /// Validates that `epoch` matches the currently held lock.
    pub fn validate_epoch(&self, epoch: u64) -> Result<(), EpochFenceError> {
        let Some(holder) = self.locked_epoch else {
            return Err(EpochFenceError::NotLocked);
        };
        if epoch != holder {
            return Err(EpochFenceError::StaleEpoch {
                current: holder,
                received: epoch,
            });
        }
        Ok(())
    }

    /// Releases the lock only if `epoch` matches the current holder.
    pub fn release(&mut self, epoch: u64) -> Result<(), EpochFenceError> {
        self.validate_epoch(epoch)?;
        self.locked_epoch = None;
        Ok(())
    }

    /// Compare-and-clear helper matching `remote/state.rs`: clears the lock only
    /// when held by `epoch`, returning `true` if cleared.
    pub fn clear_if_epoch(&mut self, epoch: u64) -> bool {
        if self.locked_epoch == Some(epoch) {
            self.locked_epoch = None;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lifecycle_kernel_hibernation_rules() {
        let mut reg = SessionLifecycleRegistryKernel::default();
        reg.insert_standby("bg");
        reg.mark_running("bg");
        reg.mark_idle_at("bg", 100);

        reg.mark_running("active");
        reg.mark_idle_at("active", 100);
        reg.set_active("active", true);

        reg.mark_running("busy");
        reg.mark_idle_at("busy", 100);
        reg.mark_busy("busy");

        assert!(reg.hibernation_candidates_at(199, 100).is_empty());
        assert_eq!(reg.hibernation_candidates_at(200, 100), vec!["bg"]);
    }

    #[test]
    fn agent_state_origin_precedence() {
        assert_eq!(
            resolve_agent_state_origin_transition(
                Some(AgentStateOrigin::ProcessReleased),
                AgentStateOrigin::ProcessObserved
            ),
            AgentStateTransitionDecision::Accept(AgentStateOrigin::ProcessObserved)
        );
        assert_eq!(
            resolve_agent_state_origin_transition(
                Some(AgentStateOrigin::Agent),
                AgentStateOrigin::ProcessObserved
            ),
            AgentStateTransitionDecision::Ignore
        );
        assert_eq!(
            resolve_agent_state_origin_transition(None, AgentStateOrigin::ProcessObserved),
            AgentStateTransitionDecision::Ignore
        );
        assert_eq!(
            resolve_agent_state_origin_transition(
                Some(AgentStateOrigin::Agent),
                AgentStateOrigin::ManualReset
            ),
            AgentStateTransitionDecision::Accept(AgentStateOrigin::ManualReset)
        );
        assert_eq!(
            resolve_legacy_baseline_transition(true, AgentStateOrigin::Agent),
            AgentStateTransitionDecision::Ignore
        );
        assert_eq!(
            resolve_legacy_baseline_transition(false, AgentStateOrigin::Agent),
            AgentStateTransitionDecision::Accept(AgentStateOrigin::Agent)
        );

        let mut sm = AgentStateMachine::new();
        assert_eq!(sm.origin(), None);
        assert!(!sm.running());
        assert_eq!(
            sm.apply_legacy_baseline(AgentStateOrigin::Agent),
            AgentStateTransitionDecision::Accept(AgentStateOrigin::Agent)
        );
        assert_eq!(sm.origin(), Some(AgentStateOrigin::Agent));
        assert!(sm.running());

        let (dec, sm2) = apply_agent_state_transition(sm, AgentStateOrigin::ProcessObserved);
        assert_eq!(dec, AgentStateTransitionDecision::Ignore);
        assert_eq!(sm2, sm);

        let (dec, sm3) = apply_agent_state_transition(sm2, AgentStateOrigin::ProcessReleased);
        assert_eq!(
            dec,
            AgentStateTransitionDecision::Accept(AgentStateOrigin::ProcessReleased)
        );
        assert_eq!(sm3.origin(), Some(AgentStateOrigin::ProcessReleased));
        assert!(!sm3.running());

        let (dec, sm4) = apply_agent_state_transition(sm3, AgentStateOrigin::ProcessObserved);
        assert_eq!(
            dec,
            AgentStateTransitionDecision::Accept(AgentStateOrigin::ProcessObserved)
        );
        assert_eq!(sm4.origin(), Some(AgentStateOrigin::ProcessObserved));
        assert!(sm4.running());

        let (dec, sm5) = apply_agent_state_transition(sm4, AgentStateOrigin::ManualReset);
        assert_eq!(
            dec,
            AgentStateTransitionDecision::Accept(AgentStateOrigin::ManualReset)
        );
        assert_eq!(sm5.origin(), Some(AgentStateOrigin::ManualReset));
        assert!(!sm5.running());
    }

    #[test]
    fn remote_desktop_lock_epoch_fencing() {
        let mut lock = RemoteDesktopLock::new(1);
        assert_eq!(
            lock.acquire(0),
            Err(EpochFenceError::StaleEpoch {
                current: 1,
                received: 0
            })
        );
        assert_eq!(lock.acquire(1), Ok(()));
        assert_eq!(
            lock.acquire(1),
            Err(EpochFenceError::AlreadyLocked { current: 1 })
        );
        assert_eq!(lock.validate_epoch(1), Ok(()));
        assert_eq!(
            lock.validate_epoch(2),
            Err(EpochFenceError::StaleEpoch {
                current: 1,
                received: 2
            })
        );
        // Newer epoch supersedes stale lock
        assert_eq!(lock.acquire(2), Ok(()));
        assert!(!lock.clear_if_epoch(1));
        assert_eq!(lock.locked_epoch(), Some(2));
        assert!(lock.clear_if_epoch(2));
        assert_eq!(lock.locked_epoch(), None);
        assert_eq!(lock.release(2), Err(EpochFenceError::NotLocked));
    }
}
