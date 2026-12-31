//! The paired hosts' agent sessions, watched over each host's own machine event socket.
//!
//! The daemon runs one watcher whenever it has at least one paired host with a machine grant,
//! whatever the hub or the supervisor lease is doing. Per online host it opens
//! `/api/v1/events`, seeds the host's rows with one agent-control `list` at the socket's first
//! inventory boundary, and then follows the socket:
//!
//! - a slim `panel.session` frame (the normal case: peers are not owners on that socket) is
//!   applied to the row in place; the session is read only when it is new to the watcher or its
//!   prompt id changed, one read per session at a time;
//! - an owner `panel.session` frame carries the whole session and replaces the row;
//! - `panel.sessionRemoved` (the host removed the session, a local close included),
//!   `sessionExited`, and a session that drops out between two complete inventory boundaries,
//!   remove the row;
//! - `panel.resync` reads the whole list again;
//! - `workspaceLayoutChanged` is passed on to the desktop. It needs no agent control, so a host that
//!   refuses the `list` keeps its socket and is asked for the list again later.
//!
//! Session refs on the host's socket name the host's own id (`local` unless it set
//! `FERRYX_HOST_ID`); rows are rewritten to the inventory host id and label, and a frame naming
//! any other host is dropped. A host that does not advertise
//! [`PANEL_SESSION_EVENTS_CAPABILITY`](ferryx_daemon_client::remote::machine_protocol::PANEL_SESSION_EVENTS_CAPABILITY) is polled with `list` every
//! [`FALLBACK_POLL_INTERVAL`] instead.
//!
//! The socket is pinged every [`PING_INTERVAL`] and the host answers each ping, so a socket
//! nothing was heard from for [`LIVENESS_LIMIT`] (three missed heartbeats) marks the host's rows
//! `stale` without waiting for the relay to notice the host is gone; the next frame or pong makes
//! them fresh again.
//!
//! An unreachable or offline host keeps its last rows, marked `stale`. A socket the relay cuts
//! after it delivered its boundary (the hourly session limit) reconnects after a short jitter and
//! keeps its rows fresh for [`CUT_GRACE`]; a socket that closes before its boundary was refused
//! capacity and backs off exponentially, and a rate-limited relay is not asked again before its
//! own 429 gate opens. The last rows are written to the daemon data directory, at most once per
//! [`PERSIST_MIN_GAP`], and come back stale after a restart.
use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ferryx_hub_proto::fleet::{merge_sessions, InventoryEntry};
use ferryx_hub_proto::sessions::PairedHost;
use ferryx_hub_proto::supervisor::panel_contract::{
    attention_group, AttentionActivity, AttentionCompletion, AttentionDemand, AttentionRead,
    FleetSession, HealthKind, SessionRef,
};
use futures_util::{Stream, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{broadcast, watch};
use tokio::task::JoinSet;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite;

use super::client::{MachineClient, Operation, OperationRequest, OperationResult};
use super::service::PairedHostService;

/// How often a host without [`PANEL_SESSION_EVENTS_CAPABILITY`](ferryx_daemon_client::remote::machine_protocol::PANEL_SESSION_EVENTS_CAPABILITY) is listed.
pub const FALLBACK_POLL_INTERVAL: Duration = Duration::from_secs(10);
/// How long a polled host is polled before the watcher tries its event socket again.
pub const CAPABILITY_RECHECK: Duration = Duration::from_secs(300);
/// How long rows stay fresh after the watcher lost contact with their host.
pub const CUT_GRACE: Duration = Duration::from_secs(15);
/// Upper bound of the random delay before reconnecting a socket the relay cut.
pub const RECONNECT_JITTER_MAX: Duration = Duration::from_secs(5);
/// First and last base delay of the backoff after a refused or failed connection.
pub const BACKOFF_MIN: Duration = Duration::from_secs(1);
pub const BACKOFF_MAX: Duration = Duration::from_secs(60);
/// Largest share of a failure or 429 wait added at random on top of it, so hosts refused
/// together do not all ask again in the same instant.
pub const BACKOFF_JITTER: f64 = 0.25;
/// Bound on one agent-control `list` or `read` on a paired host.
pub const AGENT_CALL_TIMEOUT: Duration = Duration::from_secs(5);
/// Bound on opening one event socket (capability round trip, relay allocation, upgrade).
pub const ATTACH_TIMEOUT: Duration = Duration::from_secs(45);
/// A socket silent for this long is dropped and reconnected. The relay cuts every session at
/// 3600 s, so a healthy relayed socket never reaches it.
pub const SOCKET_IDLE_LIMIT: Duration = Duration::from_secs(3660);
/// How often an event socket nothing was heard from is pinged. The host answers every ping, so
/// its pongs are the socket's end-to-end heartbeat.
pub const PING_INTERVAL: Duration = Duration::from_secs(5);
/// An event socket nothing (frame or pong) was heard from for this long (three heartbeats
/// missed) marks its host's rows stale; they turn fresh with the next thing heard.
pub const LIVENESS_LIMIT: Duration = Duration::from_secs(15);
/// An event socket nothing (frame or pong) was heard from for this long is dropped.
pub const SILENCE_LIMIT: Duration = Duration::from_secs(45);
/// The frame the socket reader yields when nothing was heard for [`LIVENESS_LIMIT`].
pub const SILENT_FRAME: &str = r#"{"type":"socket.silent"}"#;
/// The frame the socket reader yields when a pong ends a silence; a text frame ends it too.
pub const HEARD_FRAME: &str = r#"{"type":"socket.heard"}"#;
/// How often the paired-host inventory (a local file) is re-read for hosts and their state.
pub const HOST_REFRESH: Duration = Duration::from_secs(5);
/// Least time between two writes of the persisted rows.
pub const PERSIST_MIN_GAP: Duration = Duration::from_secs(5);
/// Frames larger than this are ignored unread.
pub const MAX_FRAME_BYTES: usize = super::client::MACHINE_EVENTS_MAX_FRAME_BYTES;
/// File, in the daemon data directory, holding the last rows of every paired host.
pub const SNAPSHOT_FILE_NAME: &str = "paired-fleet-snapshot.json";
const CHANGE_CAPACITY: usize = 256;
const SNAPSHOT_VERSION: u32 = 1;

/// One paired host the watcher follows: machine grant, paired.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchedHost {
    pub host_id: String,
    pub label: String,
    pub online: bool,
}

/// Why a host's event socket did not open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachError {
    /// The host does not advertise [`PANEL_SESSION_EVENTS_CAPABILITY`](ferryx_daemon_client::remote::machine_protocol::PANEL_SESSION_EVENTS_CAPABILITY): poll it.
    Unsupported,
    /// The relay is rate limited for this long.
    RateLimited { retry_after: Duration },
    /// Any other failure, by its client error code.
    Failed(String),
}

/// The text frames of one event socket; the stream ends when the socket closes.
pub type FrameStream = Pin<Box<dyn Stream<Item = String> + Send>>;

/// An open event socket.
pub struct HostEvents {
    /// The host's own reference host id, the only host besides `local` a frame may name.
    pub own_host_id: Option<String>,
    pub frames: FrameStream,
}

