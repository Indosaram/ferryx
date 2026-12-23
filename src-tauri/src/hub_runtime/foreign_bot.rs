//! The client side of D18: a bot this machine does not host is reached on the machine that
//! holds its lease, over the existing typed supervisor peer operations. The bot CLI sends one
//! operation ([`call_foreign_bot`]); the desktop panel and chat send the request they would send
//! for their own bot, answered as on a standby ([`forward_over`]).
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};

use ferryx_hub::supervisor::request::RequestFailure;
use ferryx_hub::supervisor_home::SupervisorId;
use serde_json::Value;

use super::holder_forward::{foreign_response, HolderRoute};
use super::holder_link::{AccountGrants, AccountService, Holder, HolderLink, PairedHosts};
use crate::daemon::protocol::{DaemonRequest, DaemonResponse};
use crate::daemon::supervisor_lease_client::{
    HolderLookup, LeaseTransport, SUPERVISOR_HOLDER_UNREACHABLE,
};
use crate::paired_host::client::Operation;
use crate::remote::state::RemoteGatewayState;

/// Pairing state and the last read of each bot reached elsewhere, apart from the link a standby
/// keeps to its own holder. One per bot, so a view whose holder went away never falls back to
/// another bot's last read.
pub(crate) fn foreign_link(bot: &SupervisorId) -> Arc<HolderLink> {
    static LINKS: LazyLock<Mutex<HashMap<SupervisorId, Arc<HolderLink>>>> =
        LazyLock::new(Mutex::default);
    let mut links = LINKS.lock().unwrap_or_else(|e| e.into_inner());
    Arc::clone(
        links
            .entry(bot.clone())
            .or_insert_with(|| Arc::new(HolderLink::new())),
    )
}

/// The machine holding `bot`'s lease, from the cached relay lookup.
async fn resolve_holder(
    lookup: &HolderLookup,
    transport: &dyn LeaseTransport,
    bot: &SupervisorId,
) -> Result<Holder, RequestFailure> {
    let holder = lookup
        .holder(transport, bot)
        .await
        .map_err(|error| RequestFailure::new(&error.code, error.message))?
        .ok_or_else(|| {
            RequestFailure::new(
                SUPERVISOR_HOLDER_UNREACHABLE,
                format!("no machine holds supervisor bot '{bot}'"),
            )
        })?;
    Ok(Holder {
        machine_id: Some(holder.machine_id),
        label: holder.label,
    })
}

/// [`call_over`] with this daemon's holder cache, pairing state and account.
pub(crate) async fn call_foreign_bot(
    transport: &dyn LeaseTransport,
    hosts: &dyn PairedHosts,
    bot: &SupervisorId,
    operation: Operation,
) -> Result<Value, RequestFailure> {
    // Boxed: callers sit on the daemon's request-dispatch stack.
    Box::pin(call_over(
        &super::HOLDER_LOOKUP,
        &foreign_link(bot),
        transport,
        hosts,
        &AccountService,
        bot,
        operation,
    ))
    .await
}

/// Sends `operation` to `holder` only, for a caller that keeps a state for each machine: an answer is
/// always that machine's. A holder that refuses because it no longer hosts or holds the bot is
/// forgotten, so the next lookup asks the relay.
pub(crate) async fn call_holder(
    hosts: &dyn PairedHosts,
    bot: &SupervisorId,
    holder: &Holder,
    operation: Operation,
) -> Result<Value, RequestFailure> {
    // Boxed: callers sit on the daemon's request-dispatch stack.
    Box::pin(call_known_holder(
        &super::HOLDER_LOOKUP,
        &foreign_link(bot),
        hosts,
        &AccountService,
        bot,
        holder,
        operation,
    ))
    .await
}

pub(crate) async fn call_known_holder(
    lookup: &HolderLookup,
    link: &HolderLink,
    hosts: &dyn PairedHosts,
    account: &dyn AccountGrants,
    bot: &SupervisorId,
    holder: &Holder,
    operation: Operation,
) -> Result<Value, RequestFailure> {
    let answer = link.forward(holder, hosts, account, operation).await;
    if let Err(failure) = &answer {
        lookup.note_refusal(bot, &failure.code);
    }
    answer
}

/// Sends `operation`, which already names `bot`, to the machine holding its lease. A holder that
/// refuses because it no longer hosts or holds the bot is forgotten, looked up again and asked
/// once more. The operation is sent unchanged, so a mutation keeps its request id.
pub(crate) async fn call_over(
    lookup: &HolderLookup,
    link: &HolderLink,
    transport: &dyn LeaseTransport,
    hosts: &dyn PairedHosts,
    account: &dyn AccountGrants,
    bot: &SupervisorId,
    operation: Operation,
) -> Result<Value, RequestFailure> {
    let first = resolve_holder(lookup, transport, bot).await?;
    match link
        .forward(&first, hosts, account, operation.clone())
        .await
    {
        Err(failure) if lookup.note_refusal(bot, &failure.code) => {
            let next = resolve_holder(lookup, transport, bot).await?;
            call_known_holder(lookup, link, hosts, account, bot, &next, operation).await
        }
        answer => answer,
    }
}

/// Answers the desktop `request` for `bot` from the machine holding it, under `bot`'s admission.
/// A holder that no longer runs it is looked up again and asked once more, as in [`call_over`].
/// `None`: the holder does not answer such a request for another machine.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn forward_over(
    lookup: &HolderLookup,
    link: &HolderLink,
    transport: &dyn LeaseTransport,
    hosts: &dyn PairedHosts,
    account: &dyn AccountGrants,
    state: &Arc<RemoteGatewayState>,
    bot: &SupervisorId,
    request: &DaemonRequest,
) -> Result<Option<DaemonResponse>, RequestFailure> {
    let mut asked_again = false;
    loop {
        let holder = resolve_holder(lookup, transport, bot).await?;
        let route = HolderRoute {
            link,
            holder: &holder,
            hosts,
            account,
        };
        let (answer, refusal) = super::with_admitted(
            Some(bot.clone()),
            foreign_response(&route, state, request),
        )
        .await;
        if let Some(refusal) = refusal {
            return Err(refusal);
        }
        let refused = match &answer {
            Some(DaemonResponse::Error { code, .. }) => code.as_deref(),
            Some(DaemonResponse::SupervisorSnapshotOk { snapshot }) => {
                snapshot["hub"]["holderView"]["error"]["code"].as_str()
            }
            _ => None,
        };
        if !refused.is_some_and(|code| lookup.note_refusal(bot, code)) || asked_again {
            return Ok(answer);
        }
        asked_again = true;
    }
}

#[cfg(test)]
#[path = "foreign_bot_tests.rs"]
mod tests;
