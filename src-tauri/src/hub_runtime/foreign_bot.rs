//! The client side of D18: a bot this machine does not host is reached on the machine that
//! holds its lease, over the existing typed supervisor peer operations. The panel switcher and
//! the bot CLI (plan todos 7 and 8) call [`call_foreign_bot`].
use ferryx_hub::supervisor::request::RequestFailure;
use ferryx_hub::supervisor_home::SupervisorId;
use serde_json::Value;

use super::holder_link::{AccountGrants, AccountService, Holder, HolderLink, PairedHosts};
use crate::daemon::supervisor_lease_client::{
    HolderLookup, LeaseTransport, SUPERVISOR_HOLDER_UNREACHABLE,
};
use crate::paired_host::client::Operation;

/// Pairing state for foreign bots, apart from the link a standby keeps to its own holder.
pub(crate) static FOREIGN_LINK: HolderLink = HolderLink::new();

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
        &FOREIGN_LINK,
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
        &FOREIGN_LINK,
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
    let resolve = || async {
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
        Ok::<_, RequestFailure>(Holder {
            machine_id: Some(holder.machine_id),
            label: holder.label,
        })
    };
    let first = resolve().await?;
    match link
        .forward(&first, hosts, account, operation.clone())
        .await
    {
        Err(failure) if lookup.note_refusal(bot, &failure.code) => {
            let next = resolve().await?;
            call_known_holder(lookup, link, hosts, account, bot, &next, operation).await
        }
        answer => answer,
    }
}

#[cfg(test)]
#[path = "foreign_bot_tests.rs"]
mod tests;
