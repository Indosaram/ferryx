//! Typed supervisor request refusal shared by holder lease checks, supervisor request service,
//! MCP and HTTP adapters.
use crate::goals::types::GoalError;
use crate::supervisor::{SupervisorError, TURN_LIMIT};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub use ferryx_hub_proto::supervisor::{status_for_code, Action};

/// Structured recovery action attached to a [`RequestFailure`] so desktop/mobile clients can
/// render a guided remediation alongside the error message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ErrorAction {
    Link { url: String, label: String },
    Reconnect { target: String, label: String },
    OpenSettings { section: String, label: String },
}

/// A typed refusal with its stable wire code and HTTP status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(rename_all = "camelCase")]
#[error("{code}: {message}")]
pub struct RequestFailure {
    pub code: String,
    pub status: u16,
    pub message: String,
    /// SUPERVISOR_STANDBY only: the lease holder `(machine id, label)` the caller should use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder: Option<(Option<String>, Option<String>)>,
    /// Optional human-facing message suitable for direct UI display.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_message: Option<String>,
    /// Optional structured recovery action for the client UI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<ErrorAction>,
}

impl RequestFailure {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_owned(),
            status: status_for_code(code),
            message: message.into(),
            holder: None,
            user_message: None,
            action: None,
        }
    }

    pub fn with_holder(
        mut self,
        holder_machine_id: Option<String>,
        holder_label: Option<String>,
    ) -> Self {
        self.holder = Some((holder_machine_id, holder_label));
        self
    }

    pub fn with_user_message(mut self, user_message: impl Into<String>) -> Self {
        self.user_message = Some(user_message.into());
        self
    }

    pub fn with_action(mut self, action: ErrorAction) -> Self {
        self.action = Some(action);
        self
    }

    pub fn invalid(message: impl std::fmt::Display) -> Self {
        Self::new("INVALID_REQUEST", message.to_string())
    }

    /// The machine envelope fields every adapter reports.
    pub fn to_json(&self) -> Value {
        let mut value = json!({"code": self.code, "status": self.status, "message": self.message});
        if let Some((holder_machine_id, holder_label)) = &self.holder {
            value["holderMachineId"] = json!(holder_machine_id);
            value["holderLabel"] = json!(holder_label);
        }
        if let Some(user_message) = &self.user_message {
            value["userMessage"] = json!(user_message);
        }
        if let Some(action) = &self.action {
            value["action"] = json!(action);
        }
        value
    }
}

impl From<sqlx::Error> for RequestFailure {
    fn from(error: sqlx::Error) -> Self {
        RequestFailure::new("STORAGE", error.to_string())
    }
}

impl From<ferryx_hub_proto::ProtoError> for RequestFailure {
    fn from(error: ferryx_hub_proto::ProtoError) -> Self {
        RequestFailure::new("INVALID_REQUEST", error.to_string())
    }
}

impl From<SupervisorError> for RequestFailure {
    fn from(error: SupervisorError) -> Self {
        RequestFailure::new(error.code(), error.to_string())
    }
}

impl From<GoalError> for RequestFailure {
    fn from(error: GoalError) -> Self {
        let code = match &error {
            GoalError::TurnInFlight(_) | GoalError::RevisionChanged { .. } => "REVISION_CONFLICT",
            GoalError::NoContract(_) => "NOT_FOUND",
            GoalError::TurnLimit { .. } => TURN_LIMIT,
            GoalError::JudgeUnavailable => "JUDGE_UNAVAILABLE",
            GoalError::SupervisorFault(fault) => fault.code(),
            GoalError::Sql(_) | GoalError::Hub(_) => "STORAGE",
            _ => "INVALID_REQUEST",
        };
        RequestFailure::new(code, error.to_string())
    }
}
