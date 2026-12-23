//! The holder channel of a machine that hosts no bot but syncs memory with a bot's group (D9): it
//! follows no lease, so it asks the relay which machine holds the group's bot
//! (`SupervisorHolderLookup`) and reaches it over the existing paired peer route.
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use async_trait::async_trait;
use ferryx_hub::supervisor::request::RequestFailure;
use ferryx_hub::supervisor_home::SupervisorId;
use serde_json::Value;
use tokio::sync::watch;

use super::chat_seams::HolderChannel;
use super::holder_forward::HolderCall;
use super::holder_link::{Holder, ServicePairedHosts};
use super::memory_sync::{wait_stop, SyncStatus};
use crate::paired_host::client::Operation;
use crate::remote::state::RemoteGatewayState;

/// How often the holder is asked for again; the lookup answers from its cache while the lease it
/// found is live.
const REFRESH: Duration = Duration::from_secs(30);

pub(super) struct GroupHolderChannel {
    bot: SupervisorId,
    gateway: Weak<RemoteGatewayState>,
    holder: Mutex<Option<Holder>>,
    status: Arc<Mutex<SyncStatus>>,
}

impl GroupHolderChannel {
    pub(super) fn new(
        bot: SupervisorId,
        gateway: Weak<RemoteGatewayState>,
        status: Arc<Mutex<SyncStatus>>,
    ) -> Self {
        Self {
            bot,
            gateway,
            holder: Mutex::default(),
            status,
        }
    }

    async fn look_up(&self) -> Option<Holder> {
        let relay = self.gateway.upgrade()?.relay_client.read().clone()?;
        let found = super::HOLDER_LOOKUP.holder(&relay, &self.bot).await;
        let holder = match found {
            Ok(holder) => holder?,
            Err(error) => {
                tracing::debug!(bot = %self.bot, code = %error.code, "the memory group's holder was not found");
                return None;
            }
        };
        // A lease this machine held before it stopped hosting is nobody to sync with.
        (holder.machine_id != super::lease_machine_id().await).then_some(Holder {
            machine_id: Some(holder.machine_id),
            label: holder.label,
        })
    }

    async fn refresh(&self) {
        let found = self.look_up().await;
        self.status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .holder_offline = found.is_none();
        *self.holder.lock().unwrap_or_else(|e| e.into_inner()) = found;
    }

    /// Keeps the holder current until `stop`.
    pub(super) async fn follow(&self, mut stop: watch::Receiver<bool>) {
        loop {
            tokio::select! {
                biased;
                () = wait_stop(&mut stop) => return,
                () = self.refresh() => {}
            }
            tokio::select! {
                biased;
                () = wait_stop(&mut stop) => return,
                () = tokio::time::sleep(REFRESH) => {}
            }
        }
    }
}

#[async_trait]
impl HolderChannel for GroupHolderChannel {
    fn holder(&self) -> Option<Holder> {
        self.holder
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    async fn send(&self, call: HolderCall) -> Result<Value, RequestFailure> {
        let HolderCall::MemorySync(exchange) = call else {
            return Err(RequestFailure::new(
                "INVALID_REQUEST",
                "a machine that hosts no bot sends its group's holder only memory exchanges",
            ));
        };
        let unreachable = |what: &str| RequestFailure::new("SUPERVISOR_UNAVAILABLE", what);
        let state = self
            .gateway
            .upgrade()
            .ok_or_else(|| unreachable("this daemon is shutting down"))?;
        let holder = self
            .holder()
            .ok_or_else(|| unreachable("no machine holds this memory group's bot"))?;
        let hosts = state
            .paired_hosts()
            .ok_or_else(|| unreachable("this daemon has no paired machines service"))?;
        let exchange = serde_json::to_value(&exchange)
            .map_err(|error| RequestFailure::new("INVALID_REQUEST", error.to_string()))?;
        // The driver keeps its cursors for this holder: another machine must not answer.
        let answer = super::foreign_bot::call_holder(
            &ServicePairedHosts(hosts),
            &self.bot,
            &holder,
            Operation::SupervisorPeerMemorySync { exchange },
        )
        .await;
        if answer.is_err() {
            // A holder that moved is followed at once, not at the next refresh.
            self.refresh().await;
        }
        answer
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_group_without_a_reachable_holder_is_reported_offline() {
        let status = Arc::new(Mutex::new(SyncStatus::default()));
        let bot = SupervisorId::parse("work").unwrap();
        let channel = GroupHolderChannel::new(bot, Weak::new(), Arc::clone(&status));
        channel.refresh().await;
        assert_eq!(channel.holder(), None);
        assert!(status.lock().unwrap().holder_offline);
    }
}
