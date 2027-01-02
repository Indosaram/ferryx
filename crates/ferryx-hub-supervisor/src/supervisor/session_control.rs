//! [`SessionControl`] over agent control (plan todo 6, finding M9).
//!
//! Every call goes to the host named by the session ref through [`AgentControl`]; the daemon
//! adapter behind it is installed elsewhere. An answer needs the screen revision the prompt was
//! read at: [`AgentOp::Answer`] carries a revision the daemon compares with the live screen, so
//! a missing one is refused here, before any op is sent, rather than replaced by an empty or
//! made-up revision that the stale guard could not tell from a real one.
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};
use uuid::Uuid;

use super::panel_contract::{SessionControl, SessionRef};
use crate::agent_control::{AgentControl, AgentOp};
use crate::error::{HubError, Result};

/// Code that starts the refusal message of an answer without a screen revision.
pub const MISSING_SCREEN_REVISION: &str = "SUPERVISOR_SCREEN_REVISION_MISSING";

pub struct AgentSessionControl {
    control: Arc<dyn AgentControl>,
}

impl AgentSessionControl {
    pub fn new(control: Arc<dyn AgentControl>) -> Self {
        Self { control }
    }
}

#[async_trait]
impl SessionControl for AgentSessionControl {
    async fn stop(&self, session: &SessionRef) -> Result<()> {
        self.control
            .execute(
                Some(session.host_id()),
                AgentOp::Stop {
                    session_id: session.backend_session_id().to_owned(),
                    request_id: Uuid::new_v4().to_string(),
                },
            )
            .await
            .map(|_| ())
    }

    async fn send(&self, session: &SessionRef, text: &str) -> Result<()> {
        self.control
            .execute(
                Some(session.host_id()),
                AgentOp::Send {
                    session_id: session.backend_session_id().to_owned(),
                    text: text.to_owned(),
                    request_id: Uuid::new_v4().to_string(),
                    receipt: false,
                },
            )
            .await
            .map(|_| ())
    }

    async fn answer(
        &self,
        session: &SessionRef,
        prompt_id: &str,
        screen_revision: Option<&str>,
        option_index: usize,
    ) -> Result<Option<String>> {
        let Some(revision) = screen_revision.filter(|revision| !revision.trim().is_empty()) else {
            return Err(HubError::message(format!(
                "{MISSING_SCREEN_REVISION}: the answer names no screen revision, so it cannot be checked against the live prompt; read the session again"
            )));
        };
        let accepted = self
            .control
            .execute(
                Some(session.host_id()),
                AgentOp::Answer {
                    session_id: session.backend_session_id().to_owned(),
                    prompt_id: prompt_id.to_owned(),
                    screen_revision: revision.to_owned(),
                    answer: json!({ "optionIndex": option_index }),
                    request_id: Uuid::new_v4().to_string(),
                },
            )
            .await?;
        // Only the delivery receipt the host returned names an accepted request; a result
        // without one yields `None` rather than an id made up here.
        Ok(accepted
            .pointer("/receipt/requestId")
            .and_then(Value::as_str)
            .map(str::to_owned))
    }

    async fn read_tail(&self, session: &SessionRef, lines: usize) -> Result<String> {
        let read = self
            .control
            .execute(
                Some(session.host_id()),
                AgentOp::Read {
                    session_id: session.backend_session_id().to_owned(),
                },
            )
            .await?;
        let text = read
            .get("session")
            .unwrap_or(&read)
            .pointer("/screen/text")
            .and_then(Value::as_str)
            .ok_or_else(|| HubError::message("the session read carries no screen text"))?;
        let all: Vec<&str> = text.lines().collect();
        Ok(all[all.len().saturating_sub(lines)..].join("\n"))
    }
}
