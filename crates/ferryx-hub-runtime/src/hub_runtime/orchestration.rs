//! The owner's `orchestration` request envelope: the parts view, the settings, and Stop
//! everything / Resume. It travels the same route as every supervisor request, so the desktop, a
//! phone and a standby all reach the lease holder's hub.

use std::sync::Arc;

use ferryx_hub::goals::SqlitePool;
use ferryx_hub::supervisor::orchestration::{AgentAccounts, AgentHost, HarnessInfo};
use ferryx_hub::supervisor::orchestration_view::{self, OwnerChange};
use ferryx_hub::supervisor::owner_commands;
use ferryx_hub::supervisor::request::RequestFailure;
use ferryx_hub::supervisor::SupervisorRuntime;
use ferryx_hub::HubError;
use serde_json::{json, Value};

use super::{mark_committed, SupervisorCaller};
use crate::agent_accounts::AgentAccountStore;
use crate::remote::state::RemoteGatewayState;

pub(super) const ORCHESTRATION_ACTION: &str = "orchestration";

/// Gives "stop everything" the harness host, which alone can stop a run an earlier build started
/// on it. The owner's views list the agents that run in panes ([`harnesses`]), not this host's
/// harnesses.
pub fn install_orchestration_host(host: Arc<dyn AgentHost>) {
    owner_commands::install_agent_host(host);
}

/// This computer's account profiles, for the runs that name one.
pub(super) struct StoredAccounts;

impl AgentAccounts for StoredAccounts {
    fn env(&self, harness: &str, account: &str) -> Result<Vec<(String, String)>, String> {
        let store = AgentAccountStore::from_env().map_err(|error| error.to_string())?;
        account_env(&store, harness, account)
    }
}

/// The variables that sign `harness` in as `account`. A provider's agent carries its name
/// (`claude`; `claude-acp` of the earlier host reads as it) and reads the same home. An account
/// whose last check stopped at a sign-in screen is named as not signed in before any run.
fn account_env(
    store: &AgentAccountStore,
    harness: &str,
    account: &str,
) -> Result<Vec<(String, String)>, String> {
    use crate::agent_accounts::probe_claude::INTERACTIVE_PROMPT_REQUIRED;
    use crate::agent_accounts::QuotaStatus;
    let provider = ferryx_hub_proto::harness::pane_agent(harness);
    let usable: Vec<_> = store
        .load()
        .map_err(|error| error.to_string())?
        .profiles
        .into_iter()
        .filter(|profile| profile.enabled && profile.provider.as_str() == provider)
        .collect();
    let Some(profile) = usable.iter().find(|profile| profile.id == account) else {
        let known = if usable.is_empty() {
            "it has none".to_owned()
        } else {
            let ids: Vec<&str> = usable.iter().map(|profile| profile.id.as_str()).collect();
            format!("it has {}", ids.join(", "))
        };
        return Err(format!(
            "harness {harness} has no enabled account {account}; {known}"
        ));
    };
    if let Some(QuotaStatus::ProbeBlocked { reason }) =
        profile.last_quota.as_ref().map(|quota| &quota.status)
    {
        if reason == INTERACTIVE_PROMPT_REQUIRED {
            return Err(format!(
                "account {account} of {provider} is not signed in (login required): its last \
                 check stopped at a sign-in, trust or consent screen; open {provider} with it \
                 once and finish that screen"
            ));
        }
    }
    let home = store
        .resolve_account_home(account)
        .map_err(|error| error.to_string())?;
    let (name, path) = home.variable();
    Ok(vec![(name.to_owned(), path.to_string_lossy().into_owned())])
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

/// The agents delegated work, reviews and jobs run on: the same list, from the same pane host,
/// that the run queue chooses from, so the ids the owner sees are the ids that run.
async fn harnesses() -> Result<Vec<HarnessInfo>, String> {
    use ferryx_hub::supervisor::pane_host;
    let launcher = pane_host::installed()
        .or_else(pane_host::job_launcher)
        .ok_or_else(|| "no pane host runs in this hub".to_owned())?;
    launcher
        .host()
        .agents()
        .await
        .map_err(|error| error.to_string())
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
            orchestration_view::apply(pool, &SupervisorRuntime::current(), change, &known)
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
    fn an_account_signs_in_only_its_own_provider_s_harnesses() {
        use crate::agent_accounts::{AccountProvider, UpsertAccountRequest};
        let dir = tempfile::tempdir().unwrap();
        let store = AgentAccountStore::new(dir.path());
        let account = UpsertAccountRequest {
            id: "work".into(),
            provider: AccountProvider::Claude,
            label: None,
            enabled: None,
            claude_usage_probe_opt_in: None,
        };
        store.upsert(account, 1).unwrap();
        for harness in ["claude", "claude-acp"] {
            let env = account_env(&store, harness, "work").unwrap();
            assert_eq!(env[0].0, "CLAUDE_CONFIG_DIR");
            assert!(std::path::Path::new(&env[0].1).is_dir());
        }
        assert!(account_env(&store, "codex", "work").is_err());
        assert!(account_env(&store, "claude", "home")
            .unwrap_err()
            .contains("it has work"));
        store.set_enabled("work", false).unwrap();
        assert!(account_env(&store, "claude", "work").is_err());
    }

    #[test]
    fn an_account_stopped_at_a_sign_in_screen_is_named_before_a_run() {
        use crate::agent_accounts::probe_claude::INTERACTIVE_PROMPT_REQUIRED;
        use crate::agent_accounts::{
            AccountProvider, QuotaSnapshot, QuotaStatus, UpsertAccountRequest,
        };
        let dir = tempfile::tempdir().unwrap();
        let store = AgentAccountStore::new(dir.path());
        let account = UpsertAccountRequest {
            id: "work".into(),
            provider: AccountProvider::Claude,
            label: None,
            enabled: None,
            claude_usage_probe_opt_in: None,
        };
        store.upsert(account, 1).unwrap();
        let blocked = QuotaStatus::ProbeBlocked {
            reason: INTERACTIVE_PROMPT_REQUIRED.into(),
        };
        store
            .record_quota("work", QuotaSnapshot::without_numbers(blocked, 2))
            .unwrap();
        let why = account_env(&store, "claude", "work").unwrap_err();
        assert!(why.contains("not signed in"), "{why}");
        assert!(ferryx_hub::supervisor::fault::is_sign_in(&why), "{why}");
        store
            .record_quota("work", QuotaSnapshot::unknown(3))
            .unwrap();
        assert!(account_env(&store, "claude", "work").is_ok());
    }

    #[test]
    fn an_agent_process_may_only_read_the_view() {
        let envelope = |op: &str| json!({ "payload": { "op": op } });
        for caller in [SupervisorCaller::Cli, SupervisorCaller::Mcp] {
            assert!(admit(&caller, &envelope("view")).is_ok());
            for op in [
                "setRule",
                "setBacklogPriority",
                "cancelBacklogItem",
                "answerBacklogItem",
                "setBacklogPaused",
                "setBacklogLimit",
                "setDelivery",
                "retryDelivery",
                "answerDelivery",
            ] {
                assert_eq!(admit(&caller, &envelope(op)).unwrap_err().code, "FORBIDDEN");
            }
        }
        let phone = SupervisorCaller::Remote {
            device_id: "phone".into(),
        };
        for caller in [SupervisorCaller::Desktop, phone] {
            assert!(admit(&caller, &envelope("stop")).is_ok());
            assert!(admit(&caller, &envelope("cancelBacklogItem")).is_ok());
        }
    }
}
