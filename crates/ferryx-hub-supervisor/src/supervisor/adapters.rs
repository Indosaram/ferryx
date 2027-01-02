//! Production adapters behind the supervisor's session tools: [`SessionControl`] over
//! [`AgentControl`] (the daemon's owner-socket bridge in production).
//!
//! Every write the adapters make carries a request id that starts with
//! [`SUPERVISOR_REQUEST_PREFIX`], which is how the daemon tells a supervisor answer from the
//! owner's own and keeps the owner's answer history free of the supervisor's choices.
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use sqlx::SqlitePool;

use crate::agent_control::{AgentControl, AgentOp, LOCAL_HOST_ID};
use crate::error::{HubError, Result};

/// Request ids of writes the supervisor itself made start with this.
pub const SUPERVISOR_REQUEST_PREFIX: &str = "sup-tool-";

/// True for a request id minted by the supervisor, never for the owner's own click or typing.
pub fn is_supervisor_request(request_id: Option<&str>) -> bool {
    request_id.is_some_and(|id| id.starts_with(SUPERVISOR_REQUEST_PREFIX))
}

/// The agent control the supervisor's session tools run on. It wraps the daemon's bridge so
/// that every call the tools make is
/// - owner-only: the hub database must hold exactly one supervisor owner identity;
/// - routed by where the session lives: a session ref naming this computer (`"local"` or the
///   gateway's own host id) goes to the local daemon, any other host id to that paired host;
/// - marked as the supervisor's: every mutation carries a request id starting with
///   [`SUPERVISOR_REQUEST_PREFIX`], so the daemon never learns it as the owner's own answer.
pub struct SupervisorAgentControl {
    inner: Arc<dyn AgentControl>,
    local_hosts: Vec<String>,
    pool: SqlitePool,
}

impl SupervisorAgentControl {
    pub fn new(inner: Arc<dyn AgentControl>, local_hosts: Vec<String>, pool: SqlitePool) -> Self {
        Self {
            inner,
            local_hosts,
            pool,
        }
    }
}

fn marked(request_id: String) -> String {
    if request_id.starts_with(SUPERVISOR_REQUEST_PREFIX) {
        request_id
    } else {
        format!("{SUPERVISOR_REQUEST_PREFIX}{request_id}")
    }
}

#[async_trait]
impl AgentControl for SupervisorAgentControl {
    async fn execute(&self, host_id: Option<&str>, op: AgentOp) -> Result<Value> {
        super::admission::installation_owner(&self.pool)
            .await
            .map_err(|error| HubError::message(error.to_string()))?;
        let host = host_id.filter(|host| {
            !host.is_empty()
                && *host != LOCAL_HOST_ID
                && !self.local_hosts.iter().any(|known| known == host)
        });
        let op = match op {
            AgentOp::Send {
                session_id,
                text,
                request_id,
                receipt: false,
            } => AgentOp::Send {
                session_id,
                text,
                request_id: marked(request_id),
                receipt: false,
            },
            AgentOp::Answer {
                session_id,
                prompt_id,
                screen_revision,
                answer,
                request_id,
            } => AgentOp::Answer {
                session_id,
                prompt_id,
                screen_revision,
                answer,
                request_id: marked(request_id),
            },
            AgentOp::Stop {
                session_id,
                request_id,
            } => AgentOp::Stop {
                session_id,
                request_id: marked(request_id),
            },
            other => other,
        };
        self.inner.execute(host, op).await
    }
}
