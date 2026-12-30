//! The one daemon entry point of every supervisor chat op: desktop IPC
//! (`DaemonRequest::SupervisorChatV1`) and the phone's device routes
//! (`remote/supervisor_chat_api.rs`).
//!
//! - An older app's chat turn, stream and outbox ops (`sendTurn`, `cancelTurn`, `resumeStream`,
//!   `outboxList`, `outboxDiscard`) are refused here on every role, each as an older app reads
//!   best ([`ops::retired_answer`]): a send as not sent, the outbox as absent.
//! - Memory ops go to the local `MemoryBackend` on every role; they are never forwarded.
//! - On the holder or an unleased daemon every other op runs on this machine's hub
//!   ([`GenerationChatBackend`]) as the caller.
//! - On a standby every other op goes to the holder once as `HolderCall::Chat`; the holder runs
//!   it as this machine. A holder without `supervisorChatPeerV1` is refused before anything is
//!   sent (`SUPERVISOR_HOLDER_OUTDATED`, naming the update). Nothing on this path opens the
//!   local hub database.
//!
//! A paired device never registers or removes a harness, here or through the holder (it would
//! arrive there as this machine, which may).
use std::sync::Arc;

use async_trait::async_trait;
use ferryx_hub::supervisor::request::RequestFailure;
use ferryx_hub::supervisor_chat::ops::{self, ChatCaller, ChatOp};
use ferryx_hub::sync::MemoryStore;
use serde_json::Value;

use super::chat_seams::{ChatBackend, HolderChannel, LinkHolderChannel, MemoryBackend};
use super::holder_forward::HolderCall;
use super::memory_sync::StoreMemoryBackend;
use crate::remote::state::RemoteGatewayState;

/// Everything one chat op may reach.
pub struct ChatRoute<'a> {
    pub chat: &'a dyn ChatBackend,
    pub memory: &'a dyn MemoryBackend,
    pub holder: &'a dyn HolderChannel,
}

impl ChatRoute<'_> {
    /// This daemon's hub, memory store and holder link.
    pub fn daemon() -> Self {
        Self {
            chat: &GenerationChatBackend,
            memory: &StoreMemoryBackend,
            holder: &LinkHolderChannel,
        }
    }
}

/// Runs (or forwards) one chat op for `caller` on the hosted bot.
/// An explicit foreign `supervisor_id` (or an unhosted machine) is refused before anything
/// can touch the outbox (D15, D18).
pub async fn handle(
    state: &Arc<RemoteGatewayState>,
    op: ChatOp,
    caller: ChatCaller,
) -> Result<Value, RequestFailure> {
    handle_for(state, op, caller, None, super::AbsentBot::Hosted).await
}

/// [`handle`] scoped by `supervisor_id` (`AbsentBot::Hosted` for local/device callers,
/// `AbsentBot::Default` for paired peers). Foreign bots and unhosted machines never queue
/// sends in the local chat outbox.
pub async fn handle_for(
    state: &Arc<RemoteGatewayState>,
    op: ChatOp,
    caller: ChatCaller,
    supervisor_id: Option<&str>,
    absent: super::AbsentBot,
) -> Result<Value, RequestFailure> {
    let mutates = op.mutates();
    let result = handle_admitted(state, op, caller, supervisor_id, absent).await;
    if let (true, Ok(value)) = (mutates, &result) {
        super::mark_changed(value);
    }
    result
}

async fn handle_admitted(
    state: &Arc<RemoteGatewayState>,
    op: ChatOp,
    caller: ChatCaller,
    supervisor_id: Option<&str>,
    absent: super::AbsentBot,
) -> Result<Value, RequestFailure> {
    let bot = super::require_hosted_bot_async(Some(state), supervisor_id, absent).await?;
    let hosted = super::hosted_state();
    if !super::is_bot_served(&bot) {
        return Err(super::not_hosted_failure(&bot, &hosted));
    }
    // A standby forwards these like any other op; the holder answers them from its message route.
    if op.is_supervisor_pane() && LinkHolderChannel.holder().is_none() {
        return super::supervisor_pane_chat::run(state, op, caller).await;
    }
    dispatch(&ChatRoute::daemon(), op, caller).await
}

