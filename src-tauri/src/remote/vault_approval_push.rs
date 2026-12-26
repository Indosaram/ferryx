//! Phone alerts for pending vault approvals: one per request, withdrawn once it is answered.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Instant;

use tokio::sync::watch;

use super::state::RemoteGatewayState;

/// Starts the forwarder. It takes the broker's whole pending list each time, so a missed
/// intermediate list loses nothing that is still pending. `None` outside an async runtime.
pub(crate) fn start(state: &Arc<RemoteGatewayState>) -> Option<watch::Sender<serde_json::Value>> {
    let runtime = tokio::runtime::Handle::try_current().ok()?;
    let (sender, mut lists) = watch::channel(serde_json::Value::Null);
    let state = Arc::downgrade(state);
    runtime.spawn(async move {
        let mut announced: HashSet<String> = HashSet::new();
        while lists.changed().await.is_ok() {
            let list = lists.borrow_and_update().clone();
            let Some(state) = state.upgrade() else { return };
            let mut pending = HashSet::new();
            for approval in list.as_array().into_iter().flatten() {
                let Some(id) = approval.get("id").and_then(|id| id.as_str()) else {
                    continue;
                };
                let subject = format!("vault-{id}");
                if !announced.contains(&subject) {
                    state
                        .push_actor
                        .dispatch_vault_approval(
                            &state,
                            subject.clone(),
                            crate::vault::approvers::describe(approval),
                            Instant::now(),
                        )
                        .await;
                }
                pending.insert(subject);
            }
            for answered in announced.difference(&pending) {
                state
                    .push_actor
                    .acknowledge_session(&state, answered, true)
                    .await;
            }
            announced = pending;
        }
    });
    Some(sender)
}
