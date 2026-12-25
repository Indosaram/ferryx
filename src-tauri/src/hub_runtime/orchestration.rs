//! The owner's `orchestration` request envelope: the parts view, the settings, and Stop
//! everything / Resume. It travels the same route as every supervisor request, so the desktop, a
//! phone and a standby all reach the lease holder's hub.

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use ferryx_hub::goals::SqlitePool;
use ferryx_hub::supervisor::orchestration::HarnessInfo;
use ferryx_hub::supervisor::orchestration_view::{self, OwnerChange};
use ferryx_hub::supervisor::request::RequestFailure;
use ferryx_hub::HubError;
use serde_json::{json, Value};

use super::{mark_committed, SupervisorCaller};
use crate::remote::state::RemoteGatewayState;

pub(super) const ORCHESTRATION_ACTION: &str = "orchestration";

/// What needs the running agent host: its harness list, and stopping or resuming live runs.
#[async_trait]
pub trait OrchestrationControl: Send + Sync {
    async fn harnesses(&self) -> ferryx_hub::Result<Vec<HarnessInfo>>;
    async fn stop_everything(&self, pool: &SqlitePool) -> ferryx_hub::Result<()>;
    async fn resume(&self, pool: &SqlitePool) -> ferryx_hub::Result<()>;
}

static CONTROL: OnceLock<Arc<dyn OrchestrationControl>> = OnceLock::new();

/// Installs the daemon's one agent host. A second install is ignored.
pub fn install_orchestration_control(control: Arc<dyn OrchestrationControl>) {
    if CONTROL.set(control).is_err() {
        tracing::warn!("the orchestration control is already installed");
    }
}

const NO_HOST: &str = "no agent host runs in this hub";

fn control() -> Result<&'static Arc<dyn OrchestrationControl>, RequestFailure> {
    CONTROL
        .get()
        .ok_or_else(|| RequestFailure::new("UNSUPPORTED", NO_HOST))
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
    match CONTROL.get() {
        Some(control) => control.harnesses().await.map_err(|error| error.to_string()),
        None => Err(NO_HOST.to_owned()),
    }
}

/// Serves one admitted envelope and answers with the view after it.
pub(super) async fn serve(
    state: &RemoteGatewayState,
    pool: &SqlitePool,
    envelope: &Value,
) -> Result<Value, RequestFailure> {
    let op = operation(envelope);
    let writes = op != "view";
    match op {
        "view" => {}
        "stop" => control()?.stop_everything(pool).await.map_err(failure)?,
        "resume" => control()?.resume(pool).await.map_err(failure)?,
        _ => {
            let change: OwnerChange = serde_json::from_value(envelope["payload"].clone())
                .map_err(|error| RequestFailure::new("INVALID_REQUEST", error.to_string()))?;
            // Removing a row or a usage limit works without a host; naming a harness needs it.
            let known = harnesses().await.unwrap_or_default();
            orchestration_view::apply(pool, change, &known)
                .await
                .map_err(failure)?;
        }
    }
    if writes {
        mark_committed();
        crate::remote::server::agent_control_service::publish_supervisor_changed(
            state,
            json!({ "supervisorRequest": ORCHESTRATION_ACTION }),
        );
    }
    let view = orchestration_view::view(pool, harnesses().await)
        .await
        .map_err(failure)?;
    Ok(json!({ "action": ORCHESTRATION_ACTION, "view": view }))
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
