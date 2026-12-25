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
    /// The pull-request lane with its typed status ([`crate::supervisor::pr_lane::PrLane::feed`]),
    /// each PR with its individual checks. Absent before the first refresh and from an older
    /// hub's snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_lane: Option<crate::supervisor::pr_lane::PrLaneFeed>,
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
}

/// Text sent to resume a session after a retry or cancel. `None`: unknown agent, escalate.
pub fn resume_text(agent: &str) -> Option<&'static str> {
    crate::lanes::oversight::Backend::of_pane(agent, true).resume_text()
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
    use serde_json::json;

    #[test]
    fn session_ref_round_trips() {
        let made = SessionRef::new("host-1", "abc:123");
        assert_eq!(made.as_str(), "host-1:abc:123");
        let parsed = SessionRef::parse(made.as_str()).unwrap();
        assert_eq!(parsed, made);
        assert_eq!(parsed.host_id(), "host-1");
        assert_eq!(parsed.backend_session_id(), "abc:123");
        assert_eq!(parsed.to_string(), "host-1:abc:123");
        assert_eq!(
            serde_json::to_value(&parsed).unwrap(),
            json!("host-1:abc:123")
        );
        assert!(SessionRef::parse("nohost").is_err());
        assert!(SessionRef::parse(":x").is_err());
        assert!(SessionRef::parse("x:").is_err());
    }

    #[test]
    fn a_paired_computers_url_host_id_is_one_host_id() {
        let host = "http://127.0.0.1:8443/host/a%3Ab";
        let made = SessionRef::new(host, "abc:123");
        let parsed = SessionRef::parse(made.as_str()).unwrap();
        assert_eq!(parsed.host_id(), host);
        assert_eq!(parsed.backend_session_id(), "abc:123");
        assert!(SessionRef::parse("https://relay.example/host/m:").is_err());
        assert!(SessionRef::parse("https://relay.example/no-host-segment:s").is_err());
    }

    fn fleet_session() -> FleetSession {
        FleetSession {
            session_ref: SessionRef::new("mac", "s1"),
            host_id: "mac".into(),
            host_label: "This Mac".into(),
            title: "Fix relay reconnect".into(),
            cwd: "/work/ferryx".into(),
            agent: "claude".into(),
            state: "blocked".into(),
            state_source: "provider".into(),
            screen_readable: true,
            event_sequence: None,
            fault_id: None,
            fault_at_ms: None,
            agent_reported_at_ms: None,
            output_at_ms: None,
            screen_working: None,
            state_since_ms: Some(1_000),
            screen_changed_at_ms: None,
            pending_prompt: Some(PendingPrompt {
                prompt_id: "p1".into(),
                kind: "approval".into(),
                question: "Run the migration?".into(),
                command: None,
                options: vec!["Allow".into(), "Deny".into()],
                screen_revision: Some("r7".into()),
                origin: PromptOrigin::Screen,
                replace_key: None,
                blocking: false,
                secret_meta: None,
            }),
            last_assistant_line: None,
            updated_at_ms: 2_000,
            stale: false,
            health: None,
            attention: None,
            reason: None,
            branch: None,
            episode_id: None,
            completed_at_ms: None,
            last_seen_at_ms: None,
            lease_expires_at_ms: None,
            outcome: None,
            workspace_id: None,
            settled_at_ms: None,
            snooze_until_ms: None,
            triage_revision: None,
            last_action: None,
            summary_text: None,
            summary_updated_at_ms: None,
            summary_stale: None,
            account_id: None,
            account_label: None,
            host_resource_ref: None,
            delivery_state: None,
            draft_held: None,
            unsupervised: None,
        }
    }

    #[test]
    fn fleet_session_json_is_camel_case() {
        let value = serde_json::to_value(fleet_session()).unwrap();
        assert_eq!(
            value,
            json!({
                "sessionRef": "mac:s1",
                "hostId": "mac",
                "hostLabel": "This Mac",
                "title": "Fix relay reconnect",
                "cwd": "/work/ferryx",
                "agent": "claude",
                "state": "blocked",
                "stateSource": "provider",
                "screenReadable": true,
                "stateSinceMs": 1000,
                "screenChangedAtMs": null,
                "pendingPrompt": {
                    "promptId": "p1",
                    "kind": "approval",
                    "question": "Run the migration?",
                    "command": null,
                    "options": ["Allow", "Deny"],
                    "screenRevision": "r7",
                    "origin": "screen",
                    "blocking": false
                },
                "lastAssistantLine": null,
                "updatedAtMs": 2000,
                "stale": false
            })
        );
        let back: FleetSession = serde_json::from_value(value).unwrap();
        assert_eq!(back, fleet_session());
    }

    #[test]
    fn legacy_fleet_session_defaults_episode_metadata_to_none() {
        let session: FleetSession = serde_json::from_value(json!({
            "sessionRef": "mac:s1", "hostId": "mac", "hostLabel": "Mac",
            "title": "task", "cwd": "/work", "agent": "claude", "state": "idle",
            "stateSource": "provider", "updatedAtMs": 1, "stale": false
        }))
        .unwrap();
        assert_eq!(session.episode_id, None);
        assert_eq!(session.completed_at_ms, None);
        assert_eq!(session.last_seen_at_ms, None);
        assert_eq!(session.lease_expires_at_ms, None);
        assert_eq!(session.outcome, None);
        assert_eq!(session.workspace_id, None);
        let value = serde_json::to_value(&session).unwrap();
        for key in [
            "settledAtMs",
            "snoozeUntilMs",
            "triageRevision",
            "lastAction",
            "summaryText",
            "summaryUpdatedAtMs",
            "summaryStale",
            "accountId",
            "accountLabel",
            "hostResourceRef",
            "deliveryState",
            "draftHeld",
        ] {
            assert!(value.get(key).is_none(), "{key}");
        }
    }

    #[test]
    fn fleet_session_episode_metadata_round_trips_in_camel_case() {
        for outcome in ["done", "error"] {
            let mut session = fleet_session();
            session.episode_id = Some("episode-1".into());
            session.completed_at_ms = Some(3_000);
            session.last_seen_at_ms = Some(4_000);
            session.lease_expires_at_ms = Some(5_000);
            session.outcome = Some(outcome.into());
            session.workspace_id = Some("workspace-1".into());
            let value = serde_json::to_value(&session).unwrap();
            assert_eq!(value["episodeId"], json!("episode-1"));
            assert_eq!(value["completedAtMs"], json!(3_000));
            assert_eq!(value["lastSeenAtMs"], json!(4_000));
            assert_eq!(value["leaseExpiresAtMs"], json!(5_000));
            assert_eq!(value["outcome"], json!(outcome));
            assert_eq!(value["workspaceId"], json!("workspace-1"));
            assert_eq!(
                serde_json::from_value::<FleetSession>(value).unwrap(),
                session
            );
        }
    }

    #[test]
    fn action_entry_json_is_camel_case() {
        let entry = ActionEntry {
            id: 3,
            incident_key: "proxy-502".into(),
            session_ref: Some(SessionRef::new("win", "s9")),
            kind: ActionKind::RuleChanged,
            summary: "Retried".into(),
            basis: "default rule".into(),
            evidence: vec![EvidenceRef {
                kind: "receipt".into(),
                id: "r1".into(),
            }],
            undo: Some(UndoHandle {
                kind: "restoreRule".into(),
                payload: json!({ "ruleId": 1 }),
            }),
            live: true,
            created_at_ms: 10,
            updated_at_ms: 20,
        };
        let value = serde_json::to_value(&entry).unwrap();
        assert_eq!(
            value,
            json!({
                "id": 3,
                "incidentKey": "proxy-502",
                "sessionRef": "win:s9",
                "kind": "ruleChanged",
                "summary": "Retried",
                "basis": "default rule",
                "evidence": [{ "kind": "receipt", "id": "r1" }],
                "undo": { "kind": "restoreRule", "payload": { "ruleId": 1 } },
                "live": true,
                "createdAtMs": 10,
                "updatedAtMs": 20
            })
        );
        assert_eq!(serde_json::from_value::<ActionEntry>(value).unwrap(), entry);
    }

    #[test]
    fn tagged_enums_use_camel_case_fields() {
        assert_eq!(
            serde_json::to_value(HealthKind::Quota {
                reset_at_ms: Some(5)
            })
            .unwrap(),
            json!({ "type": "quota", "resetAtMs": 5 })
        );
        assert_eq!(
            serde_json::to_value(HealthKind::Healthy).unwrap(),
            json!({ "type": "healthy" })
        );
        assert_eq!(
            serde_json::to_value(AnswerDecision::Escalate {
                recommended_index: 0,
                reason: "why".into()
            })
            .unwrap(),
            json!({ "type": "escalate", "recommendedIndex": 0, "reason": "why" })
        );
    }

    #[test]
    fn default_rules_match_the_plan() {
        let rules = default_rules();
        let find = |kind: RuleKind| rules.iter().find(|r| r.kind == kind).unwrap();
        assert_eq!(rules.len(), 4);
        assert_eq!(
            find(RuleKind::UpstreamRetry).params,
            json!({ "backoffSecs": [60, 120, 300, 600], "thenEverySecs": 600 })
        );
        assert_eq!(
            find(RuleKind::StallRestart).params,
            json!({ "thresholdSecs": 300, "maxRestarts": 1 })
        );
        assert_eq!(
            find(RuleKind::QuotaResume).params,
            json!({ "fallbackSecs": 600, "nextAccount": false })
        );
        assert_eq!(
            find(RuleKind::AskBeforeIrreversible).params,
            json!({ "enabled": true })
        );
        assert!(rules.iter().all(|r| r.scope == RuleScope::default()));
    }

    /// Every combination of the axes, judged by a table written independently of the rules'
    /// code shape.
    #[test]
    fn attention_group_matches_an_independent_expectation_for_all_144_combinations() {
        use AttentionActivity as A;
        use AttentionCompletion as C;
        use AttentionDemand as D;
        use AttentionGroup as G;
        use AttentionOwnership as O;
        use AttentionRead as R;
        fn expected(d: D, a: A, c: C, r: R, o: O) -> G {
            match (o, d, r, a, c) {
                (O::Supervisor, _, _, A::Working, _) => G::Working,
                (O::Supervisor, _, _, A::Stopped | A::Unknown, _) => G::Seen,
                (_, D::Question | D::Approval | D::Error, R::Unread, _, _) => G::NeedsYou,
                (_, D::Question | D::Approval | D::Error, R::Read, _, _) => G::Seen,
                (_, D::None, _, A::Working, _) => G::Working,
                (_, D::None, R::Unread, A::Stopped | A::Unknown, C::Reported) => G::Unread,
                (_, D::None, _, A::Stopped | A::Unknown, _) => G::Seen,
            }
        }
        let mut count = 0;
        let mut groups = std::collections::HashSet::new();
        for d in [D::None, D::Question, D::Approval, D::Error] {
            for a in [A::Working, A::Stopped, A::Unknown] {
                for c in [C::Reported, C::None] {
                    for r in [R::Read, R::Unread] {
                        for o in [O::Owner, O::Delegated, O::Supervisor] {
                            let axes = AttentionAxes {
                                demand: d,
                                activity: a,
                                completion: c,
                                read: r,
                                ownership: o,
                            };
                            let group = attention_group(&axes);
                            assert_eq!(group, expected(d, a, c, r, o), "{axes:?}");
                            groups.insert(group);
                            count += 1;
                        }
                    }
                }
            }
        }
        assert_eq!(count, 144);
        assert_eq!(groups.len(), 4, "every group is reachable");
    }

    #[test]
    fn attention_travels_in_camel_case() {
        let attention = Attention::of(AttentionAxes {
            demand: AttentionDemand::Approval,
            activity: AttentionActivity::Stopped,
            completion: AttentionCompletion::None,
            read: AttentionRead::Unread,
            ownership: AttentionOwnership::Owner,
        });
        let value = serde_json::to_value(attention).unwrap();
        assert_eq!(
            value,
            json!({
                "axes": {
                    "demand": "approval", "activity": "stopped", "completion": "none",
                    "read": "unread", "ownership": "owner"
                },
                "group": "needsYou"
            })
        );
        assert_eq!(
            serde_json::from_value::<Attention>(value).unwrap(),
            attention
        );
    }

    #[test]
    fn effective_attention_group_matches_all_576_triage_combinations() {
        let mut count = 0;
        for demand in [
            AttentionDemand::None,
            AttentionDemand::Question,
            AttentionDemand::Approval,
            AttentionDemand::Error,
        ] {
            for activity in [
                AttentionActivity::Working,
                AttentionActivity::Stopped,
                AttentionActivity::Unknown,
            ] {
                for completion in [AttentionCompletion::Reported, AttentionCompletion::None] {
                    for read in [AttentionRead::Read, AttentionRead::Unread] {
                        for ownership in [
                            AttentionOwnership::Owner,
                            AttentionOwnership::Delegated,
                            AttentionOwnership::Supervisor,
                        ] {
                            let axes = AttentionAxes {
                                demand,
                                activity,
                                completion,
                                read,
                                ownership,
                            };
                            for settled in [false, true] {
                                for snoozed in [false, true] {
                                    let expected = match (
                                        demand,
                                        ownership,
                                        activity,
                                        completion,
                                        read,
                                        settled || snoozed,
                                    ) {
                                        (
                                            AttentionDemand::Question
                                            | AttentionDemand::Approval
                                            | AttentionDemand::Error,
                                            _,
                                            _,
                                            _,
                                            _,
                                            _,
                                        ) => AttentionGroup::NeedsYou,
                                        (
                                            _,
                                            AttentionOwnership::Supervisor,
                                            AttentionActivity::Stopped | AttentionActivity::Unknown,
                                            _,
                                            _,
                                            _,
                                        ) => AttentionGroup::Seen,
                                        (_, _, AttentionActivity::Working, _, _, _) => {
                                            AttentionGroup::Working
                                        }
                                        (
                                            _,
                                            _,
                                            _,
                                            AttentionCompletion::Reported,
                                            AttentionRead::Unread,
                                            false,
                                        ) => AttentionGroup::Unread,
                                        _ => AttentionGroup::Seen,
                                    };
                                    assert_eq!(
                                        effective_attention_group(&axes, settled, snoozed),
                                        expected,
                                        "{axes:?}, {settled}, {snoozed}"
                                    );
                                    count += 1;
                                }
                            }
                        }
                    }
                }
            }
        }
        assert_eq!(count, 576);
    }

    #[test]
    fn inbox_asks_only_need_attention_when_blocking() {
        let mut prompt = fleet_session().pending_prompt.unwrap();
        prompt.origin = PromptOrigin::InboxAsk;
        for blocking in [false, true] {
            prompt.blocking = blocking;
            let axes = AttentionAxes {
                demand: if prompt.blocking {
                    AttentionDemand::Question
                } else {
                    AttentionDemand::None
                },
                activity: AttentionActivity::Stopped,
                completion: AttentionCompletion::Reported,
                read: AttentionRead::Unread,
                ownership: AttentionOwnership::Owner,
            };
            assert_eq!(
                effective_attention_group(&axes, false, false),
                if blocking {
                    AttentionGroup::NeedsYou
                } else {
                    AttentionGroup::Unread
                }
            );
        }
    }

    #[test]
    fn legacy_prompt_defaults_and_secret_metadata_rejects_plaintext() {
        let prompt: PendingPrompt = serde_json::from_value(json!({
            "promptId": "p1", "kind": "question", "question": "Continue?", "options": []
        }))
        .unwrap();
        assert_eq!(prompt.origin, PromptOrigin::Screen);
        assert!(!prompt.blocking);
        assert_eq!(prompt.replace_key, None);
        assert_eq!(prompt.secret_meta, None);
        for (origin, wire) in [
            (PromptOrigin::Screen, "screen"),
            (PromptOrigin::Hook, "hook"),
            (PromptOrigin::Osc, "osc"),
            (PromptOrigin::WorkerBlocked, "workerBlocked"),
            (PromptOrigin::InboxAsk, "inboxAsk"),
            (PromptOrigin::InboxSecret, "inboxSecret"),
        ] {
            assert_eq!(serde_json::to_value(origin).unwrap(), json!(wire));
        }
        let metadata = json!({ "name": "token", "ephemeralPubkeyB64": "public-a", "machineAttachPubkeyB64": "public-b" });
        let parsed: SecretPromptMeta = serde_json::from_value(metadata.clone()).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), metadata);
        for field in ["value", "plaintext", "secret"] {
            let mut invalid = metadata.clone();
            invalid[field] = json!("forbidden");
            assert!(serde_json::from_value::<SecretPromptMeta>(invalid).is_err());
        }
    }

    #[test]
    fn fleet_session_extensions_round_trip_in_camel_case() {
        let mut value = serde_json::to_value(fleet_session()).unwrap();
        let extensions = json!({
            "settledAtMs": 10, "snoozeUntilMs": 20, "triageRevision": 3,
            "lastAction": "answered", "summaryText": "Ready", "summaryUpdatedAtMs": 30,
            "summaryStale": false, "accountId": "a1", "accountLabel": "Work",
            "hostResourceRef": "resource-1", "deliveryState": "delivered", "draftHeld": true
        });
        for (key, field) in extensions.as_object().unwrap() {
            value[key] = field.clone();
        }
        value["pendingPrompt"]["origin"] = json!("inboxSecret");
        value["pendingPrompt"]["replaceKey"] = json!("token-1");
        value["pendingPrompt"]["blocking"] = json!(true);
        value["pendingPrompt"]["secretMeta"] = json!({
            "name": "token", "ephemeralPubkeyB64": "public-a", "machineAttachPubkeyB64": "public-b"
        });
        let parsed: FleetSession = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), value);
    }

    #[test]
    fn session_triage_undo_round_trips_in_camel_case() {
        let data = SessionTriageUndo {
            session_id: "mac:s1".into(),
            expected_episode: "episode-1".into(),
            expected_revision: 2,
            previous_settled_at_ms: None,
            previous_snooze_until_ms: Some(30),
        };
        let handle = UndoHandle::session_triage(&data);
        let value = serde_json::to_value(&handle).unwrap();
        assert_eq!(
            value,
            json!({ "kind": "sessionTriage", "payload": {
                "sessionId": "mac:s1", "expectedEpisode": "episode-1", "expectedRevision": 2,
                "previousSettledAtMs": null, "previousSnoozeUntilMs": 30
            }})
        );
        assert_eq!(serde_json::from_value::<UndoHandle>(value).unwrap(), handle);
        assert_eq!(handle.as_session_triage(), Some(data));
        assert_eq!(
            UndoHandle {
                kind: "restoreRule".into(),
                payload: handle.payload.clone(),
            }
            .as_session_triage(),
            None
        );
        assert_eq!(
            UndoHandle {
                kind: SESSION_TRIAGE_UNDO_KIND.into(),
                payload: json!({}),
            }
            .as_session_triage(),
            None
        );
    }

    #[test]
    fn resume_text_known_agents_only() {
        for agent in [
            "claude",
            "claude-code",
            "codex",
            "mhc",
            "maho",
            "omo",
            "omp",
        ] {
            assert_eq!(resume_text(agent), Some("continue"), "{agent}");
        }
        assert_eq!(resume_text("bash"), None);
    }

    /// Drives `attention_group` and `effective_attention_group` through one session's life.
    /// With `FERRYX_TRACE_OUT_DIR` set it writes the judgments for
    /// `specs/AttentionGroupTrace.tla`, plus one mutated copy per invariant, named after the
    /// invariant the trace spec must report.
    #[test]
    fn trace_export_attention_group() {
        // demand activity completion read ownership episode settled snoozed group effective
        let steps = [
            "none stopped none read owner 1 false false seen seen",
            "none working none read owner 1 false false working working",
            // A completion opens episode 2, unread; triage settles only the effective group.
            "none stopped reported unread owner 2 false false unread unread",
            // A new turn keeps the reported completion until the next episode: still working.
            "none working reported unread owner 2 false false working working",
            "none stopped reported unread owner 2 false false unread unread",
            "none stopped reported unread owner 2 false true unread seen",
            "none stopped reported unread owner 2 true false unread seen",
            "none stopped reported read owner 2 true false seen seen",
            // A question opens episode 3; triage never hides a demand.
            "question stopped reported unread owner 3 false false needsYou needsYou",
            "question stopped reported unread owner 3 true true needsYou needsYou",
            // The supervisor takes the session over, then hands it back.
            "question stopped reported unread supervisor 3 false false seen needsYou",
            "question working reported unread supervisor 3 false false working needsYou",
            "question stopped reported unread owner 3 false false needsYou needsYou",
            // Read leaves needsYou; the open demand still wakes the effective group.
            "question stopped reported read owner 3 false false seen needsYou",
            // Answered: the delegated pane works again.
            "none working none read delegated 3 false false working working",
            // An approval opens episode 4 and is answered.
            "approval unknown none unread delegated 4 false false needsYou needsYou",
            "none unknown none unread delegated 4 false false seen seen",
            // The agent died mid-turn: an error demand opens episode 5.
            "error stopped reported unread owner 5 false true needsYou needsYou",
        ];
        let word = |value: &str| serde_json::Value::String(value.to_owned());
        let mut lines = Vec::new();
        for (index, step) in steps.iter().enumerate() {
            let fields: Vec<&str> = step.split_whitespace().collect();
            let axes = AttentionAxes {
                demand: serde_json::from_value(word(fields[0])).unwrap(),
                activity: serde_json::from_value(word(fields[1])).unwrap(),
                completion: serde_json::from_value(word(fields[2])).unwrap(),
                read: serde_json::from_value(word(fields[3])).unwrap(),
                ownership: serde_json::from_value(word(fields[4])).unwrap(),
            };
            let episode: u64 = fields[5].parse().unwrap();
            let (settled, snoozed) = (fields[6] == "true", fields[7] == "true");
            let group = attention_group(&axes);
            let effective = effective_attention_group(&axes, settled, snoozed);
            assert_eq!(json!(group), word(fields[8]), "{step}");
            assert_eq!(json!(effective), word(fields[9]), "{step}");
            lines.push(json!({
                "step": index + 1, "kind": "daemon",
                "demand": axes.demand, "activity": axes.activity, "completion": axes.completion,
                "read": axes.read, "ownership": axes.ownership, "episode": episode,
                "settled": settled, "snoozed": snoozed, "group": group, "effective": effective
            }));
        }
        let Some(dir) = std::env::var_os("FERRYX_TRACE_OUT_DIR") else {
            return;
        };
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, lines: &[serde_json::Value]| {
            let body: String = lines.iter().map(|line| format!("{line}\n")).collect();
            std::fs::write(dir.join(name), body).unwrap();
        };
        write("attention_group.rust.valid.ndjson", &lines);
        let mutants = [
            ("SupervisorOwnedNeverNeedsYou", 10, "group", "needsYou"),
            ("DemandWakes", 13, "effective", "seen"),
            ("TriageHidesOnlyUnread", 5, "effective", "unread"),
            ("RunningTurnIsWorking", 3, "group", "unread"),
            ("NeedsYouLeavesOnlyByResolution", 9, "group", "seen"),
            ("JudgmentsMatchModel", 7, "read", "unread"),
        ];
        for (invariant, index, field, value) in mutants {
            let mut negative = lines.clone();
            negative[index][field] = json!(value);
            write(
                &format!("attention_group.rust.negative.{invariant}.ndjson"),
                &negative,
            );
        }
    }
}
