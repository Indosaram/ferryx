//! Pure fleet inventory merge DTOs and JSON-to-`FleetSession` projection.

use std::collections::HashMap;

use serde_json::Value;

use crate::supervisor::panel_contract::{
    Attention, FleetSession, HealthKind, PendingPrompt, PromptOrigin, SecretPromptMeta, SessionRef,
};

/// One host in a fleet list. A failure is an entry, not an error for the whole list.
#[derive(Debug, Clone, PartialEq)]
pub struct InventoryEntry {
    pub host_id: String,
    pub sessions: Vec<Value>,
    pub error: Option<String>,
    /// True when this response is the last successful list because the host hung.
    pub stale: bool,
}

/// Merges per-machine agent-control lists into the sessions clients render.
///
/// `labels` maps a host id to its display name (the host id itself when absent). A machine that
/// did not answer (`error` set, or a hung host served from cache) yields its last known
/// sessions with `stale: true`; a machine that never answered yields none. `stateSince` and
/// `screenChangedAt` are optional on the wire (older daemons omit them) and map to `None`.
pub fn merge_sessions(
    labels: &HashMap<String, String>,
    entries: &[InventoryEntry],
    now_ms: i64,
) -> Vec<FleetSession> {
    entries
        .iter()
        .flat_map(|entry| {
            let label = labels
                .get(&entry.host_id)
                .map_or(entry.host_id.as_str(), String::as_str);
            let stale = entry.stale || entry.error.is_some();
            entry
                .sessions
                .iter()
                .filter_map(move |value| fleet_session(&entry.host_id, label, value, stale, now_ms))
        })
        .collect()
}

