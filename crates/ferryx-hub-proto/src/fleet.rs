//! Pure fleet inventory merge DTOs and JSON-to-`FleetSession` projection.

use std::collections::HashMap;

use serde_json::Value;

use crate::supervisor::panel_contract::{
    Attention, FleetSession, HealthKind, PendingPrompt, PromptOrigin, SessionRef,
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
        attention: value
            .get("attention")
            .and_then(|attention| serde_json::from_value::<Attention>(attention.clone()).ok()),
        reason: text("reason").map(str::to_owned),
        branch: text("branch").map(str::to_owned),
        episode_id: text("episodeId").map(str::to_owned),
        completed_at_ms: millis("completedAtMs"),
        last_seen_at_ms: millis("lastSeenAtMs"),
        lease_expires_at_ms: millis("leaseExpiresAtMs"),
        outcome: text("outcome").map(str::to_owned),
        workspace_id: text("workspaceId").map(str::to_owned),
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
    })
}

/// The daemon's `pending` card (a reference prompt) as the panel's prompt.
pub fn pending_prompt(pending: &Value, screen_revision: Option<&str>) -> Option<PendingPrompt> {
    let text = |key: &str| {
        pending
            .get(key)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
    };
    let prompt_id = text("id")?.to_owned();
    let kind = match text("kind") {
        Some("approval" | "plan") => "approval",
        _ => "question",
    };
    Some(PendingPrompt {
        origin: PromptOrigin::Screen,
        replace_key: None,
        blocking: false,
        secret_meta: None,
        prompt_id,
        kind: kind.to_owned(),
        question: text("question")
            .or(text("title"))
            .unwrap_or_default()
            .to_owned(),
        command: (kind == "approval")
            .then(|| text("body").map(str::to_owned))
            .flatten(),
        options: pending
            .get("options")
            .and_then(Value::as_array)
            .map(|options| {
                options
                    .iter()
                    .filter_map(|option| option.get("label").and_then(Value::as_str))
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
        screen_revision: screen_revision.map(str::to_owned),
    })
}