fn device_harness_write(op: &ChatOp, caller: &ChatCaller) -> bool {
    matches!(caller, ChatCaller::Device(_))
        && matches!(
            op,
            ChatOp::UpsertHarness { .. }
                | ChatOp::DeleteHarness { .. }
                | ChatOp::UpsertMcpServer { .. }
                | ChatOp::DeleteMcpServer { .. }
        )
}

/// A holder too old for supervisor chat, said in chat's terms.
fn named_upgrade(mut failure: RequestFailure) -> RequestFailure {
    if failure.code == ferryx_hub::holder::SUPERVISOR_HOLDER_OUTDATED {
        let holder = failure
            .holder
            .as_ref()
            .and_then(|(id, label)| label.clone().or_else(|| id.clone()))
            .unwrap_or_else(|| "the supervisor holder".to_owned());
        failure.message = format!(
            "{holder} runs an older Ferryx without supervisor chat; update Ferryx there to chat from this machine"
        );
    }
    failure
}

/// [`handle`] over `route`.
pub async fn dispatch(
    route: &ChatRoute<'_>,
    op: ChatOp,
    caller: ChatCaller,
) -> Result<Value, RequestFailure> {
    if op.is_retired_chat_turn() {
        return Err(ops::retired_answer(&op));
    }
    if op.is_memory() {
        return route.memory.run(op).await;
    }
    if device_harness_write(&op, &caller) {
        return Err(RequestFailure::new(
            "FORBIDDEN",
            "a paired device cannot register or remove a harness or MCP server",
        ));
    }
    if route.holder.holder().is_none() {
        return route.chat.run(op, caller).await;
    }
    route
        .holder
        .send(HolderCall::Chat(op))
        .await
        .map_err(named_upgrade)
}

/// [`ChatBackend`] on this daemon's running hub generation.
pub struct GenerationChatBackend;

#[async_trait]
impl ChatBackend for GenerationChatBackend {
    async fn run(&self, op: ChatOp, caller: ChatCaller) -> Result<Value, RequestFailure> {
        // A standby serves no hub: refused before anything opens or reads its database.
        if let Some(refusal) = super::standby_refusal() {
            return Err(refusal);
        }
        let (pool, memory) = generation_stores().await?;
        let mutates = op.mutates();
        let memory_write = op.is_memory() && mutates;
        let value = ops::run_op(&pool, &memory, op, caller).await?;
        if mutates {
            super::mark_changed(&value);
        }
        if memory_write {
            super::memory_sync::note_local_write();
        }
        Ok(value)
    }
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static TEST_STORES: std::cell::RefCell<Option<(ferryx_hub::goals::SqlitePool, MemoryStore)>> =
        const { std::cell::RefCell::new(None) };
}

/// Makes [`GenerationChatBackend`] on this test thread use `stores` as the running generation's.
#[cfg(any(test, feature = "test-support"))]
pub fn use_test_stores(stores: Option<(ferryx_hub::goals::SqlitePool, MemoryStore)>) {
    TEST_STORES.with(|slot| *slot.borrow_mut() = stores);
}

/// The open hub's pool and the memory store its generation serves.
async fn generation_stores() -> Result<(ferryx_hub::goals::SqlitePool, MemoryStore), RequestFailure>
{
    #[cfg(any(test, feature = "test-support"))]
    if let Some(stores) = TEST_STORES.with(|slot| slot.borrow().clone()) {
        return Ok(stores);
    }
    super::lifecycle::ensure_open().await;
    let Some((hub, _)) = super::supervisor_view() else {
        return Err(RequestFailure::new(
            "SUPERVISOR_UNAVAILABLE",
            "the supervisor hub is not open in this daemon",
        ));
    };
    let Some(memory) = super::memory_sync::current_store() else {
        return Err(RequestFailure::new(
            ferryx_hub::supervisor::request::MEMORY_UNAVAILABLE,
            "the supervisor memory store is not open on this machine",
        ));
    };
    Ok((hub.pool.clone(), memory))
}