fn fleet_session(
    host_id: &str,
    host_label: &str,
    value: &Value,
    stale: bool,
    now_ms: i64,
) -> Option<FleetSession> {
    let text = |key: &str| {
        value
            .get(key)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
    };
    let millis = |key: &str| value.get(key).and_then(Value::as_i64);
    let backend_id = text("sessionId")?;
    let cwd = text("cwd").unwrap_or_default();
    let title = text("title")
        .map(str::to_owned)
        .or_else(|| {
            cwd.rsplit(['/', '\\'])
                .find(|part| !part.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| backend_id.to_owned());
    let state = text("state")
        .filter(|state| matches!(*state, "working" | "blocked" | "idle"))
        .unwrap_or("unknown");
    Some(FleetSession {
        session_ref: SessionRef::new(host_id, backend_id),
        host_id: host_id.to_owned(),
        host_label: host_label.to_owned(),
        title,
        cwd: cwd.to_owned(),
        agent: text("agent").unwrap_or_default().to_owned(),
        state: state.to_owned(),
        state_source: text("stateSource").unwrap_or("none").to_owned(),
        // Wire compat only: screen text is never a supervisor decision input. An older peer
        // that omits it reads as unreadable here, and no prompt of it is answered.
        screen_readable: value
            .get("screenReadable")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        // Typed agent-event provenance. Absent from older peers: no supervisor decision may
        // treat such a session as typed.
        event_sequence: value.get("eventSequence").and_then(Value::as_u64),
        agent_reported_at_ms: millis("agentReportedAtMs"),
        agent_released: value.get("agentReleased").and_then(Value::as_bool),
        agent_present: value.get("agentPresent").and_then(Value::as_bool),
        output_at_ms: millis("outputAtMs"),
        screen_working: value.get("screenWorking").and_then(Value::as_bool),
        state_since_ms: millis("stateSince"),
        screen_changed_at_ms: millis("screenChangedAt"),
        pending_prompt: value
            .get("pending")
            .and_then(|pending| pending_prompt(pending, text("screenRevision"))),
        last_assistant_line: text("lastAssistantLine").map(str::to_owned),
        // The daemon's own read time, so a cached (stale) entry keeps its real age; an older
        // daemon that omits it falls back to the merge time.
        updated_at_ms: millis("observedAt").unwrap_or(now_ms),
        stale,
        health: value
            .get("health")
            .and_then(|health| serde_json::from_value::<HealthKind>(health.clone()).ok()),
        fault_id: text("faultId").map(str::to_owned),
        fault_at_ms: millis("faultAtMs"),
        conversation_id: text("conversationId").map(str::to_owned),
        attention: value
            .get("attention")
            .and_then(|attention| serde_json::from_value::<Attention>(attention.clone()).ok()),
        reason: text("reason").map(str::to_owned),
        branch: text("branch").map(str::to_owned),
        episode_id: text("episodeId").map(str::to_owned),
        completed_at_ms: millis("completedAtMs"),
        turn_duration_ms: value.get("turnDurationMs").and_then(Value::as_u64),
        last_seen_at_ms: millis("lastSeenAtMs"),
        lease_expires_at_ms: millis("leaseExpiresAtMs"),
        outcome: text("outcome").map(str::to_owned),
        workspace_id: text("workspaceId").map(str::to_owned),
        settled_at_ms: value.get("settledAtMs").and_then(Value::as_u64),
        snooze_until_ms: value.get("snoozeUntilMs").and_then(Value::as_u64),
        triage_revision: value.get("triageRevision").and_then(Value::as_u64),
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
    })
}

/// The daemon's `pending` card (a reference prompt or open inbox ask) as the panel's prompt.
pub fn pending_prompt(pending: &Value, screen_revision: Option<&str>) -> Option<PendingPrompt> {
    let text = |key: &str| {
        pending
            .get(key)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
    };
    let prompt_id = text("id").or_else(|| text("promptId"))?.to_owned();
    let kind = match text("kind") {
        Some("approval" | "plan") => "approval",
        Some("permission") => "permission",
        _ => "question",
    };
    let origin = pending
        .get("origin")
        .and_then(|value| serde_json::from_value::<PromptOrigin>(value.clone()).ok())
        .unwrap_or(PromptOrigin::Screen);
    let replace_key = text("replaceKey").map(str::to_owned);
    let blocking = pending
        .get("blocking")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let secret_meta = pending
        .get("secretMeta")
        .and_then(|value| serde_json::from_value::<SecretPromptMeta>(value.clone()).ok());
    Some(PendingPrompt {
        custom_option_index: pending
            .get("customOptionIndex")
            .and_then(Value::as_u64)
            .and_then(|index| u32::try_from(index).ok()),
        origin,
        replace_key,
        blocking,
        secret_meta,
        prompt_id,
        kind: kind.to_owned(),
        question: text("question")
            .or(text("title"))
            .unwrap_or_default()
            .to_owned(),
        command: (kind == "approval")
            .then(|| text("body").or_else(|| text("command")).map(str::to_owned))
            .flatten(),
        options: pending
            .get("options")
            .and_then(Value::as_array)
            .map(|options| {
                options
                    .iter()
                    .filter_map(|option| {
                        option
                            .as_str()
                            .or_else(|| option.get("label").and_then(Value::as_str))
                    })
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
        screen_revision: screen_revision
            .or_else(|| text("screenRevision"))
            .map(str::to_owned),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn merge_sessions_round_trips_turn_duration_ms() {
        let labels = HashMap::from([("mac".to_owned(), "This Mac".to_owned())]);
        let entries = [InventoryEntry {
            host_id: "mac".to_owned(),
            sessions: vec![
                json!({
                    "sessionId": "s1",
                    "title": "Long turn",
                    "cwd": "/work/ferryx",
                    "agent": "claude",
                    "state": "idle",
                    "stateSource": "provider",
                    "completedAtMs": 100_000,
                    "turnDurationMs": 95_000,
                    "observedAt": 100_050,
                }),
                json!({
                    "sessionId": "s2",
                    "title": "Legacy",
                    "cwd": "/work/ferryx",
                    "agent": "claude",
                    "state": "idle",
                    "stateSource": "provider",
                    "observedAt": 100_050,
                }),
            ],
            error: None,
            stale: false,
        }];

        let merged = merge_sessions(&labels, &entries, 100_100);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].turn_duration_ms, Some(95_000));
        assert_eq!(merged[1].turn_duration_ms, None);

        let serialized_with = serde_json::to_value(&merged[0]).unwrap();
        assert_eq!(serialized_with["turnDurationMs"], json!(95_000));
        let round_tripped: FleetSession = serde_json::from_value(serialized_with).unwrap();
        assert_eq!(round_tripped, merged[0]);

        let serialized_without = serde_json::to_value(&merged[1]).unwrap();
        assert!(serialized_without.get("turnDurationMs").is_none());
    }
}
