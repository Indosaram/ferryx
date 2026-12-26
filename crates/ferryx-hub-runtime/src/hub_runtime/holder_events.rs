//! A standby desktop's live view of the holder's supervisor: the holder's `/api/v1/events`
//! machine socket, opened over the paired channel's end-to-end transport only
//! ([`MachineClient::open_supervisor_events`]), relayed to this daemon's desktop stream. Every
//! `panel.*` frame goes out as `supervisor_panel_event` and every `supervisorChanged` frame as
//! `supervisor_changed`, both in this machine's session refs ([`HolderNames::localize`]), and
//! every `supervisorChat` frame as `supervisor_chat_event` (its payload as it came). A
//! frame about one of this machine's own panes (translated to `local:*`) is dropped: those come
//! from the local panel relay only. Each connect emits `panel.resync` (`holderConnected`), so the
//! desktop re-reads what it may have missed while the socket was down; the first failed open after
//! a connect (or of a newly followed holder) emits `panel.resync` (`holderUnreachable`) once, so an
//! idle desktop re-reads the hub and learns the holder is gone without polling.
//!
//! The holder's owner stop is followed the same way: on each connect and each `supervisorChanged`
//! that carries [`OWNER_STOP_CHANGED`], this standby reads the holder's last stop or resume and
//! takes it, so its scheduled jobs end or start again without waiting for the next checkpoint. When
//! the owner's last one is known here instead (it was said here while this machine held the bot out
//! of reach of the others), the holder is handed it as an [`OWNER_DECISION`] observation. A holder
//! on a release older than all this can do neither, so while a stop said here holds this machine's
//! jobs the lease status tells the owner which computer to update.
//!
//! The socket follows the lease role: a new holder reconnects at once, holding the lease (or no
//! lease) closes it and relays nothing. A socket that fails or closes (the relay ends every
//! socket after an hour) is reopened after 1 s, doubling to 30 s, reset by a successful open.
//! The holder sends nothing on a quiet socket, so this side pings it every
//! [`HOLDER_EVENTS_PING`]; a socket that answers nothing for [`HOLDER_EVENTS_IDLE`] is dead
//! (a NAT or proxy dropped it) and is reopened the same way.
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ferryx_hub::supervisor::owner_commands::{stop_changes, take_holder_stop};
use ferryx_hub::supervisor::owner_decision::{holder_took, HolderClock, OwnerDecision};
use ferryx_hub::supervisor::request::RequestFailure;
use futures_util::stream::BoxStream;
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::watch;

use super::holder_forward::{read_holder_snapshot, HolderRoute};
use super::holder_link::{self, Holder};
use super::holder_refs::HolderNames;
use crate::paired_host::client::{MachineClient, PairedEventsStream};
use crate::paired_host::service::PairedHostService;
use crate::remote::server::agent_control_service::{
    SUPERVISOR_CHANGED_EVENT, SUPERVISOR_CHANGED_MACHINE_EVENT,
};

/// The first reconnect delay, and the delay after a socket that opened and later closed.
pub const BACKOFF_FIRST: Duration = Duration::from_secs(1);
/// The longest reconnect delay.
pub const BACKOFF_MAX: Duration = Duration::from_secs(30);

/// How often a quiet holder socket is pinged: inside the ~100 s idle limit of common proxies.
pub const HOLDER_EVENTS_PING: Duration = Duration::from_secs(30);
/// How long a holder socket may answer nothing (no frame, no pong) before it is reopened:
/// three missed pings.
pub const HOLDER_EVENTS_IDLE: Duration = Duration::from_secs(90);

/// Key of a `supervisorChanged` payload: the owner stopped or resumed everything on the holder.
pub(crate) const OWNER_STOP_CHANGED: &str = "ownerStop";

/// Kind of the observation that hands the holder a stop or resume newer than its own; its other
/// fields are those of the [`OwnerDecision`].
pub(crate) const OWNER_DECISION: &str = "ownerDecision";

/// The desktop event the UI's `onSupervisorPanelEvent` listens for.
pub const SUPERVISOR_PANEL_EVENT: &str = "supervisor_panel_event";

/// One open holder events socket until it closes: `Some` for each text frame, `None` for any
/// other sign of life (a pong), and the names its refs are put in.
pub struct HolderEvents {
    pub names: HolderNames,
    pub frames: BoxStream<'static, Option<String>>,
}

/// Opens the holder's events socket: the paired channel in production, a fake in tests.
#[async_trait]
pub trait HolderEventSource: Send + Sync {
    async fn open(&self, holder: &Holder) -> Result<HolderEvents, RequestFailure>;
}

