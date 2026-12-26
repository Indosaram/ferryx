use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Resource lifecycle of a logical terminal/agent session.
///
/// This is intentionally independent from agent activity (working/waiting/done):
/// a completed agent can still have a Running backing process until the idle policy
/// moves it to Hibernated.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SessionProcessState {
    #[default]
    Standby,
    Running,
    Hibernated,
    Suspended,
}

#[derive(Debug, Clone)]
pub struct SessionLifecycleRecord {
    pub state: SessionProcessState,
    pub active: bool,
    pub idle_since: Option<Instant>,
}

impl Default for SessionLifecycleRecord {
    fn default() -> Self {
        Self {
            state: SessionProcessState::Standby,
            active: false,
            idle_since: None,
        }
    }
}

/// Backend-side lifecycle registry for logical sessions.
///
/// The daemon/session owner can use the registry without platform-specific process
/// primitives. Process creation/termination remains in terminal/session services;
/// this type owns only deterministic lifecycle and idle-policy decisions.
#[derive(Debug, Default)]
pub struct SessionLifecycleRegistry {
    records: HashMap<String, SessionLifecycleRecord>,
}

impl SessionLifecycleRegistry {
    pub fn insert_standby(&mut self, session_id: impl Into<String>) {
        self.records
            .insert(session_id.into(), SessionLifecycleRecord::default());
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

    pub fn mark_idle_at(&mut self, session_id: &str, now: Instant) {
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

    pub fn remove(&mut self, session_id: &str) -> Option<SessionLifecycleRecord> {
        self.records.remove(session_id)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn len(&self) -> usize {
        self.records.len()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    pub fn hibernation_candidates_at(&self, now: Instant, idle_timeout: Duration) -> Vec<String> {
        self.records
            .iter()
            .filter_map(|(session_id, record)| {
                let idle_since = record.idle_since?;
                (record.state == SessionProcessState::Running
                    && !record.active
                    && now.saturating_duration_since(idle_since) >= idle_timeout)
                    .then(|| session_id.clone())
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lifecycle_transitions_standby_running_hibernated() {
        let mut registry = SessionLifecycleRegistry::default();
        registry.insert_standby("session-a");
        assert_eq!(
            registry.state("session-a"),
            Some(SessionProcessState::Standby)
        );

        registry.mark_running("session-a");
        assert_eq!(
            registry.state("session-a"),
            Some(SessionProcessState::Running)
        );

        registry.mark_hibernated("session-a");
        assert_eq!(
            registry.state("session-a"),
            Some(SessionProcessState::Hibernated)
        );

        registry.mark_suspended("session-a");
        assert_eq!(
            registry.state("session-a"),
            Some(SessionProcessState::Suspended)
        );
    }

    #[test]
    fn only_background_running_idle_sessions_become_candidates() {
        let mut registry = SessionLifecycleRegistry::default();
        let start = Instant::now();

        registry.mark_running("background-idle");
        registry.mark_idle_at("background-idle", start);

        registry.mark_running("active-idle");
        registry.mark_idle_at("active-idle", start);
        registry.set_active("active-idle", true);

        registry.mark_hibernated("already-hibernated");
        registry.mark_idle_at("already-hibernated", start);

        registry.mark_running("busy");
        registry.mark_idle_at("busy", start);
        registry.mark_busy("busy");

        let candidates = registry.hibernation_candidates_at(
            start + Duration::from_secs(30 * 60),
            Duration::from_secs(30 * 60),
        );
        assert_eq!(candidates, vec!["background-idle".to_string()]);
    }

    #[test]
    fn idle_timeout_is_not_reached_early() {
        let mut registry = SessionLifecycleRegistry::default();
        let start = Instant::now();
        registry.mark_running("session-a");
        registry.mark_idle_at("session-a", start);

        let candidates = registry.hibernation_candidates_at(
            start + Duration::from_secs(29 * 60),
            Duration::from_secs(30 * 60),
        );
        assert!(candidates.is_empty());
    }

    mod proptest_lifecycle {
        use super::*;
        use proptest::prelude::*;
        use std::collections::{HashMap, HashSet};

        #[derive(Debug, Clone)]
        enum Op {
            InsertStandby(u8),
            MarkRunning(u8),
            MarkHibernated(u8),
            MarkSuspended(u8),
            SetActive(u8, bool),
            MarkIdleAt { id: u8, offset_secs: u64 },
            MarkBusy(u8),
            Remove(u8),
            CheckCandidates { now_secs: u64, timeout_secs: u64 },
        }

        fn arb_op() -> impl Strategy<Value = Op> {
            prop_oneof![
                (0u8..6).prop_map(Op::InsertStandby),
                (0u8..6).prop_map(Op::MarkRunning),
                (0u8..6).prop_map(Op::MarkHibernated),
                (0u8..6).prop_map(Op::MarkSuspended),
                (0u8..6, any::<bool>()).prop_map(|(id, active)| Op::SetActive(id, active)),
                (0u8..6, 0u64..3600)
                    .prop_map(|(id, offset_secs)| Op::MarkIdleAt { id, offset_secs }),
                (0u8..6).prop_map(Op::MarkBusy),
                (0u8..6).prop_map(Op::Remove),
                (0u64..3600, 0u64..1800).prop_map(|(now_secs, timeout_secs)| Op::CheckCandidates {
                    now_secs,
                    timeout_secs
                }),
            ]
        }

        proptest! {
            #[test]
            fn proptest_session_lifecycle_active_never_hibernates(
                ops in prop::collection::vec(arb_op(), 1..80)
            ) {
                let mut registry = SessionLifecycleRegistry::default();
                let base = Instant::now();
                let mut active_sessions: HashSet<String> = HashSet::new();
                let mut states: HashMap<String, SessionProcessState> = HashMap::new();
                let mut idle_since: HashMap<String, Option<u64>> = HashMap::new();

                for op in ops {
                    match op {
                        Op::InsertStandby(id) => {
                            let s = format!("s-{id}");
                            registry.insert_standby(&s);
                            states.insert(s.clone(), SessionProcessState::Standby);
                            active_sessions.remove(&s);
                            idle_since.insert(s, None);
                        }
                        Op::MarkRunning(id) => {
                            let s = format!("s-{id}");
                            registry.mark_running(&s);
                            states.insert(s.clone(), SessionProcessState::Running);
                            idle_since.insert(s, None);
                        }
                        Op::MarkHibernated(id) => {
                            let s = format!("s-{id}");
                            registry.mark_hibernated(&s);
                            states.insert(s.clone(), SessionProcessState::Hibernated);
                            idle_since.insert(s, None);
                        }
                        Op::MarkSuspended(id) => {
                            let s = format!("s-{id}");
                            registry.mark_suspended(&s);
                            states.insert(s.clone(), SessionProcessState::Suspended);
                            idle_since.insert(s, None);
                        }
                        Op::SetActive(id, active) => {
                            let s = format!("s-{id}");
                            registry.set_active(&s, active);
                            states.entry(s.clone()).or_insert(SessionProcessState::Standby);
                            if active {
                                active_sessions.insert(s);
                            } else {
                                active_sessions.remove(&s);
                            }
                        }
                        Op::MarkIdleAt { id, offset_secs } => {
                            let s = format!("s-{id}");
                            registry.mark_idle_at(&s, base + Duration::from_secs(offset_secs));
                            let st = *states.entry(s.clone()).or_insert(SessionProcessState::Standby);
                            let entry = idle_since.entry(s).or_insert(None);
                            if st == SessionProcessState::Running && entry.is_none() {
                                *entry = Some(offset_secs);
                            }
                        }
                        Op::MarkBusy(id) => {
                            let s = format!("s-{id}");
                            registry.mark_busy(&s);
                            if let Some(entry) = idle_since.get_mut(&s) {
                                *entry = None;
                            }
                        }
                        Op::Remove(id) => {
                            let s = format!("s-{id}");
                            registry.remove(&s);
                            states.remove(&s);
                            active_sessions.remove(&s);
                            idle_since.remove(&s);
                        }
                        Op::CheckCandidates { now_secs, timeout_secs } => {
                            let candidates = registry.hibernation_candidates_at(
                                base + Duration::from_secs(now_secs),
                                Duration::from_secs(timeout_secs),
                            );
                            for c in &candidates {
                                prop_assert!(!active_sessions.contains(c), "active session {c} returned as candidate");
                                prop_assert_eq!(states.get(c), Some(&SessionProcessState::Running));
                                let since = idle_since.get(c).copied().flatten().expect("idle_since set");
                                prop_assert!(now_secs.saturating_sub(since) >= timeout_secs);
                            }
                            let candidate_set: HashSet<&String> = candidates.iter().collect();
                            for (s, st) in &states {
                                let eligible = *st == SessionProcessState::Running
                                    && !active_sessions.contains(s)
                                    && idle_since
                                        .get(s)
                                        .copied()
                                        .flatten()
                                        .is_some_and(|since| now_secs.saturating_sub(since) >= timeout_secs);
                                prop_assert_eq!(
                                    candidate_set.contains(s),
                                    eligible,
                                    "completeness mismatch for session {}: expected eligible={}",
                                    s,
                                    eligible
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}