/// What the watcher needs from the paired hosts. The daemon's implementation goes through the
/// paired-host service and [`MachineClient`]; tests supply a fake host.
#[async_trait]
pub trait FleetTransport: Send + Sync + 'static {
    /// The paired hosts with a machine grant; `None` when the inventory could not be read.
    async fn hosts(&self) -> Option<Vec<WatchedHost>>;
    /// Agent-control `list` on the host: `{"sessions": [...]}`.
    async fn list(&self, host_id: &str) -> Result<Value, String>;
    /// Agent-control `read` of one session on the host: `{"session": {...}}`.
    async fn read(&self, host_id: &str, session_id: &str) -> Result<Value, String>;
    /// Opens the host's machine event socket.
    async fn attach(&self, host_id: &str) -> Result<HostEvents, AttachError>;
}

/// One change of the watched rows.
#[derive(Debug, Clone, PartialEq)]
pub enum FleetChange {
    Upserted(FleetSession),
    Removed(SessionRef),
}

/// One layout document a paired host wrote, under that host's own workspace id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairedLayoutChange {
    pub workspace_id: String,
    pub worktree_key: Option<String>,
    /// 0 once the document is gone.
    pub revision: u64,
}

type Rows = BTreeMap<String, BTreeMap<String, FleetSession>>;

/// Desktop event naming a paired host whose panes may have changed; payload `{ hostId }`.
pub const PAIRED_HOST_PANES_CHANGED_EVENT: &str = "paired_host_panes_changed";

/// Desktop event naming a layout document a paired host wrote; payload
/// `{ hostId, workspaceId, worktreeKey, revision }`. A null `workspaceId` means that any document
/// of the host may have changed.
pub const PAIRED_WORKSPACE_LAYOUT_CHANGED_EVENT: &str = "paired_workspace_layout_changed";

/// The watched rows of every paired host and the change feed over them.
pub struct PairedFleetWatcher {
    rows: parking_lot::Mutex<Rows>,
    /// The hosts followed, sessions or not: true while contact with the host is lost.
    followed: parking_lot::Mutex<BTreeMap<String, bool>>,
    changes: broadcast::Sender<FleetChange>,
    dirty: tokio::sync::Notify,
    writes: watch::Sender<u64>,
    contacts: watch::Sender<u64>,
    task: parking_lot::Mutex<Option<tokio::task::AbortHandle>>,
    /// A value in `0.0..=1.0` picking how much of [`BACKOFF_JITTER`] one wait gets.
    backoff_jitter: fn() -> f64,
    /// Optional sink invoked for `remoteApprovalOffered` and `remoteApprovalResolved` frames
    /// received over a paired host's `/api/v1/events` stream.
    remote_approval_sink: parking_lot::Mutex<Option<Arc<dyn Fn(&str, &str, Value) + Send + Sync>>>,
    /// Called with the host id whenever a paired host announces that its inventory changed.
    inventory_sink: parking_lot::Mutex<Option<Arc<dyn Fn(&str) + Send + Sync>>>,
    /// Called with the host id and the layout document it wrote, `None` for any of them.
    layout_sink: parking_lot::Mutex<Option<LayoutSink>>,
}

type LayoutSink = Arc<dyn Fn(&str, Option<PairedLayoutChange>) + Send + Sync>;

/// Starts a watcher over `service` for one daemon, which keeps it. It runs until `alive` turns
/// false (the daemon is gone or handed over).
pub fn start(
    service: PairedHostService,
    alive: impl Fn() -> bool + Send + Sync + 'static,
) -> Arc<PairedFleetWatcher> {
    let watcher = PairedFleetWatcher::new(rand::random::<f64>);
    let transport: Arc<dyn FleetTransport> = Arc::new(DaemonTransport {
        service: service.clone(),
        client: MachineClient::new(),
    });
    let running = Arc::clone(&watcher);
    let task = ferryx_foundation::task::spawn(async move {
        let persist = service
            .data_directory()
            .await
            .map(|directory| directory.join(SNAPSHOT_FILE_NAME));
        running.run(transport, persist, Box::new(alive)).await;
    });
    *watcher.task.lock() = Some(task.abort_handle());
    watcher
}

impl PairedFleetWatcher {
    fn new(backoff_jitter: fn() -> f64) -> Arc<Self> {
        Arc::new(Self {
            rows: parking_lot::Mutex::new(BTreeMap::new()),
            followed: parking_lot::Mutex::new(BTreeMap::new()),
            changes: broadcast::channel(CHANGE_CAPACITY).0,
            dirty: tokio::sync::Notify::new(),
            writes: watch::channel(0).0,
            contacts: watch::channel(0).0,
            task: parking_lot::Mutex::new(None),
            backoff_jitter,
            remote_approval_sink: parking_lot::Mutex::new(None),
            inventory_sink: parking_lot::Mutex::new(None),
            layout_sink: parking_lot::Mutex::new(None),
        })
    }

    /// Installs a sink notified whenever a paired host emits `remoteApprovalOffered` or
    /// `remoteApprovalResolved` on its machine events socket.
    pub fn set_remote_approval_sink(&self, sink: Arc<dyn Fn(&str, &str, Value) + Send + Sync>) {
        *self.remote_approval_sink.lock() = Some(sink);
    }

    /// Installs a sink notified of each inventory boundary of a paired host (after a pane was
    /// restored or failed to, and after a reconnect) and of each session that exited there.
    pub fn set_inventory_sink(&self, sink: Arc<dyn Fn(&str) + Send + Sync>) {
        *self.inventory_sink.lock() = Some(sink);
    }

    /// Installs a sink notified of each layout document a paired host writes, and with `None` when
    /// writes may have been missed: on every inventory boundary, so on every connection too.
    pub fn set_layout_sink(&self, sink: LayoutSink) {
        *self.layout_sink.lock() = Some(sink);
    }

    fn dispatch_inventory_changed(&self, host_id: &str) {
        if let Some(sink) = self.inventory_sink.lock().clone() {
            sink(host_id);
        }
    }

    fn dispatch_layout_changed(&self, host_id: &str, change: Option<PairedLayoutChange>) {
        if let Some(sink) = self.layout_sink.lock().clone() {
            sink(host_id, change);
        }
    }

    fn dispatch_remote_approval_event(&self, host_id: &str, event_type: &str, payload: Value) {
        if let Some(sink) = self.remote_approval_sink.lock().clone() {
            sink(host_id, event_type, payload);
        }
    }

    /// Runs a watcher over `transport`, persisting to `persist` when given, with no backoff
    /// jitter.
    #[cfg(any(test, feature = "test-support"))]
    pub fn spawn_with(
        transport: Arc<dyn FleetTransport>,
        persist: Option<PathBuf>,
        alive: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Arc<Self> {
        Self::spawn_jittered(transport, persist, alive, || 0.0)
    }

    /// [`Self::spawn_with`] whose backoff jitter is drawn from `backoff_jitter`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn spawn_jittered(
        transport: Arc<dyn FleetTransport>,
        persist: Option<PathBuf>,
        alive: impl Fn() -> bool + Send + Sync + 'static,
        backoff_jitter: fn() -> f64,
    ) -> Arc<Self> {
        let watcher = Self::new(backoff_jitter);
        let task = tokio::spawn(Arc::clone(&watcher).run(transport, persist, Box::new(alive)));
        *watcher.task.lock() = Some(task.abort_handle());
        watcher
    }

