//! The one daemon entry point of every supervisor chat op: desktop IPC
//! (`DaemonRequest::SupervisorChatV1`) and the phone's device routes
//! (`remote/supervisor_chat_api.rs`).
//!
//! - Outbox ops (`outboxList`, `outboxDiscard`) are this daemon's own on every role.
//! - Memory ops go to the local `MemoryBackend` on every role; they are never forwarded.
//! - On the holder or an unleased daemon every other op runs on this machine's hub
//!   ([`GenerationChatBackend`]) as the caller.
//! - On a standby every other op goes to the holder once as `HolderCall::Chat`; the holder runs
//!   it as this machine. A holder without `supervisorChatPeerV1` is refused before anything is
//!   sent (`SUPERVISOR_HOLDER_OUTDATED`, naming the update). A `sendTurn` gets a `requestId`
//!   here when the caller named none, and is queued in the chat outbox (`DeferredTurn::Queued`)
//!   when the holder cannot be reached, when no holder is known, or when an earlier send to the
//!   same thread is still queued (so turns reach the holder in order). Nothing on this path
//!   opens the local hub database.
//!
//! A paired device never registers or removes a harness, here or through the holder (it would
//! arrive there as this machine, which may).
use std::sync::Arc;

use async_trait::async_trait;
use ferryx_hub::supervisor::request::RequestFailure;
use ferryx_hub::supervisor_chat::ops::{self, ChatCaller, ChatEvent, ChatOp};
use ferryx_hub::sync::MemoryStore;
use serde_json::Value;

use super::chat_outbox::{self, Outbox};
use super::chat_seams::{ChatBackend, HolderChannel, LinkHolderChannel, MemoryBackend};
use super::holder_forward::HolderCall;
use super::memory_sync::StoreMemoryBackend;
use crate::remote::state::RemoteGatewayState;

/// Where chat events go: the desktop and the owner machine sockets in production.
pub(crate) type EventSink<'a> = dyn Fn(ChatEvent) + Send + Sync + 'a;

/// Everything one chat op may reach.
pub(crate) struct ChatRoute<'a> {
    pub chat: &'a dyn ChatBackend,
    pub memory: &'a dyn MemoryBackend,
    pub holder: &'a dyn HolderChannel,
    pub outbox: &'a Outbox,
    /// This machine's lease machine id (`originMachineId` of what it queues).
    pub machine_id: String,
    pub events: &'a EventSink<'a>,
}

impl<'a> ChatRoute<'a> {
    /// This daemon's hub, memory store and holder link.
    pub(crate) fn daemon(
        outbox: &'a Outbox,
        machine_id: String,
        events: &'a EventSink<'a>,
    ) -> Self {
        Self {
            chat: &GenerationChatBackend,
            memory: &StoreMemoryBackend,
            holder: &LinkHolderChannel,
            outbox,
            machine_id,
            events,
        }
    }
}

/// Runs (or forwards, or queues) one chat op for `caller` on the hosted bot.
/// An explicit foreign `supervisor_id` (or an unhosted machine) is refused before anything
/// can touch the outbox (D15, D18).
pub(crate) async fn handle(
    state: &Arc<RemoteGatewayState>,
    op: ChatOp,
    caller: ChatCaller,
) -> Result<Value, RequestFailure> {
    handle_for(state, op, caller, None, super::AbsentBot::Hosted).await
}

/// [`handle`] scoped by `supervisor_id` (`AbsentBot::Hosted` for local/device callers,
/// `AbsentBot::Default` for paired peers). Foreign bots and unhosted machines never queue
/// sends in the local chat outbox.
pub(crate) async fn handle_for(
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
    if hosted.bot() != Some(&bot) {
        return Err(super::not_hosted_failure(&bot, &hosted));
    }
    let Some(outbox) = chat_outbox::daemon_outbox_for(&bot) else {
        return Err(RequestFailure::new(
            "SUPERVISOR_UNAVAILABLE",
            "this machine has no data directory for supervisor chat",
        ));
    };
    let events = |event: ChatEvent| super::chat_events::publish(state, &event);
    let route = ChatRoute::daemon(outbox, super::lease_machine_id().await, &events);
    dispatch(&route, op, caller).await
}

fn device_harness_write(op: &ChatOp, caller: &ChatCaller) -> bool {
    matches!(caller, ChatCaller::Device(_))
        && matches!(
            op,
            ChatOp::UpsertHarness { .. } | ChatOp::DeleteHarness { .. }
        )
}

