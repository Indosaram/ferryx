//! Approval buttons become one agent-control Answer. The screen revision travels with the click.
use serde_json::{json, Value};

use crate::agent_control::AgentOp;
use crate::error::{HubError, Result};

const FERRYX_PREFIX: &str = "ferryx:approval:";
/// Buttons an older gateway posted. They name a decision word, not an option of a shown card,
/// so a click only says the card is stale.
const RETIRED_PREFIX: &str = "omon:approval:";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalClick {
    pub session_id: String,
    pub prompt_id: String,
    pub screen_revision: String,
    pub option_index: u32,
    pub decision: String,
}

pub fn parse_approval_value(value: &str) -> Option<ApprovalClick> {
    if let Some(rest) = value.strip_prefix(FERRYX_PREFIX) {
        let mut parts = rest.split(':');
        let session_id = parts.next()?.to_owned();
        let prompt_id = parts.next()?.to_owned();
        let screen_revision = parts.next()?.to_owned();
        let option_index: u32 = parts.next()?.parse().ok()?;
        let decision = parts.next().unwrap_or("once").to_owned();
        if session_id.is_empty()
            || prompt_id.is_empty()
            || screen_revision.is_empty()
            || parts.next().is_some()
        {
            return None;
        }
        return Some(ApprovalClick {
            session_id,
            prompt_id,
            screen_revision,
            option_index,
            decision,
        });
    }
    None
}

pub fn answer_op(click: &ApprovalClick, request_id: &str) -> AgentOp {
    AgentOp::Answer {
        session_id: click.session_id.clone(),
        prompt_id: click.prompt_id.clone(),
        screen_revision: click.screen_revision.clone(),
        answer: json!({ "optionIndex": click.option_index }),
        request_id: request_id.to_owned(),
    }
}

/// Idempotency key for one prompt on one screen. The option is not part of the key, so
/// clicking the same option again replays and a different option conflicts as already answered.
/// An empty host is this machine.
pub fn approval_request_id(host_id: &str, click: &ApprovalClick) -> String {
    let host = {
        let trimmed = host_id.trim();
        if trimmed.is_empty() {
            "local"
        } else {
            trimmed
        }
    };
    format!(
        "slack-approval:{host}:{}:{}:{}",
        click.session_id, click.screen_revision, click.prompt_id
    )
}

/// How a failed answer should be explained to the person who clicked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClickFailure {
    /// Same card, different option, or the card's answer was already sent.
    AlreadyAnswered,
    /// The first click with this id is still in the daemon.
    InFlight,
    /// The screen moved on; the prompt the card named is gone.
    Stale,
    /// Anything else. The card itself should show the error.
    Other,
}

pub fn click_failure_kind(message: &str) -> ClickFailure {
    if message.contains("already in flight") {
        ClickFailure::InFlight
    } else if message.contains("already used with a different payload")
        || message.contains("already sent")
        || message.contains("already answered")
    {
        ClickFailure::AlreadyAnswered
    } else if message.contains("screen changed") || message.contains("no longer on screen") {
        ClickFailure::Stale
    } else {
        ClickFailure::Other
    }
}

/// Slack `block_actions` from the owner in his DM. A stranger's click, and the owner's own click
/// in a shared channel (an approval is answered only in the app or the DM), are refused and
/// produce no op. `host_id` is part of the answer's idempotency key.
pub fn slack_approval_op(
    payload: &Value,
    owner_id: &str,
    host_id: &str,
) -> Result<Option<AgentOp>> {
    if payload.get("type").and_then(Value::as_str) != Some("block_actions") {
        return Ok(None);
    }
    let user = payload
        .pointer("/user/id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let values: Vec<&str> = payload
        .get("actions")
        .and_then(Value::as_array)
        .map(|actions| {
            actions
                .iter()
                .filter_map(|action| action.get("value").and_then(Value::as_str))
                .filter(|value| {
                    value.starts_with(FERRYX_PREFIX) || value.starts_with(RETIRED_PREFIX)
                })
                .collect()
        })
        .unwrap_or_default();
    if values.is_empty() {
        return Ok(None);
    }
    if user.is_empty() || user != owner_id {
        return Err(HubError::message(
            "slack approval click is not from the owner",
        ));
    }
    if crate::chat::notice::slack_click_shared(payload) {
        return Err(HubError::message(
            "slack approval click came from a shared channel",
        ));
    }
    if let Some(click) = values.iter().find_map(|value| parse_approval_value(value)) {
        return Ok(Some(answer_op(
            &click,
            &approval_request_id(host_id, &click),
        )));
    }
    if values.iter().any(|value| value.starts_with(RETIRED_PREFIX)) {
        return Err(HubError::message(
            "this question is no longer on screen; look at the terminal",
        ));
    }
    Err(HubError::message("slack approval value is malformed"))
}