    /// Every watched row, paired hosts only.
    pub fn snapshot(&self) -> Vec<FleetSession> {
        self.rows
            .lock()
            .values()
            .flat_map(|sessions| sessions.values().cloned())
            .collect()
    }

    /// Every host followed or still holding rows, in host id order, with its rows. A host is
    /// stale while contact with it is lost, and while it only has rows restored from disk.
    pub fn hosts(&self) -> Vec<PairedHost> {
        let rows = self.rows.lock().clone();
        let mut hosts: BTreeMap<String, PairedHost> = self
            .followed
            .lock()
            .iter()
            .map(|(host_id, stale)| {
                let host = PairedHost {
                    host_id: host_id.clone(),
                    stale: *stale,
                    sessions: Vec::new(),
                };
                (host_id.clone(), host)
            })
            .collect();
        for (host_id, sessions) in rows {
            let host = hosts.entry(host_id.clone()).or_insert_with(|| PairedHost {
                host_id,
                stale: true,
                sessions: Vec::new(),
            });
            host.stale |= sessions.values().any(|session| session.stale);
            host.sessions = sessions.into_values().collect();
        }
        hosts.into_values().collect()
    }

    /// Changes from now on. A lagged receiver should read [`Self::snapshot`] again.
    pub fn subscribe(&self) -> broadcast::Receiver<FleetChange> {
        self.changes.subscribe()
    }

    /// Announces the row of `session_ref` again, unchanged, for a change the watcher cannot see
    /// (its handling or decisions moved): the change feed's consumers overlay it afresh. A row
    /// the watcher does not hold announces nothing.
    pub fn touch(&self, session_ref: &SessionRef) {
        let row = self
            .rows
            .lock()
            .get(session_ref.host_id())
            .and_then(|sessions| sessions.get(session_ref.backend_session_id()))
            .cloned();
        if let Some(row) = row {
            let _ = self.changes.send(FleetChange::Upserted(row));
        }
    }

    /// Stops watching; the rows stay readable.
    pub fn stop(&self) {
        if let Some(task) = self.task.lock().take() {
            task.abort();
        }
    }

    /// How many times the rows were written to disk.
    #[cfg(any(test, feature = "test-support"))]
    pub fn persisted_writes(&self) -> watch::Receiver<u64> {
        self.writes.subscribe()
    }

    fn emit(&self, changes: Vec<FleetChange>) {
        if changes.is_empty() {
            return;
        }
        for change in changes {
            let _ = self.changes.send(change);
        }
        self.dirty.notify_one();
    }

    /// Stores `session`, announcing it unless only its read time moved.
    fn put(&self, session: FleetSession) {
        let id = session.session_ref.backend_session_id().to_owned();
        let changed = {
            let mut rows = self.rows.lock();
            let host = rows.entry(session.host_id.clone()).or_default();
            let changed = host.get(&id).is_none_or(|old| !same_row(old, &session));
            if changed {
                host.insert(id, session.clone());
            }
            changed
        };
        if changed {
            self.emit(vec![FleetChange::Upserted(session)]);
        }
    }

    fn has_row(&self, host_id: &str, id: &str) -> bool {
        self.rows
            .lock()
            .get(host_id)
            .is_some_and(|sessions| sessions.contains_key(id))
    }

    /// Changes one row in place; answers the row as it was, `None` when there is none.
    fn update(
        &self,
        host_id: &str,
        id: &str,
        change: impl FnOnce(&mut FleetSession),
    ) -> Option<FleetSession> {
        let (before, after) = {
            let mut rows = self.rows.lock();
            let row = rows.get_mut(host_id)?.get_mut(id)?;
            let before = row.clone();
            change(row);
            (before, row.clone())
        };
        if !same_row(&before, &after) {
            self.emit(vec![FleetChange::Upserted(after)]);
        }
        Some(before)
    }

    fn remove(&self, host_id: &str, id: &str) {
        let removed = self
            .rows
            .lock()
            .get_mut(host_id)
            .and_then(|sessions| sessions.remove(id))
            .is_some();
        if removed {
            self.emit(vec![FleetChange::Removed(SessionRef::new(host_id, id))]);
        }
    }

