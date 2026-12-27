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
pub const SUPERVISOR_REQUEST_PREFIX: &str =
    ferryx_hub_proto::agent_control::SUPERVISOR_TOOL_REQUEST_PREFIX;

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
            } => AgentOp::Send {
                session_id,
                text,
                request_id: marked(request_id),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_control::RecordingControl;
    use serde_json::json;

    use crate::supervisor::panel_contract::{SessionControl, SessionRef};
    use crate::supervisor::session_control::AgentSessionControl;

    fn session(host: &str, id: &str) -> SessionRef {
        SessionRef::new(host, id)
    }

    async fn owned_pool() -> SqlitePool {
        let pool = crate::storage::memory().await.unwrap();
        crate::supervisor::provision_owner(
            &pool,
            "slack:T1:U-owner",
            "ferryx",
            "github.com/example/ferryx",
            "host-a",
            "/repo/.git",
        )
        .await
        .unwrap();
        pool
    }

    #[tokio::test]
    async fn the_session_tools_reach_agent_control_routed_and_marked_as_the_supervisor() {
        let recording = Arc::new(RecordingControl::default());
        let guarded = Arc::new(SupervisorAgentControl::new(
            recording.clone(),
            vec!["mac".to_owned()],
            owned_pool().await,
        ));
        let control = AgentSessionControl::new(guarded);

        control.stop(&session("mac", "s1")).await.unwrap();
        control
            .send(&session("local", "s2"), "continue")
            .await
            .unwrap();
        control
            .answer(&session("far", "s3"), "p1", Some("r7"), 1)
            .await
            .unwrap();
        control.read_tail(&session("mac", "s1"), 1).await.ok();

        let ops = recording.ops();
        assert_eq!(ops[0].0, None, "the gateway's own host id is this computer");
        assert!(matches!(&ops[0].1, AgentOp::Stop { session_id, request_id }
            if session_id == "s1" && is_supervisor_request(Some(request_id.as_str()))));
        assert_eq!(ops[1].0, None);
        assert!(matches!(&ops[1].1, AgentOp::Send { text, request_id, .. }
            if text == "continue" && is_supervisor_request(Some(request_id.as_str()))));
        assert_eq!(
            ops[2].0.as_deref(),
            Some("far"),
            "another host id is a paired host"
        );
        assert!(
            matches!(&ops[2].1, AgentOp::Answer { prompt_id, screen_revision, answer, request_id, .. }
            if prompt_id == "p1" && screen_revision == "r7"
                && answer == &json!({"optionIndex": 1})
                && is_supervisor_request(Some(request_id.as_str())))
        );
        assert!(matches!(&ops[3].1, AgentOp::Read { .. }));
    }

    #[tokio::test]
    async fn without_a_single_supervisor_owner_nothing_is_sent() {
        let pool = crate::storage::memory().await.unwrap();
        let recording = Arc::new(RecordingControl::default());
        let guarded = SupervisorAgentControl::new(recording.clone(), Vec::new(), pool.clone());
        assert!(guarded.execute(None, AgentOp::List).await.is_err());
        assert!(recording.ops().is_empty());

        crate::supervisor::provision_owner(
            &pool,
            "slack:T1:U-owner",
            "ferryx",
            "github.com/example/ferryx",
            "host-a",
            "/repo/.git",
        )
        .await
        .unwrap();
        guarded.execute(None, AgentOp::List).await.unwrap();
        assert_eq!(recording.ops().len(), 1);
    }
}
