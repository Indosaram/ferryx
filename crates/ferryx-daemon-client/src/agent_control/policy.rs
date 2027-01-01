//! Who may drive agent control, and the audit line each remote operation leaves.
//!
//! The grant is the existing machine-scope Control permission. There is no new scope variant.
//! `enabled` is the machine's "allow agent control" switch on top of that grant. It is off on a
//! fresh install until the owner's account pairs this machine with another device of his, or he
//! turns it on in Settings; one device can still be excluded while it is on. A saved choice is
//! never changed by pairing, so an owner who turned it off keeps it off.
//! The choice is persisted to `<data>/remote/agent-control.json` (0600). An install upgraded from
//! a build where agent control was always on keeps it on once, when a device already holds a
//! machine Control grant. The workspace operation journal is not reused. Its records become `OutcomeUnknown`
//! workspace operations on restart, which would mix supervisor keystrokes into worktree recovery.
//! This log keeps the device id, the operation and the outcome beside that journal instead.

use super::AgentControlOp;
use super::TeamMachineOp;
use serde::Deserialize;
use serde::Serialize;

/// The Settings card's view: the switch, the excluded devices and the newest audit records.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentControlSettings {
    pub enabled: bool,
    pub excluded_device_ids: Vec<String>,
    /// Newest first, at most [`AGENT_CONTROL_SETTINGS_AUDIT_LIMIT`].
    pub audit: Vec<AuditRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditRecord {
    pub device_id: String,
    pub op: String,
    pub session_id: Option<String>,
    pub request_id: Option<String>,
    pub code: String,
    /// Wall-clock milliseconds when the operation finished.
    pub at_ms: u64,
    /// What the operation put into the pane, shortened: the sent text or the chosen answer.
    pub text: Option<String>,
}

/// The longest excerpt of supervisor input an audit line keeps.
pub const AUDIT_TEXT_MAX_CHARS: usize = 160;

impl AuditRecord {
    pub fn for_op(device_id: &str, op: &AgentControlOp, code: impl Into<String>) -> Self {
        Self {
            device_id: device_id.to_string(),
            op: audit_op_name(op).to_string(),
            session_id: audit_session(op),
            request_id: audit_request(op),
            code: code.into(),
            at_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_millis() as u64),
            text: audit_text(op),
        }
    }

    /// Send, answer, stop, spawn and a scheduled send change a pane; the rest only look at it.
    pub fn is_input(&self) -> bool {
        matches!(
            self.op.as_str(),
            "send" | "answer" | "stop" | "spawn" | "scheduledSend"
        )
    }
}

pub fn audit_op_name(op: &AgentControlOp) -> &'static str {
    match op {
        AgentControlOp::List => "list",
        AgentControlOp::Read { .. } => "read",
        // A delivery is a send whose reply also carries the start receipt.
        AgentControlOp::Send { .. } | AgentControlOp::Deliver { .. } => "send",
        AgentControlOp::Answer { .. } => "answer",
        AgentControlOp::Stop { .. } => "stop",
        AgentControlOp::Wait { .. } => "wait",
        AgentControlOp::WaitMulti { .. } => "waitMulti",
        AgentControlOp::TurnResult { .. } => "turnResult",
        AgentControlOp::CloseRequest { .. } => "closeRequest",
        AgentControlOp::Events { .. } => "events",
        AgentControlOp::Acknowledge { .. } => "ack",
        AgentControlOp::Spawn { .. } => "spawn",
        AgentControlOp::Ask(_) => TeamMachineOp::Ask.op_name(),
        AgentControlOp::InboxAnswer(_) => TeamMachineOp::InboxAnswer.op_name(),
        AgentControlOp::InboxCancel(_) => TeamMachineOp::InboxCancel.op_name(),
        AgentControlOp::Triage(_) => TeamMachineOp::Triage.op_name(),
        AgentControlOp::ScheduledSend(_) => TeamMachineOp::ScheduledSend.op_name(),
        AgentControlOp::ClearUnknownDraft(_) => TeamMachineOp::ClearUnknownDraft.op_name(),
        AgentControlOp::HostResources(_) => TeamMachineOp::HostResources.op_name(),
    }
}