/// Where relayed frames go: the desktop event name and its payload.
pub type DesktopSink = dyn Fn(&'static str, Value) + Send + Sync;

/// Relays the holder's panel events to the desktop and follows its owner stop for as long as the
/// daemon runs, opening the holder's socket through `service`.
pub(crate) async fn relay_holder_events(service: PairedHostService, desktop: Arc<DesktopSink>) {
    let (holders_tx, holders) = watch::channel(None);
    let source = PairedEvents(service.clone());
    let told = Arc::new(tokio::sync::Notify::new());
    let stop_told = Arc::clone(&told);
    let app = Arc::clone(&desktop);
    let sink = move |event: &'static str, payload: Value| {
        if tells_of_owner_stop(event, &payload) {
            stop_told.notify_one();
        }
        desktop(event, payload);
    };
    tokio::join!(
        follow_lease_holder(holders_tx),
        relay(holders, &source, &sink),
        follow_owner_stop(&service, &told, app.as_ref())
    );
}

/// Whether the holder's owner stop may differ from the one this standby knows: the holder says it
/// changed, or the socket was down until now.
pub(crate) fn tells_of_owner_stop(event: &str, payload: &Value) -> bool {
    match event {
        SUPERVISOR_CHANGED_EVENT => payload.get(OWNER_STOP_CHANGED).is_some(),
        SUPERVISOR_PANEL_EVENT => {
            payload["type"] == "panel.resync" && payload["reason"] == "holderConnected"
        }
        _ => false,
    }
}

/// Agrees with the holder on the owner's stop each time `told` fires and each time the stop changes
/// here. An exchange that failed is tried again. The app reads the lease status again when the
/// holder turned out to be, or no longer is, one that cannot agree.
async fn follow_owner_stop(
    service: &PairedHostService,
    told: &tokio::sync::Notify,
    app: &DesktopSink,
) {
    let mut changes = stop_changes();
    loop {
        tokio::select! {
            () = told.notified() => {}
            _ = changes.changed() => {}
        }
        while let Some(holder) = super::current_holder() {
            let hosts = holder_link::ServicePairedHosts(service.clone());
            let route = HolderRoute {
                link: &holder_link::LINK,
                holder: &holder,
                hosts: &hosts,
                account: &holder_link::AccountService,
            };
            let leads = || super::current_holder().as_ref() == Some(&holder);
            let older = super::slot_get(&super::OLDER_HOLDER);
            let agreed = match super::slot_get(&super::CRON_POOL) {
                Some(pool) => agree_on_owner_stop(&pool, &route, leads).await,
                None => Err("no scheduler runs here".to_owned()),
            };
            if super::slot_get(&super::OLDER_HOLDER) != older {
                app(
                    SUPERVISOR_PANEL_EVENT,
                    json!({ "type": "panel.resync", "reason": OWNER_STOP_CHANGED }),
                );
            }
            match agreed {
                Ok(()) => break,
                Err(error) => tracing::debug!(%error, "the owner's stop was not agreed on"),
            }
            tokio::select! {
                () = told.notified() => {}
                () = tokio::time::sleep(BACKOFF_MAX) => {}
            }
        }
    }
}

/// Takes the last stop or resume of the holder `route` leads to, or hands it the one kept in `pool`
/// when that is newer. The clock the holder sends beside its answer converts one said here to its
/// time; without a clock the recorded times decide. A holder older than the `ownerStop`
/// snapshot field still brings its stop with its checkpoints, and is remembered as
/// [`super::OLDER_HOLDER`]; one whose hub is not open has to be asked again. `leads`: whether that
/// machine is the holder still.
pub(super) async fn agree_on_owner_stop(
    pool: &ferryx_hub::goals::SqlitePool,
    route: &HolderRoute<'_>,
    leads: impl Fn() -> bool,
) -> Result<(), String> {
    let sent_ms = super::panel::unix_ms();
    let seen = read_holder_snapshot(route)
        .await
        .map_err(|failure| failure.code)?;
    let received_ms = super::panel::unix_ms();
    let Some(stop) = seen.snapshot.get("ownerStop") else {
        // A holder whose hub is not open leaves the field out too.
        let older = seen.snapshot["hub"]["available"] == true;
        super::slot_set(&super::OLDER_HOLDER, older.then(|| route.holder.clone()));
        return if older {
            Ok(())
        } else {
            Err("the holder's hub is not open".to_owned())
        };
    };
    super::slot_set(&super::OLDER_HOLDER, None);
    let holders = OwnerDecision::deserialize(stop)
        .map_err(|error| format!("the holder did not read its stop: {error}"))?;
    let clock = match seen.snapshot.get("ownerStopClock") {
        Some(clock) => Some(
            HolderClock::deserialize(clock)
                .map_err(|error| format!("the holder's clock was not read: {error}"))?
                .measured(sent_ms, received_ms),
        ),
        None => None,
    };
    // The lease may have moved during the read.
    if !leads() {
        return Ok(());
    }
    let newer = take_holder_stop(pool, holders, clock)
        .await
        .map_err(|error| error.to_string())?;
    let Some(newer) = newer else {
        return Ok(());
    };
    let mut observation = json!(newer);
    observation["kind"] = json!(OWNER_DECISION);
    let answer = route
        .link
        .forward(
            route.holder,
            route.hosts,
            route.account,
            super::lease::holder_observe(observation),
        )
        .await
        .map_err(|failure| failure.code)?;
    if answer["ok"] != true {
        return Err("the holder did not take the owner's stop".to_owned());
    }
    holder_took(pool, &newer)
        .await
        .map_err(|error| error.to_string())
}

