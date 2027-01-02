//! Frozen shared contract for the autonomous supervisor and its panel.
//!
//! Types and signatures only; every worker builds against this file and the UI mirror in
//! `ui/src/lib/supervisorPanel/contract.ts`. Wire shape is camelCase. The full list of routes,
//! commands and events is in `docs/plans/SUPERVISOR_PANEL_CONTRACT.md`.
//! Plan: `docs/plans/SUPERVISOR_AUTONOMY_PANEL_PLAN_2026-11-02.md`.
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::error::Result;

pub use ferryx_hub_proto::supervisor::panel_contract::{
    attention_group, default_rules, effective_attention_group, ActionEntry, ActionKind,
    AnswerDecision, Attention, AttentionActivity, AttentionAxes, AttentionCompletion,
    AttentionDemand, AttentionGroup, AttentionOwnership, AttentionRead, Escalation, EvidenceRef,
    FleetSession, HealthKind, PendingPrompt, PromptOrigin, RuleKind, RuleScope, SecretPromptMeta,
    SessionHealth, SessionRef, SessionTriageUndo, StandingRule, TypedReading, UndoHandle,
    Unsupervised, WorkOrigin, SESSION_TRIAGE_UNDO_KIND,
};
pub use ferryx_hub_proto::supervisor::GoalBlock;

/// Everything the Supervisor panel renders, in one snapshot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PanelSnapshot {
    pub decisions: Vec<Escalation>,
    /// Live action entries (`live == true`).
    pub handling: Vec<ActionEntry>,
    pub sessions: Vec<FleetSession>,
    /// Paired computers whose sessions the supervisor cannot see at all: paired without the
    /// permission to act on the whole computer. Their labels, for the owner.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unsupervised_hosts: Vec<String>,
    pub log: Vec<ActionEntry>,
    pub rules: Vec<StandingRule>,
    pub paused: bool,
    pub setup_required: bool,
    /// Every supervisor goal the owner should see: the open ones and the ones completed or
    /// cancelled in the panel's window. Absent from an older hub's snapshot.
    #[serde(default)]
    pub work: Vec<WorkItem>,
    /// The pull-request lane with its typed status ([`super::pr_feed::PrLane::feed`]),
    /// each PR with its individual checks. Absent before the first refresh and from an older
    /// hub's snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_lane: Option<super::pr_feed::PrLaneFeed>,
}

// `WorkOrigin` is re-exported above.

/// One supervisor goal in the panel's work list, with what done means for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkItem {
    pub goal_id: String,
    pub title: String,
    pub run_state: super::RunState,
    pub origin: WorkOrigin,
    /// The goal's requirement texts, in the order they were set.
    pub done_means: Vec<String>,
    /// Why the goal is in its state (`supervisor_goals.state_detail`).
    pub detail: Option<String>,
    pub updated_at_ms: i64,
    /// Open blocks explaining why the goal is stopped; absent from older hubs or when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocks: Vec<GoalBlock>,
}

/// Text sent to resume a session after a retry or cancel. `None`: unknown agent, escalate.
pub fn resume_text(agent: &str) -> Option<&'static str> {
    crate::agent_backend::Backend::of_pane(agent, true).resume_text()
}

/// Persisted action log (task 2).
#[async_trait]
pub trait ActionLog: Send + Sync {
    /// Inserts a new incident row or updates the existing row with the same `incident_key`
    /// in place; returns the stored row.
    async fn upsert_incident(&self, entry: ActionEntry) -> Result<ActionEntry>;
    /// Entries with `updated_at_ms >= since_ms`, newest first.
    async fn list_today(&self, since_ms: i64) -> Result<Vec<ActionEntry>>;
    /// Clears the undo handle of entry `id` after its undo ran.
    async fn mark_undone(&self, id: i64, now_ms: i64) -> Result<()>;
}

/// The supervisor goals the panel lists (plan todo 16).
#[async_trait]
pub trait WorkSource: Send + Sync {
    /// Every goal that is not completed or cancelled, plus the goals that became completed or
    /// cancelled at or after `since_ms`; most recently updated first.
    async fn list(&self, since_ms: i64) -> Result<Vec<WorkItem>>;
}

/// Persisted standing rules (task 2).
#[async_trait]
pub trait RuleStore: Send + Sync {
    async fn list(&self) -> Result<Vec<StandingRule>>;
    /// Inserts (`id == 0`) or replaces a rule; returns the stored rule.
    async fn upsert(&self, rule: StandingRule) -> Result<StandingRule>;
}

// `TypedReading` is re-exported above.

/// Pure session health classification (task 3) from typed agent events only.
pub trait HealthClassifier: Send + Sync {
    fn classify(
        &self,
        session: &FleetSession,
        typed: &TypedReading,
        rules: &[StandingRule],
        now_ms: i64,
    ) -> HealthKind;
}

/// Direct control of sessions over agent control (tasks 4, 6, 9).
#[async_trait]
pub trait SessionControl: Send + Sync {
    /// Interrupts the running turn (Ctrl-C). Never goes through the engine.
    async fn stop(&self, session: &SessionRef) -> Result<()>;
    /// Types `text` into the session and submits it.
    async fn send(&self, session: &SessionRef, text: &str) -> Result<()>;
    /// Answers a pending prompt; fails when `screen_revision` is stale. On success returns the
    /// request id of the delivery receipt the host accepted it under, when the host returned one.
    async fn answer(
        &self,
        session: &SessionRef,
        prompt_id: &str,
        screen_revision: Option<&str>,
        option_index: usize,
    ) -> Result<Option<String>>;
    /// Last `lines` lines of the terminal.
    async fn read_tail(&self, session: &SessionRef, lines: usize) -> Result<String>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn work_item_decodes_without_blocks_and_omits_empty_blocks() {
        let raw = serde_json::json!({
            "goalId": "g-1",
            "title": "Fix build",
            "runState": "paused",
            "origin": "owner",
            "doneMeans": ["cargo test passes"],
            "detail": null,
            "updatedAtMs": 1_700_000_000_000i64,
        });
        let item: WorkItem = serde_json::from_value(raw).unwrap();
        assert_eq!(item.goal_id, "g-1");
        assert!(item.blocks.is_empty());

        let encoded = serde_json::to_value(&item).unwrap();
        assert!(encoded.get("blocks").is_none());
    }

    #[test]
    fn work_item_decodes_with_unknown_block_kind() {
        let raw = serde_json::json!({
            "goalId": "g-2",
            "title": "Wait on future block",
            "runState": "paused",
            "origin": "owner",
            "doneMeans": [],
            "detail": "waiting",
            "updatedAtMs": 1_700_000_000_000i64,
            "blocks": [{
                "kind": "future_unknown_block_kind",
                "releaser": "owner",
                "sinceMs": 1_700_000_000_000i64,
                "limitMs": 1_700_000_060_000i64,
                "detail": "needs something new",
                "actions": ["future_action"],
            }],
        });
        let item: WorkItem = serde_json::from_value(raw).unwrap();
        assert_eq!(item.blocks.len(), 1);
        assert_eq!(item.blocks[0].kind, "future_unknown_block_kind");
        assert_eq!(item.blocks[0].releaser, "owner");
        assert_eq!(item.blocks[0].actions, vec!["future_action"]);
    }
}
