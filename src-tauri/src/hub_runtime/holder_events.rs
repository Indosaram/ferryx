//! A standby desktop's live view of the holder's supervisor: the holder's `/api/v1/events`
//! machine socket, opened over the paired channel's end-to-end transport only
//! ([`MachineClient::open_supervisor_events`]), relayed to this daemon's desktop stream. Every
//! `panel.*` frame goes out as `supervisor_panel_event` and every `supervisorChanged` frame as
//! `supervisor_changed`, both in this machine's session refs ([`HolderNames::localize`]). A
//! frame about one of this machine's own panes (translated to `local:*`) is dropped: those come
//! from the local panel relay only. Each connect emits `panel.resync`, so the desktop re-reads
//! what it may have missed while the socket was down.
//!
//! The socket follows the lease role: a new holder reconnects at once, holding the lease (or no
//! lease) closes it and relays nothing. A socket that fails or closes (the relay ends every
//! socket after an hour) is reopened after 1 s, doubling to 30 s, reset by a successful open.
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ferryx_hub::supervisor::request::RequestFailure;
use futures_util::stream::BoxStream;
use futures_util::StreamExt;
use serde_json::{json, Value};
use tokio::sync::watch;

use super::holder_forward::{read_holder_snapshot, HolderRoute};
use super::holder_link::{self, Holder};
use super::holder_refs::HolderNames;
use crate::paired_host::client::{MachineClient, PairedEventsStream};
use crate::paired_host::service::PairedHostService;
use crate::remote::server::agent_control_service::{SUPERVISOR_CHANGED_EVENT, SUPERVISOR_CHANGED_MACHINE_EVENT};

/// The first reconnect delay, and the delay after a socket that opened and later closed.
pub(crate) const BACKOFF_FIRST: Duration = Duration::from_secs(1);
/// The longest reconnect delay.
pub(crate) const BACKOFF_MAX: Duration = Duration::from_secs(30);

/// The desktop event the UI's `onSupervisorPanelEvent` listens for.
pub(crate) const SUPERVISOR_PANEL_EVENT: &str = "supervisor_panel_event";

/// One open holder events socket: its text frames until it closes, and the names its refs are
/// put in.
pub(crate) struct HolderEvents {
    pub names: HolderNames,
    pub frames: BoxStream<'static, String>,
}

/// Opens the holder's events socket: the paired channel in production, a fake in tests.
#[async_trait]
pub(crate) trait HolderEventSource: Send + Sync {
    async fn open(&self, holder: &Holder) -> Result<HolderEvents, RequestFailure>;
}

