use serde::{Deserialize, Serialize};

/// Structured interactive prompt metadata attached optionally to an attention episode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum PromptAction {
    ToolApproval {
        #[serde(rename = "toolName")]
        tool_name: String,
        summary: String,
    },
    PermissionOverlay {
        scope: String,
    },
    AskOverlay {
        question: String,
        options: Vec<String>,
    },
    Questions {
        count: u32,
    },
    PlanReview {
        #[serde(rename = "planTitle")]
        plan_title: String,
    },
}

pub fn until_is_known(until: &str) -> bool {
    matches!(until, "any" | "prompt" | "working" | "blocked" | "idle")
}
