//! Owning lane: lane 5 (plan `goat-supervisor-lease-chat-ui` rev 4). Implement the standby's
//! offline chat outbox: one owner-only file in the daemon data dir (never under the hub dir a
//! checkpoint import replaces), atomic writes through `crate::ipc::run_blocking`, at most 200
//! entries and 1 MiB (`CHAT_OUTBOX_FULL`), entries shaped as
//! `ferryx_hub::supervisor_chat::ops::OutboxEntry`, and the daemon-lifetime FIFO driver
//! [`spawn_driver`] (woken by holder link up, this machine becoming holder, a new enqueue and a
//! 30 s tick). Because the holder de-duplicates by `requestId`, a send whose answer was lost IS
//! retried: the deliberate exception to `holder_forward`'s "a lost answer is never sent again".
//!
//! [`spawn_driver`] is called once at daemon start (`hub_runtime::spawn_chat_runtime`); its
//! signature is frozen by Task 1. Until lane 5 lands the driver does nothing.
use std::sync::Arc;

use crate::remote::state::RemoteGatewayState;

/// Starts the outbox driver for the daemon's lifetime.
pub(crate) fn spawn_driver(state: Arc<RemoteGatewayState>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let _ = state;
    })
}