/// Where relayed frames go: the desktop event name and its payload.
pub(crate) type DesktopSink = dyn Fn(&'static str, Value) + Send + Sync;

/// Relays the holder's panel events to the desktop for as long as the daemon runs, opening the
/// holder's socket through `service`.
pub(crate) async fn relay_holder_events(service: PairedHostService, desktop: Arc<DesktopSink>) {
    let (holders_tx, holders) = watch::channel(None);
    let source = PairedEvents(service);
    tokio::join!(follow_lease_holder(holders_tx), relay(holders, &source, &*desktop));
}

/// The holder this standby follows, from the lease client's role (the role [`super::standby_holder`]
/// reads): `None` while this machine holds the lease or no lease client runs. A rebound client
/// (a replaced relay) is followed from its install on.
async fn follow_lease_holder(holders: watch::Sender<Option<Holder>>) {
    let mut own_machine_id: Option<String> = None;
    loop {
        // Armed before the handle is read, so a client installed from here on wakes the loop.
        let installed = super::lease::LEASE_INSTALLED.notified();
        tokio::pin!(installed);
        installed.as_mut().enable();
        let mut roles = super::lease_handle().map(|handle| handle.subscribe());
        loop {
            let holder = match roles.as_mut() {
                Some(roles) => {
                    if own_machine_id.is_none() {
                        own_machine_id = Some(super::lease_machine_id().await);
                    }
                    let role = roles.borrow_and_update().clone();
                    super::lease::holder_of_role(&role, own_machine_id.as_deref().unwrap_or_default())
                }
                None => None,
            };
            holders.send_if_modified(|known| {
                let moved = *known != holder;
                *known = holder;
                moved
            });
            let role_changed = async {
                match roles.as_mut() {
                    Some(roles) => roles.changed().await.is_ok(),
                    None => false,
                }
            };
            let changed = tokio::select! { biased;
                () = installed.as_mut() => None,
                alive = role_changed => Some(alive),
            };
            match changed {
                Some(true) => {}
                // No client, or it ended: parked until a client (a rebind) is installed.
                Some(false) => {
                    installed.as_mut().await;
                    break;
                }
                None => break,
            }
        }
    }
}

/// Follows `holders` and relays the socket `source` opens for each to `desktop`, until the
/// holder sender is gone.
pub(crate) async fn relay(mut holders: watch::Receiver<Option<Holder>>, source: &dyn HolderEventSource, desktop: &DesktopSink) {
    let mut backoff = BACKOFF_FIRST;
    loop {
        let current = holders.borrow_and_update().clone();
        let Some(holder) = current else {
            backoff = BACKOFF_FIRST;
            if holders.changed().await.is_err() {
                return;
            }
            continue;
        };
        let opened = tokio::select! { biased;
            changed = holders.changed() => {
                if changed.is_err() {
                    return;
                }
                backoff = BACKOFF_FIRST;
                continue;
            }
            opened = source.open(&holder) => opened,
        };
        match opened {
            Ok(events) => {
                backoff = BACKOFF_FIRST;
                desktop(SUPERVISOR_PANEL_EVENT, json!({ "type": "panel.resync", "reason": "holderConnected" }));
                // A holder change drops the socket (and its frames) before anything else is relayed.
                tokio::select! { biased;
                    changed = holders.changed() => {
                        if changed.is_err() {
                            return;
                        }
                        continue;
                    }
                    () = pump(events, desktop) => tracing::debug!("holder events socket closed"),
                }
            }
            Err(failure) => tracing::debug!(code = %failure.code, "holder events socket not opened"),
        }
        tokio::select! { biased;
            changed = holders.changed() => {
                if changed.is_err() {
                    return;
                }
                backoff = BACKOFF_FIRST;
            }
            () = tokio::time::sleep(backoff) => backoff = (backoff * 2).min(BACKOFF_MAX),
        }
    }
}

async fn pump(events: HolderEvents, desktop: &DesktopSink) {
    let HolderEvents { names, mut frames } = events;
    while let Some(frame) = frames.next().await {
        if let Some((event, payload)) = relayed(&names, &frame) {
            desktop(event, payload);
        }
    }
}

/// The desktop event one holder frame becomes, in this machine's names; `None` for a frame the
/// desktop does not take from the holder (no panel or supervisor change, or one of this
/// machine's own panes).
pub(crate) fn relayed(names: &HolderNames, frame: &str) -> Option<(&'static str, Value)> {
    let mut value: Value = serde_json::from_str(frame).ok()?;
    let kind = value.get("type").and_then(Value::as_str)?.to_owned();
    if kind == SUPERVISOR_CHANGED_MACHINE_EVENT {
        let mut payload = value.get_mut("payload").map(Value::take).unwrap_or(Value::Null);
        names.localize(&mut payload);
        return Some((SUPERVISOR_CHANGED_EVENT, payload));
    }
    if !kind.starts_with("panel.") {
        return None;
    }
    names.localize(&mut value);
    let own_pane = value
        .get("sessionRef")
        .and_then(Value::as_str)
        .and_then(|raw| ferryx_hub::supervisor::panel_contract::SessionRef::parse(raw).ok())
        .is_some_and(|parsed| parsed.host_id() == ferryx_hub::agent_control::LOCAL_HOST_ID);
    (!own_pane).then_some((SUPERVISOR_PANEL_EVENT, value))
}

/// The holder's events socket over this daemon's paired-host service. The names come from a
/// snapshot read of the holder at each open, so a reconnect also picks up a changed inventory.
struct PairedEvents(PairedHostService);

#[async_trait]
impl HolderEventSource for PairedEvents {
    async fn open(&self, holder: &Holder) -> Result<HolderEvents, RequestFailure> {
        let hosts = holder_link::ServicePairedHosts(self.0.clone());
        let route =
            HolderRoute { link: &holder_link::LINK, holder, hosts: &hosts, account: &holder_link::AccountService };
        let names = read_holder_snapshot(&route).await?.names;
        let host = holder_link::LINK
            .holder_host(holder, &hosts, &holder_link::AccountService)
            .await
            .ok_or_else(|| ferryx_hub::holder::standby_failure(holder.machine_id.as_deref(), holder.label.as_deref()))?;
        let PairedEventsStream { socket, lease } = MachineClient::new()
            .open_supervisor_events(&self.0, host.host_id, host.generation)
            .await
            .map_err(|error| holder_link::failure_of(error, holder, false))?;
        let frames = socket
            .take_while(|message| std::future::ready(message.is_ok()))
            .filter_map(move |message| {
                // The lease rides with the stream, keeping it bound to the generation that opened it.
                let _bound = &lease;
                std::future::ready(match message {
                    Ok(tokio_tungstenite::tungstenite::Message::Text(text)) => Some(text.as_str().to_owned()),
                    _ => None,
                })
            })
            .boxed();
        Ok(HolderEvents { names, frames })
    }
}

#[cfg(test)]
#[path = "holder_events_tests.rs"]
mod tests;
