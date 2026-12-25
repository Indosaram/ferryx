//! The owner's `orchestration` request envelope: the parts view, the settings, and Stop
//! everything / Resume. It travels the same route as every supervisor request, so the desktop, a
//! phone and a standby all reach the lease holder's hub.

use std::sync::Arc;

use ferryx_hub::goals::SqlitePool;
use ferryx_hub::running_bot::BotSlot;
use ferryx_hub::supervisor::orchestration::{AgentHost, HarnessInfo};
use ferryx_hub::supervisor::orchestration_view::{self, OwnerChange};
use ferryx_hub::supervisor::owner_commands;
use ferryx_hub::supervisor::request::RequestFailure;
use ferryx_hub::HubError;
use serde_json::{json, Value};

use super::{mark_committed, SupervisorCaller};
use crate::remote::state::RemoteGatewayState;

pub(super) const ORCHESTRATION_ACTION: &str = "orchestration";

static HOST: BotSlot<Arc<dyn AgentHost>> = BotSlot::new();

/// Gives the owner's views the harness list, and "stop everything" the runs' host.
pub fn install_orchestration_host(host: Arc<dyn AgentHost>) {
    owner_commands::install_agent_host(host.clone());
    HOST.set(host);
}

fn failure(error: HubError) -> RequestFailure {
    let code = match error {
        HubError::Config(_) => "INVALID_REQUEST",
        _ => "INTERNAL",
    };
    RequestFailure::new(code, error.to_string())
}

fn operation(envelope: &Value) -> &str {
    envelope["payload"]["op"].as_str().unwrap_or_default()
}

/// Only the owner's own surfaces change what the bot may do: a CLI or MCP caller is an agent's
/// process, so it may read the view and nothing else.
pub(super) fn admit(caller: &SupervisorCaller, envelope: &Value) -> Result<(), RequestFailure> {
    if matches!(caller, SupervisorCaller::Cli | SupervisorCaller::Mcp)
        && operation(envelope) != "view"
    {
        return Err(RequestFailure::new(
            "FORBIDDEN",
            "only the owner's app can change orchestration settings",
        ));
    }
    Ok(())
}

async fn harnesses() -> Result<Vec<HarnessInfo>, String> {
    match HOST.get() {
        Some(host) => host.harnesses().await.map_err(|error| error.to_string()),
        None => Err("no agent host runs in this hub".to_owned()),
    }
}

/// Serves one admitted envelope and answers with the view after it.
pub(super) async fn serve(
    state: &RemoteGatewayState,
    pool: &SqlitePool,
    envelope: &Value,
) -> Result<Value, RequestFailure> {
    let op = operation(envelope);
    let mut stop_failures = Vec::new();
    match op {
        "view" => {}
        "stop" => {
            stop_failures = owner_commands::stop_all(pool)
                .await
                .map_err(failure)?
                .failed
        }
        "resume" => {
            owner_commands::resume(pool).await.map_err(failure)?;
        }
        _ => {
            let change: OwnerChange = serde_json::from_value(envelope["payload"].clone())
                .map_err(|error| RequestFailure::new("INVALID_REQUEST", error.to_string()))?;
            // Removing a limit works without a host; naming a harness needs it.
            let known = harnesses().await.unwrap_or_default();
            orchestration_view::apply(pool, change, &known)
                .await
                .map_err(failure)?;
        }
    }
    if op != "view" {
        mark_committed();
        crate::remote::server::agent_control_service::publish_supervisor_changed(
            state,
            json!({ "supervisorRequest": ORCHESTRATION_ACTION }),
        );
    }
    let view = orchestration_view::view(pool, harnesses().await)
        .await
        .map_err(failure)?;
    Ok(json!({ "action": ORCHESTRATION_ACTION, "view": view, "stopFailures": stop_failures }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_agent_process_may_only_read_the_view() {
        let envelope = |op: &str| json!({ "payload": { "op": op } });
        for caller in [SupervisorCaller::Cli, SupervisorCaller::Mcp] {
            assert!(admit(&caller, &envelope("view")).is_ok());
            assert_eq!(
                admit(&caller, &envelope("setRule")).unwrap_err().code,
                "FORBIDDEN"
            );
        }
        assert!(admit(&SupervisorCaller::Desktop, &envelope("stop")).is_ok());
    }
}