pub fn audit_session(op: &AgentControlOp) -> Option<String> {
    match op {
        AgentControlOp::Read { session_id }
        | AgentControlOp::Send { session_id, .. }
        | AgentControlOp::Deliver { session_id, .. }
        | AgentControlOp::Answer { session_id, .. }
        | AgentControlOp::Stop { session_id, .. }
        | AgentControlOp::Wait { session_id, .. }
        | AgentControlOp::Acknowledge { session_id, .. } => Some(session_id.clone()),
        AgentControlOp::WaitMulti { session_ids, .. } => session_ids.first().cloned(),
        AgentControlOp::Spawn {
            parent_session_id, ..
        } => parent_session_id.clone(),
        AgentControlOp::Ask(_)
        | AgentControlOp::Triage(_)
        | AgentControlOp::ScheduledSend(_)
        | AgentControlOp::ClearUnknownDraft(_) => op.team_session_id().map(str::to_string),
        AgentControlOp::InboxAnswer(_) | AgentControlOp::InboxCancel(_) => None,
        AgentControlOp::List
        | AgentControlOp::TurnResult { .. }
        | AgentControlOp::CloseRequest { .. }
        | AgentControlOp::Events { .. }
        | AgentControlOp::HostResources(_) => None,
    }
}

pub fn audit_request(op: &AgentControlOp) -> Option<String> {
    match op {
        AgentControlOp::Send { request_id, .. }
        | AgentControlOp::Answer { request_id, .. }
        | AgentControlOp::Stop { request_id, .. } => request_id.clone(),
        AgentControlOp::Deliver { request_id, .. }
        | AgentControlOp::Spawn { request_id, .. }
        | AgentControlOp::TurnResult { request_id }
        | AgentControlOp::CloseRequest { request_id, .. } => Some(request_id.clone()),
        AgentControlOp::Ask(_)
        | AgentControlOp::InboxAnswer(_)
        | AgentControlOp::InboxCancel(_)
        | AgentControlOp::Triage(_)
        | AgentControlOp::ScheduledSend(_)
        | AgentControlOp::ClearUnknownDraft(_) => op.mutation_request_id(),
        AgentControlOp::List
        | AgentControlOp::Read { .. }
        | AgentControlOp::Wait { .. }
        | AgentControlOp::WaitMulti { .. }
        | AgentControlOp::Events { .. }
        | AgentControlOp::Acknowledge { .. }
        | AgentControlOp::HostResources(_) => None,
    }
}

/// The input an operation types, shortened to one line of at most AUDIT_TEXT_MAX_CHARS.
pub fn audit_text(op: &AgentControlOp) -> Option<String> {
    let raw = match op {
        AgentControlOp::Send { text, .. } | AgentControlOp::Deliver { text, .. } => text.clone(),
        AgentControlOp::Answer { answer, .. } => match (
            &answer.custom_text,
            &answer.option_indices,
            answer.option_index,
        ) {
            (Some(custom), _, _) if !custom.trim().is_empty() => custom.clone(),
            (_, Some(indices), _) if !indices.is_empty() => format!(
                "options {}",
                indices
                    .iter()
                    .map(|index| (index + 1).to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            (_, _, Some(index)) => format!("option {}", index + 1),
            _ => return None,
        },
        AgentControlOp::Stop { .. } => "Ctrl-C".to_string(),
        AgentControlOp::ScheduledSend(payload) => payload.text.clone(),
        AgentControlOp::Ask(payload) => payload.question.clone(),
        AgentControlOp::List
        | AgentControlOp::Read { .. }
        | AgentControlOp::Wait { .. }
        | AgentControlOp::WaitMulti { .. }
        | AgentControlOp::TurnResult { .. }
        | AgentControlOp::CloseRequest { .. }
        | AgentControlOp::Events { .. }
        | AgentControlOp::Acknowledge { .. }
        | AgentControlOp::Spawn { .. }
        | AgentControlOp::InboxAnswer(_)
        | AgentControlOp::InboxCancel(_)
        | AgentControlOp::Triage(_)
        | AgentControlOp::ClearUnknownDraft(_)
        | AgentControlOp::HostResources(_) => return None,
    };
    let line = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.is_empty() {
        return None;
    }
    if line.chars().count() <= AUDIT_TEXT_MAX_CHARS {
        return Some(line);
    }
    let mut short: String = line.chars().take(AUDIT_TEXT_MAX_CHARS - 1).collect();
    short.push('…');
    Some(short)
}