/// The holder this standby follows, from the lease client's role (the role [`super::standby_holder`]
/// reads): `None` while this machine holds the lease or no lease client runs. A rebound client
/// (a replaced relay) is followed from its install on.
async fn follow_lease_holder(holders: watch::Sender<Option<Holder>>) {
    let installed = &super::lease::LEASE_INSTALLED;
    loop {
        let first = installed.notified();
        tokio::pin!(first);
        first.as_mut().enable();
        if super::lease_handle().is_some() {
            break;
        }
        first.await;
    }
    let own_machine_id = super::lease_machine_id().await;
    let clients = LeaseClients {
        current: || super::lease_handle().map(|handle| handle.subscribe()),
        installed,
    };
    follow_roles(&holders, &own_machine_id, &clients).await;
}

/// The lease client to follow now, and the signal that a new one was installed.
pub struct LeaseClients<'a, F> {
    pub current: F,
    pub installed: &'a tokio::sync::Notify,
}

/// Publishes the holder each lease client's role names. A client whose role sender ended
/// leaves no holder (nothing is relayed for a role nobody reports) until the next is installed.
pub async fn follow_roles<F>(
    holders: &watch::Sender<Option<Holder>>,
    own_machine_id: &str,
    clients: &LeaseClients<'_, F>,
) where
    F: Fn() -> Option<watch::Receiver<crate::daemon::supervisor_lease_role::Role>>,
{
    let publish = |holder: Option<Holder>| {
        holders.send_if_modified(|known| {
            let moved = *known != holder;
            *known = holder;
            moved
        });
    };
    loop {
        // Armed before the client is read, so a client installed from here on wakes the loop.
        let installed = clients.installed.notified();
        tokio::pin!(installed);
        installed.as_mut().enable();
        let mut roles = (clients.current)();
        loop {
            let holder = roles.as_mut().and_then(|roles| {
                let role = roles.borrow_and_update().clone();
                super::lease::holder_of_role(&role, own_machine_id)
            });
            publish(holder);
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
                Some(false) => {
                    publish(None);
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
pub async fn relay(
    mut holders: watch::Receiver<Option<Holder>>,
    source: &dyn HolderEventSource,
    desktop: &DesktopSink,
) {
    let mut backoff = BACKOFF_FIRST;
    // Whether the desktop was already told this holder cannot be reached: said once per outage.
    let mut told_unreachable = false;
    loop {
        let current = holders.borrow_and_update().clone();
        let Some(holder) = current else {
            backoff = BACKOFF_FIRST;
            told_unreachable = false;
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
                told_unreachable = false;
                continue;
            }
            opened = source.open(&holder) => opened,
        };
        match opened {
            Ok(events) => {
                backoff = BACKOFF_FIRST;
                told_unreachable = false;
                desktop(
                    SUPERVISOR_PANEL_EVENT,
                    json!({ "type": "panel.resync", "reason": "holderConnected" }),
                );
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
            Err(failure) => {
                tracing::debug!(code = %failure.code, "holder events socket not opened");
                if !told_unreachable {
                    told_unreachable = true;
                    desktop(
                        SUPERVISOR_PANEL_EVENT,
                        json!({ "type": "panel.resync", "reason": "holderUnreachable" }),
                    );
                }
            }
        }
        tokio::select! { biased;
            changed = holders.changed() => {
                if changed.is_err() {
                    return;
                }
                backoff = BACKOFF_FIRST;
                told_unreachable = false;
            }
            () = tokio::time::sleep(backoff) => backoff = (backoff * 2).min(BACKOFF_MAX),
        }
    }
}

/// Relays one socket's frames until it closes or answers nothing for [`HOLDER_EVENTS_IDLE`].
async fn pump(events: HolderEvents, desktop: &DesktopSink) {
    let HolderEvents { names, mut frames } = events;
    loop {
        match tokio::time::timeout(HOLDER_EVENTS_IDLE, frames.next()).await {
            Ok(Some(Some(frame))) => {
                if let Some((event, payload)) = relayed(&names, &frame) {
                    desktop(event, payload);
                }
            }
            Ok(Some(None)) => {}
            Ok(None) => return,
            Err(_) => {
                tracing::debug!("holder events socket silent; reopening");
                return;
            }
        }
    }
}

/// The desktop event one holder frame becomes, in this machine's names; `None` for a frame the
/// desktop does not take from the holder: no panel or supervisor change, or a session entry
/// (`panel.session`, `panel.sessionRemoved`) of one of this machine's own panes, which the local
/// panel relay sends. Decisions and resyncs about this machine's panes are the holder's and pass.
pub fn relayed(names: &HolderNames, frame: &str) -> Option<(&'static str, Value)> {
    let mut value: Value = serde_json::from_str(frame).ok()?;
    let kind = value.get("type").and_then(Value::as_str)?.to_owned();
    if kind == SUPERVISOR_CHANGED_MACHINE_EVENT {
        let mut payload = value
            .get_mut("payload")
            .map(Value::take)
            .unwrap_or(Value::Null);
        names.localize(&mut payload);
        return Some((SUPERVISOR_CHANGED_EVENT, payload));
    }
    // The holder's supervisor chat changes reach this desktop as its own chat events. Chat
    // payloads name threads and machines, never session refs, so nothing is localized.
    if kind == ferryx_hub::supervisor_chat::ops::SUPERVISOR_CHAT_FRAME {
        let payload = value
            .get_mut("payload")
            .map(Value::take)
            .unwrap_or(Value::Null);
        return Some((
            ferryx_hub::supervisor_chat::ops::SUPERVISOR_CHAT_EVENT,
            payload,
        ));
    }
    if !kind.starts_with("panel.") {
        return None;
    }
    names.localize(&mut value);
    let session_entry = matches!(kind.as_str(), "panel.session" | "panel.sessionRemoved");
    let own_pane = session_entry
        && value
            .get("sessionRef")
            .and_then(Value::as_str)
            .and_then(|raw| ferryx_hub::supervisor::panel_contract::SessionRef::parse(raw).ok())
            .is_some_and(|parsed| is_own_host(parsed.host_id()));
    (!own_pane).then_some((SUPERVISOR_PANEL_EVENT, value))
}

/// Whether a localized host is this machine: the host id its local panel relay names its own
/// panes by ([`crate::remote::reference_chat::files::reference_host_id`]), or `local`, the name
/// [`HolderNames::localize`] gives it.
fn is_own_host(host: &str) -> bool {
    host == ferryx_hub::agent_control::LOCAL_HOST_ID
        || host == crate::remote::reference_chat::files::reference_host_id()
}

/// The holder's events socket over this daemon's paired-host service. The names come from a
/// snapshot read of the holder at each open, so a reconnect also picks up a changed inventory.
struct PairedEvents(PairedHostService);

#[async_trait]
impl HolderEventSource for PairedEvents {
    async fn open(&self, holder: &Holder) -> Result<HolderEvents, RequestFailure> {
        let hosts = holder_link::ServicePairedHosts(self.0.clone());
        let route = HolderRoute {
            link: &holder_link::LINK,
            holder,
            hosts: &hosts,
            account: &holder_link::AccountService,
        };
        let names = read_holder_snapshot(&route).await?.names;
        let host = holder_link::LINK
            .holder_host(holder, &hosts, &holder_link::AccountService)
            .await
            .ok_or_else(|| {
                ferryx_hub::holder::standby_failure(
                    holder.machine_id.as_deref(),
                    holder.label.as_deref(),
                )
            })?;
        let PairedEventsStream { socket, lease } = MachineClient::new()
            .open_supervisor_events(&self.0, host.host_id, host.generation)
            .await
            .map_err(|error| holder_link::failure_of(error, holder, false))?;
        let (sink, stream) = socket.split();
        let ping = tokio::time::interval_at(
            tokio::time::Instant::now() + HOLDER_EVENTS_PING,
            HOLDER_EVENTS_PING,
        );
        // The lease rides with the stream, keeping it bound to the generation that opened it.
        let frames = futures_util::stream::unfold(
            (sink, stream, ping, lease),
            |(mut sink, mut stream, mut ping, lease)| async move {
                use tokio_tungstenite::tungstenite::Message;
                loop {
                    tokio::select! {
                        _ = ping.tick() => {
                            if sink.send(Message::Ping(Vec::new().into())).await.is_err() {
                                return None;
                            }
                        }
                        message = stream.next() => {
                            let item = match message? {
                                Ok(Message::Text(text)) => Some(text.as_str().to_owned()),
                                Ok(Message::Close(_)) | Err(_) => return None,
                                Ok(_) => None,
                            };
                            return Some((item, (sink, stream, ping, lease)));
                        }
                    }
                }
            },
        )
        .boxed();
        Ok(HolderEvents { names, frames })
    }
}

#[cfg(test)]
#[path = "holder_events_tests.rs"]
mod tests;