    /// Makes `sessions` the host's whole row set.
    fn replace_host(&self, host_id: &str, sessions: Vec<FleetSession>) {
        let keep: HashSet<String> = sessions
            .iter()
            .map(|session| session.session_ref.backend_session_id().to_owned())
            .collect();
        let gone: Vec<String> = self
            .rows
            .lock()
            .get(host_id)
            .map(|rows| {
                rows.keys()
                    .filter(|id| !keep.contains(*id))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        for id in gone {
            self.remove(host_id, &id);
        }
        for session in sessions {
            self.put(session);
        }
    }

    fn set_stale(&self, host_id: &str) {
        if let Some(stale) = self.followed.lock().get_mut(host_id) {
            *stale = true;
        }
        let changed: Vec<FleetChange> = {
            let mut rows = self.rows.lock();
            let Some(sessions) = rows.get_mut(host_id) else {
                return;
            };
            sessions
                .values_mut()
                .filter(|session| !session.stale)
                .map(|session| {
                    session.stale = true;
                    FleetChange::Upserted(session.clone())
                })
                .collect()
        };
        self.emit(changed);
    }

    /// The host answered: contact with it is no longer lost.
    fn reached(&self, host_id: &str) {
        if let Some(stale) = self.followed.lock().get_mut(host_id) {
            *stale = false;
        }
        self.contacts
            .send_modify(|count| *count = count.wrapping_add(1));
    }

    /// Changes each time a host answers, by listing or on its event socket.
    pub fn subscribe_contacts(&self) -> watch::Receiver<u64> {
        self.contacts.subscribe()
    }

    /// The host was heard again on a socket that missed nothing meanwhile: its rows are current.
    fn set_fresh(&self, host_id: &str) {
        self.reached(host_id);
        let changed: Vec<FleetChange> = {
            let mut rows = self.rows.lock();
            let Some(sessions) = rows.get_mut(host_id) else {
                return;
            };
            sessions
                .values_mut()
                .filter(|session| session.stale)
                .map(|session| {
                    session.stale = false;
                    FleetChange::Upserted(session.clone())
                })
                .collect()
        };
        self.emit(changed);
    }

    fn drop_host(&self, host_id: &str) {
        let removed: Vec<FleetChange> = self
            .rows
            .lock()
            .remove(host_id)
            .map(|sessions| {
                sessions
                    .into_keys()
                    .map(|id| FleetChange::Removed(SessionRef::new(host_id, &id)))
                    .collect()
            })
            .unwrap_or_default();
        self.emit(removed);
    }

    async fn run(
        self: Arc<Self>,
        transport: Arc<dyn FleetTransport>,
        persist: Option<PathBuf>,
        alive: Box<dyn Fn() -> bool + Send + Sync>,
    ) {
        let mut tasks = JoinSet::new();
        if let Some(path) = persist {
            self.restore(path.clone()).await;
            tasks.spawn(ferryx_foundation::task::boxed(
                Arc::clone(&self).persist_loop(path),
            ));
        }
        let mut watched: HashMap<String, (watch::Sender<WatchedHost>, tokio::task::AbortHandle)> =
            HashMap::new();
        while alive() {
            if let Ok(Some(hosts)) = tokio::time::timeout(HOST_REFRESH, transport.hosts()).await {
                let current: HashSet<String> =
                    hosts.iter().map(|host| host.host_id.clone()).collect();
                self.followed
                    .lock()
                    .retain(|host_id, _| current.contains(host_id));
                watched.retain(|host_id, (_, task)| {
                    let keep = current.contains(host_id);
                    if !keep {
                        task.abort();
                    }
                    keep
                });
                let known: Vec<String> = self.rows.lock().keys().cloned().collect();
                for host_id in known.iter().filter(|host_id| !current.contains(*host_id)) {
                    // A forgotten or revoked host is no longer part of the fleet.
                    self.drop_host(host_id);
                }
                for host in hosts {
                    if let Some((sender, _)) = watched.get(&host.host_id) {
                        sender.send_if_modified(|old| {
                            let modified = *old != host;
                            *old = host;
                            modified
                        });
                        continue;
                    }
                    let host_id = host.host_id.clone();
                    self.followed.lock().insert(host_id.clone(), false);
                    let (sender, receiver) = watch::channel(host);
                    let task = tasks.spawn(ferryx_foundation::task::boxed(
                        HostTask::new(Arc::clone(&self), Arc::clone(&transport), receiver).run(),
                    ));
                    watched.insert(host_id, (sender, task));
                }
            }
            while tasks.try_join_next().is_some() {}
            tokio::time::sleep(HOST_REFRESH).await;
        }
    }

    async fn restore(&self, path: PathBuf) {
        let loaded = ferryx_foundation::blocking::run_blocking(move || match std::fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<PersistedFleet>(&bytes) {
                Ok(persisted) => Ok(Some(persisted)),
                Err(error) => {
                    tracing::warn!(path = %path.display(), %error, "the persisted paired fleet is unreadable; it starts empty");
                    Ok(None)
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(ferryx_foundation::ipc_error::IpcError::internal(error.to_string())),
        })
        .await;
        let persisted = match loaded {
            Ok(Some(persisted)) if persisted.version == SNAPSHOT_VERSION => persisted,
            Ok(_) => return,
            Err(error) => {
                tracing::warn!(%error, "the persisted paired fleet was not read");
                return;
            }
        };
        for (host_id, sessions) in persisted.hosts {
            for mut session in sessions {
                // Only rows that belong to the host they were filed under come back, and never
                // as fresh: nothing has been heard from the host in this run yet.
                if session.host_id == host_id && session.session_ref.host_id() == host_id {
                    session.stale = true;
                    self.put(session);
                }
            }
        }
    }

    async fn persist_loop(self: Arc<Self>, path: PathBuf) {
        loop {
            self.dirty.notified().await;
            let persisted = PersistedFleet {
                version: SNAPSHOT_VERSION,
                hosts: self
                    .rows
                    .lock()
                    .iter()
                    .map(|(host_id, sessions)| {
                        (host_id.clone(), sessions.values().cloned().collect())
                    })
                    .collect(),
            };
            let target = path.clone();
            let written = ferryx_foundation::blocking::run_blocking(move || {
                ferryx_remote_core::auth::write_private_json(&target, &persisted).map_err(|error| {
                    ferryx_foundation::ipc_error::IpcError::internal(error.to_string())
                })
            });
            if let Err(error) = written.await {
                tracing::warn!(%error, "the paired fleet was not persisted");
            }
            self.writes.send_modify(|count| *count += 1);
            tokio::time::sleep(PERSIST_MIN_GAP).await;
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedFleet {
    version: u32,
    hosts: BTreeMap<String, Vec<FleetSession>>,
}

/// Equal apart from the time the row was read.
fn same_row(old: &FleetSession, new: &FleetSession) -> bool {
    old.updated_at_ms == new.updated_at_ms && old == new || {
        let mut new = new.clone();
        new.updated_at_ms = old.updated_at_ms;
        *old == new
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
        })
}

async fn sleep_until_some(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

fn jitter() -> Duration {
    use rand::Rng;
    let millis = u64::try_from(RECONNECT_JITTER_MAX.as_millis()).unwrap_or(u64::MAX);
    Duration::from_millis(rand::thread_rng().gen_range(0..=millis))
}

/// Whether a session ref's host part names the watched host itself.
fn names_this_host(host_id: &str, own_host_id: Option<&str>) -> bool {
    host_id == ferryx_foundation::constants::REFERENCE_LOCAL_HOST_ID || own_host_id == Some(host_id)
}

/// The session ids of a complete inventory boundary, `None` for a partial or unreadable one.
fn boundary_sessions(frame: &Value) -> Option<HashSet<String>> {
    let payload = frame.get("payload")?;
    if payload.get("completeness").and_then(Value::as_str) != Some("complete") {
        return None;
    }
    let sessions = payload.get("sessions")?;
    if sessions.get("completeness").and_then(Value::as_str) != Some("complete") {
        return None;
    }
    sessions
        .get("sessions")?
        .as_array()?
        .iter()
        .map(|session| {
            session
                .pointer("/target/sessionId")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect()
}

/// The document a `workspaceLayoutChanged` frame names, `None` for a malformed frame.
fn layout_change(frame: &Value) -> Option<PairedLayoutChange> {
    let payload = frame.get("payload")?;
    Some(PairedLayoutChange {
        workspace_id: frame.get("workspaceId")?.as_str()?.to_owned(),
        worktree_key: match payload.get("worktreeKey")? {
            Value::Null => None,
            key => Some(key.as_str()?.to_owned()),
        },
        revision: payload.get("revision")?.as_str()?.parse().ok()?,
    })
}

/// Applies a slim `panel.session` frame to its row: state, timestamps, read flag, and a prompt
/// that went away. A new prompt id is left to the read the caller issues.
fn apply_slim(row: &mut FleetSession, frame: &Value) {
    use ferryx_core::protocol_kernels::AgentStateWord;

    if let Some(state) = frame.get("state").and_then(Value::as_str) {
        if state == "unknown" || AgentStateWord::admit(state).is_some() {
            state.clone_into(&mut row.state);
        }
    }
    if let Some(source) = frame.get("stateSource").and_then(Value::as_str) {
        if !source.is_empty() {
            source.clone_into(&mut row.state_source);
        }
    }
    // A key that is present sets the field, `null` included; an absent key leaves it.
    let millis = |key: &str| frame.get(key).map(Value::as_i64);
    if let Some(value) = millis("stateSince") {
        row.state_since_ms = value;
    }
    if let Some(value) = millis("screenChangedAt") {
        row.screen_changed_at_ms = value;
    }
    // What a stall is judged on. A host too old to send them leaves nothing to judge.
    row.agent_reported_at_ms = millis("agentReportedAtMs").flatten();
    row.agent_released = frame.get("agentReleased").and_then(Value::as_bool);
    row.agent_present = frame.get("agentPresent").and_then(Value::as_bool);
    row.output_at_ms = millis("outputAtMs").flatten();
    row.screen_working = frame.get("screenWorking").and_then(Value::as_bool);
    if let Some(value) = millis("completedAtMs") {
        row.completed_at_ms = value;
    }
    if let Some(value) = millis("lastSeenAtMs") {
        row.last_seen_at_ms = value;
    }
    if let Some(value) = millis("leaseExpiresAtMs") {
        row.lease_expires_at_ms = value;
    }
    if frame.get("promptId").is_some_and(Value::is_null) {
        row.pending_prompt = None;
    }
    // A frame is one reading of the host's bus; only a provider reading is the agent's own event.
    row.event_sequence = frame
        .get("sequence")
        .and_then(Value::as_u64)
        .filter(|_| row.state_source == "provider");
    // The failed turn of an agent that left its pane is not listed any more either. That it died in
    // the middle of one is.
    let left = row.agent_released == Some(true)
        && matches!(
            row.health,
            Some(HealthKind::Quota { .. } | HealthKind::UpstreamError { .. })
        );
    if row.state != "idle" || left {
        row.health = None;
        row.fault_id = None;
        row.fault_at_ms = None;
    }
    let read = frame.get("read").and_then(Value::as_bool);
    if let Some(attention) = row.attention.as_mut() {
        let axes = &mut attention.axes;
        axes.activity = match AgentStateWord::admit(&row.state) {
            Some(AgentStateWord::Working) => AttentionActivity::Working,
            Some(AgentStateWord::Blocked | AgentStateWord::Idle) => AttentionActivity::Stopped,
            None => AttentionActivity::Unknown,
        };
        if let Some(read) = read {
            axes.read = if read {
                AttentionRead::Read
            } else {
                AttentionRead::Unread
            };
        }
        if frame.get("completedAtMs").is_some() {
            axes.completion = if row.completed_at_ms.is_some() {
                AttentionCompletion::Reported
            } else {
                AttentionCompletion::None
            };
        }
        if row.pending_prompt.is_none()
            && matches!(
                axes.demand,
                AttentionDemand::Question | AttentionDemand::Approval
            )
        {
            axes.demand = AttentionDemand::None;
        }
        attention.group = attention_group(axes);
    }
    // Stay on the host's clock, like the full rows (`observedAt`): a slim frame's own stamp when it
    // has one, else one past the row it replaces. The watcher's clock may run ahead of the host's,
    // and a reconnect's full rows would then lose to every slim frame applied before.
    row.updated_at_ms = frame
        .get("observedAt")
        .and_then(Value::as_i64)
        .filter(|at| *at > row.updated_at_ms)
        .unwrap_or_else(|| row.updated_at_ms.saturating_add(1));
    row.stale = false;
}

/// A session on the host's socket, rewritten to the inventory's host id and label.
fn remap(mut session: FleetSession, host: &WatchedHost) -> FleetSession {
    let id = session.session_ref.backend_session_id().to_owned();
    session.session_ref = SessionRef::new(&host.host_id, &id);
    session.host_id.clone_from(&host.host_id);
    session.host_label.clone_from(&host.label);
    session.stale = false;
    session
}

/// Agent-control entries of `host` as rows, under the inventory host id and label.
fn rows_of(host: &WatchedHost, sessions: Vec<Value>) -> Vec<FleetSession> {
    let labels = HashMap::from([(host.host_id.clone(), host.label.clone())]);
    merge_sessions(
        &labels,
        &[InventoryEntry {
            host_id: host.host_id.clone(),
            sessions,
            error: None,
            stale: false,
        }],
        now_ms(),
    )
}

enum Next {
    /// The host has no `panel.session` events: poll it.
    Unsupported,
    /// Try again after this long.
    Wait(Duration),
}

/// How reading a host's whole session list ended.
enum Seed {
    Done,
    /// The host does not let this machine control its agents, or not yet.
    Refused,
    Failed,
}

/// One session read in flight: whether a frame for the session arrived while it ran (so its
/// answer may be older than that frame) and whether the session went away meanwhile.
struct InFlight {
    again: bool,
    cancelled: bool,
}

type ReadDone = (String, Result<Value, String>);

struct HostTask {
    watcher: Arc<PairedFleetWatcher>,
    transport: Arc<dyn FleetTransport>,
    host: watch::Receiver<WatchedHost>,
    backoff: Duration,
    /// When contact with the host was lost; rows go stale [`CUT_GRACE`] later.
    lost_at: Option<Instant>,
    stale: bool,
    /// The open socket said nothing was heard for [`LIVENESS_LIMIT`].
    silent: bool,
    /// When the list the host refused is asked for again. Until then the open socket carries only
    /// what needs no agent control.
    seed_at: Option<Instant>,
    reads: JoinSet<ReadDone>,
    inflight: HashMap<String, InFlight>,
}

impl HostTask {
    fn new(
        watcher: Arc<PairedFleetWatcher>,
        transport: Arc<dyn FleetTransport>,
        host: watch::Receiver<WatchedHost>,
    ) -> Self {
        Self {
            watcher,
            transport,
            host,
            backoff: BACKOFF_MIN,
            lost_at: None,
            stale: false,
            silent: false,
            seed_at: None,
            reads: JoinSet::new(),
            inflight: HashMap::new(),
        }
    }

    fn host(&self) -> WatchedHost {
        self.host.borrow().clone()
    }

    async fn run(mut self) {
        // While polling: when the event socket is tried again.
        let mut polling_until: Option<Instant> = None;
        loop {
            if !self.host.borrow().online {
                self.offline();
                if self.host.wait_for(|host| host.online).await.is_err() {
                    return;
                }
                continue;
            }
            match polling_until {
                Some(recheck) if Instant::now() < recheck => {
                    if !matches!(self.seed().await, Seed::Done) {
                        self.lost();
                    }
                    self.pause(FALLBACK_POLL_INTERVAL).await;
                }
                _ => match self.connect().await {
                    Next::Unsupported => {
                        polling_until = Some(Instant::now() + CAPABILITY_RECHECK);
                    }
                    Next::Wait(delay) => {
                        polling_until = None;
                        self.pause(delay).await;
                    }
                },
            }
        }
    }

    fn offline(&mut self) {
        self.lost();
        if !self.stale {
            self.go_stale();
        }
    }

    fn lost(&mut self) {
        self.lost_at.get_or_insert_with(Instant::now);
        self.reads = JoinSet::new();
        self.inflight.clear();
    }

    fn go_stale(&mut self) {
        self.watcher.set_stale(&self.host.borrow().host_id);
        self.stale = true;
    }

    fn stale_deadline(&self) -> Option<Instant> {
        if self.stale {
            None
        } else {
            self.lost_at.map(|lost| lost + CUT_GRACE)
        }
    }

    /// The next base delay of the backoff, doubling up to [`BACKOFF_MAX`].
    fn step_backoff(&mut self) -> Duration {
        let delay = self.backoff;
        self.backoff = (self.backoff * 2).min(BACKOFF_MAX);
        delay
    }

    fn next_backoff(&mut self) -> Duration {
        let delay = self.step_backoff();
        self.jittered(delay)
    }

    /// `delay` plus a random share of it of at most [`BACKOFF_JITTER`].
    fn jittered(&self, delay: Duration) -> Duration {
        let unit = (self.watcher.backoff_jitter)().clamp(0.0, 1.0);
        delay + delay.mul_f64(BACKOFF_JITTER * unit)
    }

    /// Waits `delay`, marking the rows stale when the grace runs out meanwhile. Returns early
    /// when the host goes offline or away.
    async fn pause(&mut self, delay: Duration) {
        let until = Instant::now() + delay;
        loop {
            let stale_at = self.stale_deadline();
            tokio::select! {
                () = tokio::time::sleep_until(until) => return,
                () = sleep_until_some(stale_at) => self.go_stale(),
                changed = self.host.changed() => {
                    if changed.is_err() || !self.host.borrow().online {
                        return;
                    }
                }
            }
        }
    }

    /// Awaits `work`, marking the rows stale when the grace runs out meanwhile.
    async fn guarded<T>(&mut self, work: impl Future<Output = T>) -> T {
        tokio::pin!(work);
        loop {
            let stale_at = self.stale_deadline();
            tokio::select! {
                output = &mut work => return output,
                () = sleep_until_some(stale_at) => self.go_stale(),
            }
        }
    }

    /// Reads the host's whole list and makes it the host's rows.
    async fn seed(&mut self) -> Seed {
        let host = self.host();
        let transport = Arc::clone(&self.transport);
        let listed = self
            .guarded(tokio::time::timeout(
                AGENT_CALL_TIMEOUT,
                transport.list(&host.host_id),
            ))
            .await;
        let value = match listed {
            Ok(Ok(value)) => value,
            Ok(Err(code)) => {
                tracing::debug!(host_id = %host.host_id, %code, "paired host sessions were not listed");
                return if code == "FORBIDDEN" {
                    Seed::Refused
                } else {
                    Seed::Failed
                };
            }
            Err(_) => {
                tracing::debug!(host_id = %host.host_id, "paired host session list timed out");
                return Seed::Failed;
            }
        };
        let Some(sessions) = value.get("sessions").and_then(Value::as_array) else {
            tracing::debug!(host_id = %host.host_id, "paired host session list has no sessions array");
            return Seed::Failed;
        };
        self.watcher
            .replace_host(&host.host_id, rows_of(&host, sessions.clone()));
        self.watcher.reached(&host.host_id);
        self.lost_at = None;
        self.stale = false;
        Seed::Done
    }

    /// Seeds the rows of an open socket. A refusal keeps the socket and is asked again later; false
    /// when the seed failed and the socket is to be dropped.
    async fn establish(&mut self, established: &mut bool) -> bool {
        self.seed_at = None;
        *established = false;
        match self.seed().await {
            Seed::Done => {
                *established = true;
                self.backoff = BACKOFF_MIN;
                true
            }
            Seed::Refused => {
                self.lost();
                self.seed_at = Some(Instant::now() + self.next_backoff());
                true
            }
            Seed::Failed => false,
        }
    }

    /// One event socket, from opening it to its close.
    async fn connect(&mut self) -> Next {
        let host_id = self.host().host_id;
        let transport = Arc::clone(&self.transport);
        let attached = self
            .guarded(tokio::time::timeout(
                ATTACH_TIMEOUT,
                transport.attach(&host_id),
            ))
            .await;
        let events = match attached {
            Ok(Ok(events)) => events,
            Ok(Err(AttachError::Unsupported)) => return Next::Unsupported,
            Ok(Err(AttachError::RateLimited { retry_after })) => {
                self.lost();
                let backoff = self.step_backoff();
                return Next::Wait(self.jittered(retry_after.max(backoff)));
            }
            Ok(Err(AttachError::Failed(code))) => {
                tracing::debug!(host_id = %host_id, %code, "paired host event socket did not open");
                self.lost();
                return Next::Wait(self.next_backoff());
            }
            Err(_) => {
                tracing::debug!(host_id = %host_id, "paired host event socket open timed out");
                self.lost();
                return Next::Wait(self.next_backoff());
            }
        };
        let HostEvents {
            own_host_id,
            mut frames,
        } = events;
        let own_host_id = own_host_id.as_deref();
        self.silent = false;
        self.seed_at = None;
        // Seeded at the socket's first inventory boundary: from there on, every change reaches
        // this socket, and a close counts as a cut rather than a refusal.
        let mut established = false;
        let mut boundary: Option<HashSet<String>> = None;
        loop {
            let stale_at = self.stale_deadline();
            let seed_at = self.seed_at;
            let reading = !self.reads.is_empty();
            tokio::select! {
                frame = tokio::time::timeout(SOCKET_IDLE_LIMIT, frames.next()) => match frame {
                    Ok(Some(text)) => {
                        if !self.apply(&text, own_host_id, &mut established, &mut boundary).await {
                            self.lost();
                            return Next::Wait(self.next_backoff());
                        }
                    }
                    Ok(None) | Err(_) => break,
                },
                Some(done) = self.reads.join_next(), if reading => self.finished_read(done),
                () = sleep_until_some(seed_at) => {
                    if !self.establish(&mut established).await {
                        self.lost();
                        return Next::Wait(self.next_backoff());
                    }
                }
                () = sleep_until_some(stale_at) => self.go_stale(),
                changed = self.host.changed() => {
                    if changed.is_err() || !self.host.borrow().online {
                        return Next::Wait(Duration::ZERO);
                    }
                }
            }
        }
        self.lost();
        if established || self.seed_at.is_some() {
            self.backoff = BACKOFF_MIN;
            Next::Wait(jitter())
        } else {
            // Closed before its boundary: the host or the relay had no room for it.
            Next::Wait(self.next_backoff())
        }
    }

    /// Applies one frame. False when the seed it triggered failed.
    async fn apply(
        &mut self,
        text: &str,
        own_host_id: Option<&str>,
        established: &mut bool,
        boundary: &mut Option<HashSet<String>>,
    ) -> bool {
        if text == SILENT_FRAME {
            self.silent = true;
            if !self.stale {
                self.go_stale();
            }
            return true;
        }
        if self.silent {
            self.silent = false;
            // A socket delivers in order, so one that went quiet and speaks again lost nothing.
            // Before its seed the rows wait for the seed instead.
            if *established && self.stale {
                self.watcher.set_fresh(&self.host.borrow().host_id);
                self.stale = false;
            }
        }
        if text.len() > MAX_FRAME_BYTES {
            return true;
        }
        let Ok(frame) = serde_json::from_str::<Value>(text) else {
            return true;
        };
        match frame.get("type").and_then(Value::as_str) {
            Some("inventoryInvalidated") if frame.get("reason").is_some() => {
                let host_id = self.host.borrow().host_id.clone();
                // The host does not send the events it queued before a boundary. Reading the
                // layouts needs no agent control, so it does not wait for the seed.
                self.watcher.dispatch_layout_changed(&host_id, None);
                if !*established && self.seed_at.is_none() && !self.establish(established).await {
                    return false;
                }
                self.watcher.dispatch_inventory_changed(&host_id);
                if let Some(current) = boundary_sessions(&frame) {
                    if let Some(previous) = boundary.replace(current.clone()) {
                        for id in previous.difference(&current) {
                            self.forget(id);
                        }
                    }
                }
                true
            }
            Some("panel.resync") if *established => self.establish(established).await,
            Some("workspaceLayoutChanged") => {
                if let Some(change) = layout_change(&frame) {
                    let host_id = self.host.borrow().host_id.clone();
                    self.watcher.dispatch_layout_changed(&host_id, Some(change));
                }
                true
            }
            Some("sessionStarted") => {
                // One opened by a phone or a tool needs a tab, which only a desktop gives it.
                let host_id = self.host.borrow().host_id.clone();
                self.watcher.dispatch_inventory_changed(&host_id);
                true
            }
            Some("sessionExited") => {
                if let Some(id) = frame.get("sessionId").and_then(Value::as_str) {
                    self.forget(id);
                }
                // A desktop that is not attached to the pane learns of its end only from this.
                let host_id = self.host.borrow().host_id.clone();
                self.watcher.dispatch_inventory_changed(&host_id);
                true
            }
            Some("panel.sessionRemoved") => {
                if let Some(reference) = frame
                    .get("sessionRef")
                    .and_then(Value::as_str)
                    .and_then(|raw| SessionRef::parse(raw).ok())
                    .filter(|reference| names_this_host(reference.host_id(), own_host_id))
                {
                    self.forget(reference.backend_session_id());
                }
                true
            }
            // A read would be refused like the list.
            Some("panel.session") if self.seed_at.is_some() => true,
            Some("panel.session") => {
                // Bound outside the macro: its expansion imports tracing's own `Value`.
                let session_ref = frame
                    .get("sessionRef")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let sequence = frame.get("sequence").and_then(Value::as_u64);
                let state = frame.get("state").and_then(Value::as_str).unwrap_or("");
                tracing::info!(
                    target: "ferryx::panel_latency",
                    stage = "watcher_recv",
                    %session_ref,
                    sequence,
                    %state,
                    unix_ms = now_ms(),
                );
                self.panel_session(&frame, own_host_id);
                true
            }
            Some(
                event_type @ (ferryx_remote_core::gateway_targets::REMOTE_APPROVAL_OFFERED_EVENT
                | ferryx_remote_core::gateway_targets::REMOTE_APPROVAL_RESOLVED_EVENT),
            ) => {
                if let Some(payload) = frame.get("payload").cloned() {
                    let host_id = self.host.borrow().host_id.clone();
                    self.watcher
                        .dispatch_remote_approval_event(&host_id, event_type, payload);
                }
                true
            }
            _ => true,
        }
    }

    fn forget(&mut self, id: &str) {
        self.watcher.remove(&self.host.borrow().host_id, id);
        if let Some(flight) = self.inflight.get_mut(id) {
            flight.cancelled = true;
        }
    }

    fn panel_session(&mut self, frame: &Value, own_host_id: Option<&str>) {
        let Some(reference) = frame
            .get("sessionRef")
            .and_then(Value::as_str)
            .and_then(|raw| SessionRef::parse(raw).ok())
        else {
            return;
        };
        if !names_this_host(reference.host_id(), own_host_id) {
            return;
        }
        let id = reference.backend_session_id().to_owned();
        let host = self.host();
        if let Some(session) = frame
            .get("session")
            .and_then(|session| serde_json::from_value::<FleetSession>(session.clone()).ok())
            .filter(|session| {
                session.session_ref.backend_session_id() == id
                    && names_this_host(session.session_ref.host_id(), own_host_id)
            })
        {
            self.watcher.put(remap(session, &host));
            return;
        }
        let prompt = frame
            .get("promptId")
            .and_then(Value::as_str)
            .map(str::to_owned);
        match self
            .watcher
            .update(&host.host_id, &id, |row| apply_slim(row, frame))
        {
            Some(before) => {
                // Why a turn ended (`health`) is only in the full entry, as a new prompt's body is.
                let settled = before.state != "idle"
                    && frame.get("state").and_then(Value::as_str) == Some("idle");
                let before = before.pending_prompt.map(|pending| pending.prompt_id);
                // A read in flight answers with the state it saw; a frame after it needs another.
                if self.inflight.contains_key(&id)
                    || settled
                    || (prompt.is_some() && prompt != before)
                {
                    self.request_read(&id);
                }
            }
            None => self.request_read(&id),
        }
    }

    fn request_read(&mut self, id: &str) {
        match self.inflight.get_mut(id) {
            Some(flight) => {
                flight.cancelled = false;
                flight.again = true;
            }
            None => self.start_read(id),
        }
    }

    fn start_read(&mut self, id: &str) {
        self.inflight.insert(
            id.to_owned(),
            InFlight {
                again: false,
                cancelled: false,
            },
        );
        let transport = Arc::clone(&self.transport);
        let host_id = self.host().host_id;
        let id = id.to_owned();
        self.reads.spawn(ferryx_foundation::task::boxed(async move {
            let read = tokio::time::timeout(AGENT_CALL_TIMEOUT, transport.read(&host_id, &id))
                .await
                .unwrap_or_else(|_| Err("TIMEOUT".to_owned()));
            (id, read)
        }));
    }

    fn finished_read(&mut self, done: Result<ReadDone, tokio::task::JoinError>) {
        let (id, read) = match done {
            Ok(done) => done,
            Err(error) => {
                tracing::warn!(host_id = %self.host.borrow().host_id, %error, "paired session read task failed");
                return;
            }
        };
        let Some(flight) = self.inflight.remove(&id) else {
            return;
        };
        if flight.cancelled {
            return;
        }
        let host = self.host();
        // A frame applied while the read ran is newer than its answer: the answer may only fill
        // a row the watcher does not have yet, and a fresh read follows.
        if flight.again && self.watcher.has_row(&host.host_id, &id) {
            self.start_read(&id);
            return;
        }
        match read {
            Ok(value) => {
                let entry = value.get("session").cloned().unwrap_or(value);
                if let Some(session) = rows_of(&host, vec![entry]).into_iter().next() {
                    if session.session_ref.backend_session_id() == id {
                        self.watcher.put(session);
                    }
                }
            }
            Err(code) => {
                tracing::debug!(host_id = %host.host_id, session_id = %id, %code, "paired session was not read");
            }
        }
        if flight.again {
            self.start_read(&id);
        }
    }
}

/// The daemon's transport: the paired-host inventory and [`MachineClient`].
struct DaemonTransport {
    service: PairedHostService,
    client: MachineClient,
}

impl DaemonTransport {
    async fn host(&self, host_id: &str) -> Result<super::inventory::HostView, String> {
        self.service
            .list()
            .await
            .map_err(|error| error.code)?
            .into_iter()
            .find(|host| host.host_id == host_id && super::client::is_probe_target(host))
            .ok_or_else(|| "HOST_UNAVAILABLE".to_owned())
    }

    async fn agent(
        &self,
        host_id: &str,
        op: ferryx_agent_control_proto::AgentControlOp,
    ) -> Result<Value, String> {
        let host = self.host(host_id).await?;
        let response = self
            .client
            .execute(
                &self.service,
                OperationRequest {
                    host_id: host.host_id,
                    generation: host.generation,
                    operation: Operation::AgentControl { op, fence: None },
                },
            )
            .await
            .map_err(|error| error.code)?;
        match response.result {
            OperationResult::AgentControl(value) => Ok(value),
            _ => Err("PAIRED_HOST_INVALID_RESPONSE".to_owned()),
        }
    }
}

#[async_trait]
impl FleetTransport for DaemonTransport {
    async fn hosts(&self) -> Option<Vec<WatchedHost>> {
        // A fenced inventory says nothing about which hosts are gone: their rows stay and go
        // stale. Only a readable inventory without a host (a forget or revoke) drops its rows.
        let hosts = match self.service.list_unfenced().await {
            Ok(hosts) => hosts,
            Err(error) => {
                tracing::debug!(code = %error.code, "the paired hosts were not listed; paired rows are kept");
                return None;
            }
        };
        Some(
            hosts
                .into_iter()
                .filter(super::client::is_probe_target)
                .map(|host| WatchedHost {
                    online: host.online && host.unavailable_reason.is_none(),
                    label: host.display_label,
                    host_id: host.host_id,
                })
                .collect(),
        )
    }

    async fn list(&self, host_id: &str) -> Result<Value, String> {
        self.agent(host_id, ferryx_agent_control_proto::AgentControlOp::List)
            .await
    }

    async fn read(&self, host_id: &str, session_id: &str) -> Result<Value, String> {
        self.agent(
            host_id,
            ferryx_agent_control_proto::AgentControlOp::Read {
                session_id: session_id.to_owned(),
            },
        )
        .await
    }

    async fn attach(&self, host_id: &str) -> Result<HostEvents, AttachError> {
        let host = self.host(host_id).await.map_err(AttachError::Failed)?;
        match self
            .client
            .attach_machine_events(&self.service, host.host_id.clone(), host.generation)
            .await
        {
            Ok(events) => Ok(HostEvents {
                own_host_id: events.reference_host_id.clone(),
                frames: text_frames(events),
            }),
            Err(error) => Err(attach_error(
                error.code,
                &super::home_route::dial_origin(Some(&host.host_id), &host.relay_origin).origin,
            )),
        }
    }
}

/// What a failed event-socket open means for the watcher. A host without
/// panel-session events is polled; a rate-limited relay is left alone for as long as its own 429
/// gate stays closed, so nothing here parses `Retry-After`.
fn attach_error(code: String, relay_origin: &str) -> AttachError {
    match code.as_str() {
        "PAIRED_HOST_CAPABILITY_UNAVAILABLE" => AttachError::Unsupported,
        "RATE_LIMITED" => AttachError::RateLimited {
            retry_after: super::secure_http::rate_limit_remaining(
                &ferryx_remote_core::relay_url::live_relay_url(relay_origin),
            )
            .unwrap_or(BACKOFF_MIN),
        },
        _ => AttachError::Failed(code),
    }
}

/// The text frames of a machine event socket. The lease rides along, so a forget or re-pair of
/// the host ends the stream.
fn text_frames(events: super::client::PairedMachineEvents) -> FrameStream {
    let super::client::PairedMachineEvents {
        socket,
        lease,
        heartbeat,
        ..
    } = events;
    let cancelled = lease.cancellation();
    live_text_frames(socket, lease, cancelled, heartbeat)
}

/// Reads text frames off `socket`, pinging it every [`PING_INTERVAL`] while nothing is heard.
/// After [`LIVENESS_LIMIT`] of silence it yields [`SILENT_FRAME`] once, so the watcher marks the
/// host's rows stale while the socket waits, and [`HEARD_FRAME`] when a pong ends the silence (a
/// text frame ends it too). A socket nothing has been heard from for [`SILENCE_LIMIT`] (a
/// half-open route) ends the stream, so the watcher reconnects.
///
/// With `heartbeat` (the host advertises
/// [`MACHINE_EVENTS_HEARTBEAT_CAPABILITY`](ferryx_daemon_client::remote::machine_protocol::MACHINE_EVENTS_HEARTBEAT_CAPABILITY))
/// the pings are text frames the host answers itself, and only text frames count as heard: a
/// relay answers WebSocket pings on its own, so its pongs prove nothing about the host.
fn live_text_frames<S, K>(
    socket: S,
    keep: K,
    cancelled: watch::Receiver<bool>,
    heartbeat: bool,
) -> FrameStream
where
    S: Stream<Item = Result<tungstenite::Message, tungstenite::Error>>
        + futures_util::Sink<tungstenite::Message>
        + Unpin
        + Send
        + 'static,
    K: Send + 'static,
{
    use ferryx_daemon_client::remote::machine_protocol::{
        MACHINE_EVENTS_HEARTBEAT_PING, MACHINE_EVENTS_HEARTBEAT_PONG,
    };
    use futures_util::SinkExt;
    use tungstenite::Message;
    struct Reader<S, K> {
        socket: S,
        /// Held for as long as the stream lives.
        _keep: K,
        cancelled: watch::Receiver<bool>,
        heard: Instant,
        pinged: Instant,
        silent: bool,
    }
    let now = Instant::now();
    let reader = Reader {
        socket,
        _keep: keep,
        cancelled,
        heard: now,
        pinged: now,
        silent: false,
    };
    Box::pin(futures_util::stream::unfold(
        reader,
        move |mut reader| async move {
            loop {
                let quiet = reader.heard.elapsed();
                if quiet >= SILENCE_LIMIT {
                    return None;
                }
                if !reader.silent && quiet >= LIVENESS_LIMIT {
                    reader.silent = true;
                    return Some((SILENT_FRAME.to_owned(), reader));
                }
                let ping_at = reader.heard.max(reader.pinged) + PING_INTERVAL;
                let limit = if reader.silent {
                    SILENCE_LIMIT
                } else {
                    LIVENESS_LIMIT
                };
                let wake = ping_at.min(reader.heard + limit);
                let woke = tokio::select! { biased;
                    _ = reader.cancelled.wait_for(|cancelled| *cancelled) => return None,
                    message = reader.socket.next() => Some(message),
                    () = tokio::time::sleep_until(wake) => None,
                };
                let Some(message) = woke else {
                    if Instant::now() >= ping_at {
                        let ping = reader.socket.send(if heartbeat {
                            Message::Text(MACHINE_EVENTS_HEARTBEAT_PING.into())
                        } else {
                            Message::Ping(Vec::new().into())
                        });
                        if !matches!(tokio::time::timeout(PING_INTERVAL, ping).await, Ok(Ok(()))) {
                            return None;
                        }
                        reader.pinged = Instant::now();
                    }
                    continue;
                };
                let text = match message {
                    Some(Ok(Message::Text(text))) => Some(text),
                    Some(Ok(Message::Close(_)) | Err(_)) | None => return None,
                    // A relay pongs by itself: with the heartbeat, only the host's text is heard.
                    Some(Ok(_)) if heartbeat => continue,
                    Some(Ok(_)) => None,
                };
                reader.heard = Instant::now();
                match text {
                    Some(text)
                        if !(heartbeat && text.as_str() == MACHINE_EVENTS_HEARTBEAT_PONG) =>
                    {
                        reader.silent = false;
                        return Some((text.to_string(), reader));
                    }
                    _ if reader.silent => {
                        reader.silent = false;
                        return Some((HEARD_FRAME.to_owned(), reader));
                    }
                    _ => {}
                }
            }
        },
    ))
}

#[cfg(test)]
#[path = "fleet_watcher_tests.rs"]
mod fleet_watcher_tests;
