//! The seams of the supervisor chat path, frozen by plan Task 1 (`goat-supervisor-lease-chat-ui`
//! rev 4) so the daemon lanes test against fakes: [`ChatBackend`] runs an op on this machine's
//! hub (lane 5's `chat_dispatch::GenerationChatBackend`), [`MemoryBackend`] answers memory ops
//! and exchange rounds from the local memory store on every role (lane 7's
//! `memory_sync::StoreMemoryBackend`), and [`HolderChannel`] sends one call to the lease holder
//! over the paired end-to-end channel ([`LinkHolderChannel`], complete here).
//!
//! Changing a trait is a contract amendment through the integrator; no lane edits this file.
use async_trait::async_trait;
use ferryx_hub::supervisor::request::RequestFailure;
use ferryx_hub::supervisor_chat::ops::{ChatCaller, ChatOp};
use ferryx_hub::sync::{MemoryExchangeRequest, MemoryExchangeResponse};
use serde_json::Value;

use super::holder_forward::{forward, HolderCall, HolderRoute};
use super::holder_link::{self, Holder};
use crate::daemon::client::DaemonClient;

/// Runs one chat op on this machine's hub (holder or unleased only).
#[async_trait]
pub(crate) trait ChatBackend: Send + Sync {
    async fn run(&self, op: ChatOp, caller: ChatCaller) -> Result<Value, RequestFailure>;
}

/// The local memory store, open on every lease role.
#[async_trait]
pub(crate) trait MemoryBackend: Send + Sync {
    /// `queryMemories`, `putMemory` or `forgetMemory`; any other op is `INVALID_REQUEST`.
    async fn run(&self, op: ChatOp) -> Result<Value, RequestFailure>;
    /// Serves one exchange round a peer sent (`supervisor/peer/memory-sync`).
    async fn apply_exchange(
        &self,
        request: MemoryExchangeRequest,
    ) -> Result<MemoryExchangeResponse, RequestFailure>;
}

/// The lease holder as a standby reaches it.
#[async_trait]
pub(crate) trait HolderChannel: Send + Sync {
    /// The holder this daemon follows; `None` while it holds the lease or runs unleased.
    fn holder(&self) -> Option<Holder>;
    /// Sends one call to the holder once; a holder without the call's capability is refused
    /// before anything is sent (`SUPERVISOR_HOLDER_OUTDATED`).
    async fn send(&self, call: HolderCall) -> Result<Value, RequestFailure>;
}

/// [`HolderChannel`] over this daemon's [`holder_link::LINK`].
pub(crate) struct LinkHolderChannel;

#[async_trait]
impl HolderChannel for LinkHolderChannel {
    fn holder(&self) -> Option<Holder> {
        super::current_holder()
    }

    async fn send(&self, call: HolderCall) -> Result<Value, RequestFailure> {
        let Some(holder) = self.holder() else {
            return Err(RequestFailure::new(
                "INVALID_STATE",
                "this machine holds the supervisor lease or runs unleased; there is no holder to send to",
            ));
        };
        let hosts = holder_link::DaemonPairedHosts(DaemonClient::new());
        let route = HolderRoute {
            link: &holder_link::LINK,
            holder: &holder,
            hosts: &hosts,
            account: &holder_link::AccountService,
        };
        forward(&route, call).await
    }
}