/// The holder could not take the op now: unreachable, not paired, not the holder any more, or
/// its inventory could not be read. Any other refusal is the holder's answer.
fn unreachable(failure: &RequestFailure) -> bool {
    matches!(
        failure.code.as_str(),
        "SUPERVISOR_UNAVAILABLE" | "INVENTORY_INCOMPLETE" | ops::SUPERVISOR_STANDBY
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
pub(crate) async fn dispatch(
    route: &ChatRoute<'_>,
    op: ChatOp,
    caller: ChatCaller,
) -> Result<Value, RequestFailure> {
    if op.is_outbox() {
        return chat_outbox::serve(route, op).await;
    }
    if op.is_memory() {
        return route.memory.run(op).await;
    }
    if device_harness_write(&op, &caller) {
        return Err(RequestFailure::new(
            "FORBIDDEN",
            "a paired device cannot register or remove a harness",
        ));
    }
    let Some(holder) = route.holder.holder() else {
        return route.chat.run(op, caller).await;
    };
    let ChatOp::SendTurn {
        thread_id,
        mut input,
    } = op
    else {
        return route
            .holder
            .send(HolderCall::Chat(op))
            .await
            .map_err(named_upgrade);
    };
    if input.request_id.is_none() {
        input.request_id = Some(uuid::Uuid::new_v4().to_string());
    }
    let waiting = chat_outbox::waits_for(route, &thread_id).await?;
    let op = ChatOp::SendTurn { thread_id, input };
    if holder.machine_id.is_none() {
        return chat_outbox::queue(route, op, None, "no supervisor holder is known").await;
    }
    if waiting {
        return chat_outbox::queue(
            route,
            op,
            holder.machine_id,
            "earlier sends to this thread are still queued",
        )
        .await;
    }
    match route.holder.send(HolderCall::Chat(op.clone())).await {
        Err(failure) if unreachable(&failure) => {
            tracing::info!(code = %failure.code, "supervisor chat send queued: the holder could not take it");
            chat_outbox::queue(route, op, holder.machine_id, &failure.message).await
        }
        answer => answer.map_err(named_upgrade),
    }
}

/// [`ChatBackend`] on this daemon's running hub generation.
pub(crate) struct GenerationChatBackend;

#[async_trait]
impl ChatBackend for GenerationChatBackend {
    async fn run(&self, op: ChatOp, caller: ChatCaller) -> Result<Value, RequestFailure> {
        // A standby serves no hub: refused before anything opens or reads its database.
        if let Some(refusal) = super::standby_refusal() {
            return Err(refusal);
        }
        let (pool, memory) = generation_stores().await?;
        // Checked after the stores are taken: a switch drops the old ones before renaming the bot.
        if !chat_outbox::bound_bot_is_hosted() {
            return Err(RequestFailure::new(
                super::SUPERVISOR_NOT_HOSTED,
                "the hosted bot changed during this delivery",
            ));
        }
        if let ChatOp::CancelTurn {
            thread_id,
            request_id,
        } = op
        {
            let result = ferryx_hub::supervisor_chat::cancel::cancel_turn(&thread_id, &request_id);
            let transitioned = result.cancelled;
            let value = serde_json::to_value(result).map_err(|error| {
                RequestFailure::new(
                    "INTERNAL_ERROR",
                    format!("failed to encode cancelTurn result: {error}"),
                )
            })?;
            if transitioned {
                super::mark_changed(&value);
            }
            return Ok(value);
        }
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

#[cfg(test)]
thread_local! {
    static TEST_STORES: std::cell::RefCell<Option<(ferryx_hub::goals::SqlitePool, MemoryStore)>> =
        const { std::cell::RefCell::new(None) };
}

/// Makes [`GenerationChatBackend`] on this test thread use `stores` as the running generation's.
#[cfg(test)]
pub(crate) fn use_test_stores(stores: Option<(ferryx_hub::goals::SqlitePool, MemoryStore)>) {
    TEST_STORES.with(|slot| *slot.borrow_mut() = stores);
}

/// The open hub's pool and the memory store its generation serves.
async fn generation_stores() -> Result<(ferryx_hub::goals::SqlitePool, MemoryStore), RequestFailure>
{
    #[cfg(test)]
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

#[cfg(test)]
#[path = "chat_dispatch_tests.rs"]
mod tests;
