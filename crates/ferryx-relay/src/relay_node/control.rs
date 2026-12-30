//! Control's side of the node contract ([`super`]): the `/internal/node/v1` endpoints and what
//! control remembers about each node.
//!
//! Authorization stays in [`LocalAccountGateway`], routes and node tokens in
//! [`ferryx_account::relay_routes`]; this module adds the node's identity, the route of the
//! machine it acts for, and the event stream.
//!
//! What control cannot see, it trusts the authenticated node to have checked: the daemon's
//! signature over the node's challenge, the device tokens a machine accepted and per-IP limits. A
//! node acts only for the machines routed to it.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::ws::{close_code, CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use parking_lot::Mutex;
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use tokio::sync::{mpsc, Notify, RwLock};
use tokio::time::{interval_at, timeout, MissedTickBehavior};

use super::*;
use crate::account_gateway::{
    read_held_access, AccountGateway, AccountGatewayError, CallerAuthorization,
    ControlAdmissionRequest, Enrollment, LocalAccountGateway, OwnerAccess, TouchMachineRequest,
    ACCOUNT_ENTITLEMENT_UNAVAILABLE_CODE, ACCOUNT_UNAVAILABLE_CODE,
};
use crate::relay_server::{home_relay_moved, RelayState};
use ferryx_account::relay_routes::{
    get_route, heartbeat_in, verify_node_token, verify_route_epoch, NodeLoad, RelayNodeRecord,
    RouteError,
};
use ferryx_account::service::{bearer, parse_json, ApiError};
use ferryx_account::store::store_sqlite::{lease_read, READ_ONLY_ERROR_CODE};
use ferryx_account::store::{random_token, token_hash};
use ferryx_foundation::util::now_secs;

const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
/// A node that made no request for this long holds nothing any more.
pub(super) const NODE_SILENCE_LIMIT: Duration = Duration::from_secs(45);

pub(super) fn node_silence_limit() -> Duration {
    static LIMIT: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();
    *LIMIT.get_or_init(|| {
        super::node::env_duration_secs("FERRYX_RELAY_NODE_SILENCE_SECS", NODE_SILENCE_LIMIT)
    })
}
/// How long a node may serve an account session's answer without asking again. A session stays
/// watched for that long even when a snapshot sent meanwhile does not list it yet.
const SESSION_ANSWER_TTL: Duration = Duration::from_secs(60);
/// Frames one stream may be behind before the node has to resync.
const MAX_UNSENT_FRAMES: usize = 1024;
/// Nodes send only pings on the stream.
const MAX_INBOUND_FRAME_BYTES: usize = 4096;
const STREAM_SEND_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy)]
pub(crate) struct StreamTiming {
    /// How often control compares its store with what the node was told.
    pub(crate) refresh: Duration,
    pub(crate) alive: Duration,
    /// Silence from the node that ends the stream.
    pub(crate) idle: Duration,
}

impl StreamTiming {
    pub(crate) const DEFAULT: Self = Self {
        refresh: Duration::from_secs(5),
        alive: Duration::from_secs(15),
        idle: Duration::from_secs(60),
    };
}

/// What control remembers about its nodes. In memory: after a restart every node reconnects its
/// stream and sends a snapshot.
pub(crate) struct NodeHub {
    feed_id: String,
    nodes: Mutex<HashMap<String, Arc<NodeLink>>>,
}

struct NodeLink {
    /// Held exclusively while standings are read and told, and shared by admissions, so a
    /// higher revision never carries older data.
    turn: RwLock<()>,
    /// Asks the open stream to compare right now.
    wake: Notify,
    view: Mutex<NodeView>,
}

struct NodeView {
    last_request: Instant,
    /// The last heartbeat that reached this process, whether or not the store took it.
    last_heartbeat: Option<tokio::time::Instant>,
    /// Open relay sessions as of that heartbeat.
    open_sessions: Option<u64>,
    revision: u64,
    state: Option<NodeState>,
    machines: HashMap<String, Held>,
    /// Hashes of the account sessions the node may hold an answer for, with when that began.
    sessions: HashMap<String, Instant>,
    /// Held machines whose owner was found stopped since the last comparison.
    recheck: HashSet<String>,
    stream: Option<mpsc::Sender<NodeEvent>>,
}

struct Held {
    channel_generation: Option<u64>,
    /// The route epoch the node admitted the machine under.
    route_epoch: u64,
    /// What the node was last told.
    standing: MachineStanding,
}

impl NodeHub {
    pub(crate) fn new() -> Self {
        Self {
            feed_id: random_token(),
            nodes: Mutex::new(HashMap::new()),
        }
    }

    fn link(&self, node_id: &str) -> Arc<NodeLink> {
        let mut nodes = self.nodes.lock();
        let link = nodes.entry(node_id.to_string()).or_insert_with(|| {
            Arc::new(NodeLink {
                turn: RwLock::new(()),
                wake: Notify::new(),
                view: Mutex::new(NodeView {
                    last_request: Instant::now(),
                    last_heartbeat: None,
                    open_sessions: None,
                    revision: 0,
                    state: None,
                    machines: HashMap::new(),
                    sessions: HashMap::new(),
                    recheck: HashSet::new(),
                    stream: None,
                }),
            })
        });
        Arc::clone(link)
    }

    fn links(&self) -> Vec<Arc<NodeLink>> {
        self.nodes.lock().values().cloned().collect()
    }

    /// Every machine a node that still talks to control holds a channel or a session of.
    pub(crate) fn held_machines(&self) -> Vec<String> {
        let silence_limit = node_silence_limit();
        let mut machines = Vec::new();
        for link in self.links() {
            let view = link.view.lock();
            if view.last_request.elapsed() < silence_limit {
                machines.extend(view.machines.keys().cloned());
            }
        }
        machines
    }

    /// The node that holds `machine_id`'s control channel and still talks to control, with the
    /// route epoch it admitted the machine under. The newest when a move left two.
    pub(crate) fn admitted(&self, machine_id: &str) -> Option<(String, u64)> {
        let silence_limit = node_silence_limit();
        self.nodes
            .lock()
            .iter()
            .filter_map(|(node_id, link)| {
                let view = link.view.lock();
                let held = view.machines.get(machine_id)?;
                let live = held.channel_generation.is_some()
                    && view.last_request.elapsed() < silence_limit;
                live.then(|| (node_id.clone(), held.route_epoch))
            })
            .max_by_key(|(_, route_epoch)| *route_epoch)
    }

    pub(super) fn held_by(&self, node_id: &str) -> Vec<String> {
        let link = self.link(node_id);
        let view = link.view.lock();
        view.machines.keys().cloned().collect()
    }

    /// The load of every node that talks to control. Control's own is not in it.
    pub(crate) fn loads(&self) -> HashMap<String, NodeLoad> {
        let silence_limit = node_silence_limit();
        self.nodes
            .lock()
            .iter()
            .filter_map(|(node_id, link)| {
                let view = link.view.lock();
                view.last_heartbeat?;
                let machines = view
                    .machines
                    .values()
                    .filter(|held| held.channel_generation.is_some())
                    .count() as u64;
                let load = NodeLoad {
                    machines,
                    sessions: view.open_sessions,
                };
                (view.last_request.elapsed() < silence_limit).then(|| (node_id.clone(), load))
            })
            .collect()
    }

    pub(super) fn last_heartbeat(&self, node_id: &str) -> Option<tokio::time::Instant> {
        self.link(node_id).view.lock().last_heartbeat
    }

    /// Makes every open stream compare now, because an enrollment has just ended.
    pub(crate) fn refresh_now(&self) {
        for link in self.links() {
            link.wake.notify_one();
        }
    }

    /// Tells the nodes that hold one of `machines`, whose owners were found stopped.
    pub(crate) fn announce_suspension(&self, machines: &HashSet<String>) {
        for link in self.links() {
            let mut view = link.view.lock();
            let news: Vec<String> = view
                .machines
                .iter()
                .filter(|(machine_id, held)| {
                    machines.contains(*machine_id)
                        && !matches!(held.standing.access, MachineAccess::Suspended(_))
                })
                .map(|(machine_id, _)| machine_id.clone())
                .collect();
            if !news.is_empty() {
                view.recheck.extend(news);
                link.wake.notify_one();
            }
        }
    }
}

impl NodeView {
    /// Sends a change under the next revision, if a stream is open.
    fn tell(&mut self, event: impl FnOnce(u64) -> NodeEvent) {
        self.revision += 1;
        let event = event(self.revision);
        self.send(event);
    }

    fn send(&mut self, event: NodeEvent) {
        // A stream that is too far behind is dropped; its task then asks for a resync.
        if self
            .stream
            .as_ref()
            .is_some_and(|stream| stream.try_send(event).is_err())
        {
            self.stream = None;
        }
    }
}

/// The node a request was authenticated as. Holds the token, so an open stream can check it again.
#[derive(Clone)]
struct NodeIdentity {
    node_id: String,
    token: String,
}

enum NodeError {
    /// The token is missing, unknown or revoked.
    Unauthorized,
    ContractUnsupported,
    Malformed(Box<ApiError>),
    Account(AccountGatewayError),
}

impl From<AccountGatewayError> for NodeError {
    fn from(error: AccountGatewayError) -> Self {
        NodeError::Account(error)
    }
}

impl NodeError {
    /// The refusal for a caller who has not shown a right to the machine: only the code tells it
    /// to ask the canonical relay.
    fn without_details(mut self) -> Self {
        if let NodeError::Account(AccountGatewayError::Refused(refusal)) = &mut self {
            refusal.details = None;
        }
        self
    }
}

impl From<RouteError> for NodeError {
    fn from(error: RouteError) -> Self {
        match error {
            RouteError::UnauthorizedNode
            | RouteError::InvalidNodeId(_)
            | RouteError::UnknownNode(_)
            | RouteError::NodeRevoked(_) => NodeError::Unauthorized,
            error => {
                NodeError::Account(AccountGatewayError::Refused(error.into_api_error().into()))
            }
        }
    }
}

impl IntoResponse for NodeError {
    fn into_response(self) -> Response {
        match self {
            NodeError::Unauthorized => AccountRefusal::new(
                StatusCode::UNAUTHORIZED,
                NODE_UNAUTHORIZED,
                "unknown node or invalid node token",
            )
            .into_response(),
            NodeError::ContractUnsupported => AccountRefusal::new(
                StatusCode::CONFLICT,
                NODE_CONTRACT_UNSUPPORTED,
                "this control relay does not serve the node's contract version",
            )
            .with_details(serde_json::json!({ "supported": SUPPORTED_NODE_CONTRACTS }))
            .into_response(),
            NodeError::Malformed(error) => error.into_response(),
            NodeError::Account(AccountGatewayError::Refused(refusal)) if refusal.status < 500 => {
                Json(NodeAnswer::<()>::Refused(refusal)).into_response()
            }
            // An account outage in the relay's own wording (a 5xx refusal) or a typed one. The
            // message can name files of this host, so only the code leaves it.
            NodeError::Account(error) => {
                tracing::error!(%error, "could not answer a data node");
                let code = match error.code() {
                    code @ (ACCOUNT_ENTITLEMENT_UNAVAILABLE_CODE | READ_ONLY_ERROR_CODE) => code,
                    _ => ACCOUNT_UNAVAILABLE_CODE,
                };
                AccountRefusal::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    code,
                    "the account service gave no answer",
                )
                .into_response()
            }
        }
    }
}

type NodeResult<T> = Result<Json<NodeAnswer<T>>, NodeError>;

fn answer<T: Serialize>(value: T) -> NodeResult<T> {
    Ok(Json(NodeAnswer::Ok(value)))
}

async fn parse<T: for<'de> serde::Deserialize<'de>>(body: Bytes) -> Result<T, NodeError> {
    parse_json(body)
        .await
        .map_err(|error| NodeError::Malformed(Box::new(error)))
}

async fn blocking<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T, NodeError> + Send + 'static,
) -> Result<T, NodeError> {
    ferryx_foundation::blocking::run_blocking(move || Ok(operation()))
        .await
        .map_err(|error| AccountGatewayError::unavailable(error.to_string()))?
}

/// Several reads that see one state of the store.
fn read_transaction(conn: &Connection) -> Result<Transaction<'_>, RouteError> {
    conn.unchecked_transaction()
        .map_err(|error| RouteError::Store(format!("Failed to begin a node read: {error}")))
}

fn standing(
    machine_id: String,
    held_under: Option<String>,
    enrollment: Option<&Enrollment>,
    owners: &HashMap<String, OwnerAccess>,
    route: Option<MachineRouteRecord>,
) -> MachineStanding {
    let enrollment_id = enrollment.map(|enrollment| enrollment.enrollment_id.clone());
    if held_under.is_some() && held_under != enrollment_id {
        return MachineStanding {
            machine_id,
            enrollment_id: None,
            access: MachineAccess::Revoked,
            route,
        };
    }
    let access = match enrollment.map(|enrollment| &owners[&enrollment.owner_user_id]) {
        Some(Err(refusal)) => MachineAccess::Suspended(refusal.clone()),
        Some(Ok(ends_in_secs)) => MachineAccess::Allowed {
            ends_in_secs: *ends_in_secs,
        },
        // Never enrolled with the account: outside billing.
        None => MachineAccess::Allowed { ends_in_secs: None },
    };
    MachineStanding {
        machine_id,
        enrollment_id,
        access,
        route,
    }
}

/// Whether `now` says something the node was not told. The remaining time runs down by itself and
/// is renewed by snapshots, so it is not news.
fn is_news(told: &MachineStanding, now: &MachineStanding) -> bool {
    use std::mem::discriminant;
    told.enrollment_id != now.enrollment_id
        || told.route != now.route
        || discriminant(&told.access) != discriminant(&now.access)
}

#[derive(Clone)]
struct NodeApi {
    relay: RelayState,
    gateway: Arc<LocalAccountGateway>,
    data_dir: PathBuf,
    timing: StreamTiming,
}

/// The internal API over `gateway`, which must be the one `relay` itself uses: a second gateway
/// over the same account would split the supervisor lease contacts.
pub(crate) fn router(
    relay: RelayState,
    gateway: Arc<LocalAccountGateway>,
    data_dir: PathBuf,
    timing: StreamTiming,
) -> Router {
    let api = NodeApi {
        relay,
        gateway,
        data_dir,
        timing,
    };
    Router::new()
        .route("/internal/node/v1/authorize", post(authorize))
        .route("/internal/node/v1/admit", post(admit))
        .route("/internal/node/v1/touch", post(touch))
        .route("/internal/node/v1/heartbeat", post(heartbeat))
        .route("/internal/node/v1/snapshot", post(snapshot))
        .route("/internal/node/v1/events", get(events))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .route_layer(axum::middleware::from_fn_with_state(
            api.clone(),
            authenticate,
        ))
        .with_state(api)
}

/// The contract version the node sent, if it is one of `served`.
fn served_contract(headers: &HeaderMap, served: &[u32]) -> Option<u32> {
    let sent = headers.get(NODE_CONTRACT_HEADER)?.to_str().ok()?;
    let sent = sent.parse().ok()?;
    served.contains(&sent).then_some(sent)
}

/// Checks the token and the contract version before a handler sees the request. The answer has the
/// version of the request, because a node takes no other.
async fn authenticate(State(api): State<NodeApi>, mut request: Request, next: Next) -> Response {
    let contract = served_contract(request.headers(), SUPPORTED_NODE_CONTRACTS)
        .unwrap_or(NODE_CONTRACT_VERSION);
    let mut response = match api.identify(request.headers()).await {
        Ok(node) => {
            request.extensions_mut().insert(node);
            next.run(request).await
        }
        Err(error) => error.into_response(),
    };
    response
        .headers_mut()
        .insert(NODE_CONTRACT_HEADER, HeaderValue::from(contract));
    response
}

async fn authorize(
    State(api): State<NodeApi>,
    Extension(node): Extension<NodeIdentity>,
    body: Bytes,
) -> NodeResult<AuthorizeAnswer> {
    match parse(body).await? {
        AuthorizeRequest::Caller(request) => {
            let machine_id = request.machine_id.clone();
            let session = token_hash(request.bearer.as_deref().unwrap_or_default().trim());
            let (caller, ends_in_secs) = api.gateway.authorize_node_caller(request).await?;
            // The route is told only after that: a refusal names the machine's home.
            let routed = api.routed_here(&node, &machine_id, None).await;
            answer(match caller {
                CallerAuthorization::Session(caller) => {
                    routed?;
                    let link = api.link(&node);
                    link.view.lock().sessions.insert(session, Instant::now());
                    AuthorizeAnswer::Session {
                        user_id: caller.user_id,
                        ends_in_secs,
                    }
                }
                // Perhaps a device token, which only the machine can judge.
                CallerAuthorization::NotASession(refusal) => {
                    routed.map_err(NodeError::without_details)?;
                    AuthorizeAnswer::NotASession(refusal)
                }
            })
        }
        AuthorizeRequest::Machine(request) => {
            api.routed_here(&node, &request.machine_id, None).await?;
            answer(AuthorizeAnswer::MachineAllowed {
                ends_in_secs: api.gateway.check_node_machine(request).await?,
            })
        }
    }
}

async fn admit(
    State(api): State<NodeApi>,
    Extension(node): Extension<NodeIdentity>,
    body: Bytes,
) -> NodeResult<AdmitAnswer> {
    let request: AdmitRequest = parse(body).await?;
    let link = api.link(&node);
    let _turn = link.turn.read().await;
    let admission = api
        .gateway
        .admit_node_machine(ControlAdmissionRequest {
            machine_id: request.machine_id.clone(),
            public_key: request.public_key.clone(),
            route_epoch: None,
        })
        .await?;
    // The same rule as control's own admission, except that a node never creates the binding.
    let is_enrolled = admission.enrollment_id.is_some();
    let bound_key = api
        .relay
        .bound_machine_key(&request.machine_id, is_enrolled);
    let refusal = match bound_key {
        Some(key) if key != request.public_key => Some(AccountRefusal::new(
            StatusCode::CONFLICT,
            MACHINE_ID_CLAIMED,
            "the machine id is bound to another public key",
        )),
        None if !is_enrolled => Some(AccountRefusal::new(
            StatusCode::FORBIDDEN,
            MACHINE_KEY_UNBOUND,
            "the machine has to connect to the control relay first",
        )),
        _ => None,
    };
    if let Some(refusal) = refusal {
        return Err(AccountGatewayError::Refused(refusal).into());
    }
    let route = api
        .routed_here(&node, &request.machine_id, Some(request.route_epoch))
        .await?;
    let held = Held {
        channel_generation: Some(request.channel_generation),
        // The daemon can present a later epoch, after control went back to an older database.
        route_epoch: route.route_epoch,
        standing: MachineStanding {
            machine_id: request.machine_id.clone(),
            enrollment_id: admission.enrollment_id.clone(),
            access: MachineAccess::Allowed {
                ends_in_secs: admission.ends_in_secs,
            },
            route: Some(route.clone()),
        },
    };
    {
        let mut view = link.view.lock();
        // An admission its daemon gave up can end after the next one.
        let is_latest = view
            .machines
            .get(&request.machine_id)
            .is_none_or(|known| known.channel_generation <= held.channel_generation);
        if is_latest {
            view.machines.insert(request.machine_id, held);
        }
    }
    answer(AdmitAnswer {
        public_key: request.public_key,
        enrollment_id: admission.enrollment_id,
        ends_in_secs: admission.ends_in_secs,
        route,
    })
}

async fn touch(
    State(api): State<NodeApi>,
    Extension(node): Extension<NodeIdentity>,
    body: Bytes,
) -> NodeResult<()> {
    let request: TouchMachineRequest = parse(body).await?;
    api.routed_here(&node, &request.machine_id, None).await?;
    api.gateway.touch_machine_last_seen(request).await?;
    answer(())
}

async fn heartbeat(
    State(api): State<NodeApi>,
    Extension(node): Extension<NodeIdentity>,
    body: Bytes,
) -> NodeResult<HeartbeatAnswer> {
    let request: HeartbeatRequest = parse(body).await?;
    {
        let link = api.link(&node);
        let _turn = link.turn.read().await;
        let mut view = link.view.lock();
        view.last_heartbeat = Some(tokio::time::Instant::now());
        view.open_sessions = request.open_sessions;
        for lost in request.lost {
            // A later admission of the same machine outlives a late loss report.
            if let Some(held) = view.machines.get_mut(&lost.machine_id).filter(|held| {
                held.channel_generation
                    .is_some_and(|generation| generation <= lost.channel_generation)
            }) {
                held.channel_generation = None;
            }
        }
    }
    let data_dir = api.data_dir.clone();
    let record = blocking(move || Ok(heartbeat_in(&data_dir, &node.node_id, now_secs())?)).await?;
    answer(HeartbeatAnswer {
        state: record.state,
        origin: Some(record.origin),
    })
}

async fn snapshot(
    State(api): State<NodeApi>,
    Extension(node): Extension<NodeIdentity>,
    body: Bytes,
) -> NodeResult<SnapshotAnswer> {
    let request: SnapshotRequest = parse(body).await?;
    let settled = request.settled;
    let link = api.link(&node);
    let _turn = link.turn.write().await;

    let now = Instant::now();
    let (mut sessions, recheck) = {
        let view = link.view.lock();
        let sessions: HashMap<String, Instant> = view
            .sessions
            .iter()
            .filter(|(_, since)| now.duration_since(**since) < SESSION_ANSWER_TTL)
            .map(|(session, since)| (session.clone(), *since))
            .collect();
        (sessions, view.recheck.clone())
    };
    for session in request.sessions {
        sessions.entry(session).or_insert(now);
    }
    let channels: HashMap<String, (Option<u64>, u64)> = request
        .machines
        .iter()
        .map(|machine| {
            let channel = (machine.channel_generation, machine.route_epoch);
            (machine.machine_id.clone(), channel)
        })
        .collect();
    let held: Vec<(String, Option<String>)> = request
        .machines
        .into_iter()
        .map(|machine| (machine.machine_id, machine.enrollment_id))
        .collect();

    let machine_ids = held.iter().map(|(id, _)| id.clone()).collect();
    let store = api
        .read_store(&node, machine_ids, sessions.keys().cloned().collect())
        .await?;
    let standings = api.standings(held, &store).await?;

    let mut view = link.view.lock();
    // Sessions granted while the store was read stay watched too.
    sessions.extend(
        std::mem::take(&mut view.sessions)
            .into_iter()
            .filter(|(_, since)| *since >= now),
    );
    for session in &store.ended_sessions {
        sessions.remove(session);
    }
    view.sessions = sessions;
    let crossed: HashMap<String, Held> = std::mem::take(&mut view.machines)
        .into_iter()
        .filter(|(_, held)| settled.is_some_and(|settled| held.channel_generation > Some(settled)))
        .collect();
    view.machines = standings
        .iter()
        .filter(|standing| standing.access != MachineAccess::Revoked)
        .map(|standing| {
            let (channel_generation, presented) = channels[&standing.machine_id];
            let stored = standing.route.as_ref().map(|route| route.route_epoch);
            let held = Held {
                channel_generation,
                // Not a later one than control's own, as in `admit`.
                route_epoch: stored.map_or(presented, |stored| stored.min(presented)),
                standing: standing.clone(),
            };
            (standing.machine_id.clone(), held)
        })
        .collect();
    view.machines.extend(crossed);
    // A machine reported while billing was read may have got the older answer.
    view.recheck
        .retain(|machine_id| !recheck.contains(machine_id));
    view.state = Some(store.node.state);
    answer(SnapshotAnswer {
        feed_id: api.relay.nodes().feed_id.clone(),
        revision: view.revision,
        state: store.node.state,
        machines: standings,
        revoked_sessions: store.ended_sessions,
    })
}

async fn events(
    State(api): State<NodeApi>,
    Extension(node): Extension<NodeIdentity>,
    upgrade: WebSocketUpgrade,
) -> Response {
    upgrade
        .max_message_size(MAX_INBOUND_FRAME_BYTES)
        .max_frame_size(MAX_INBOUND_FRAME_BYTES)
        .read_buffer_size(MAX_INBOUND_FRAME_BYTES)
        .on_upgrade(move |socket| async move { api.stream_events(node, socket).await })
}

/// Fetches routes only for the requested `machine_ids` via primary-key lookups instead of
/// scanning and sorting the cluster-wide `machine_routes` table on every 5s refresh / 30s snapshot.
pub(super) fn read_routes_for_machines(
    conn: &Connection,
    machine_ids: &HashSet<String>,
) -> Result<HashMap<String, MachineRouteRecord>, RouteError> {
    if machine_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let mut stmt = conn
        .prepare_cached(
            "SELECT mr.machine_id, mr.node_id, mr.route_epoch, mr.updated_at, \
             CASE WHEN mr.node_id = 'node-0' THEN NULL ELSE rn.origin END \
             FROM machine_routes mr \
             LEFT JOIN relay_nodes rn ON mr.node_id = rn.node_id \
             WHERE mr.machine_id = ?1",
        )
        .map_err(|error| RouteError::Store(format!("Failed to prepare route lookup: {error}")))?;
    let mut routes = HashMap::with_capacity(machine_ids.len());
    for machine_id in machine_ids {
        let route = stmt
            .query_row(params![machine_id], |row| {
                Ok(MachineRouteRecord {
                    machine_id: row.get(0)?,
                    node_id: row.get(1)?,
                    route_epoch: row.get::<_, i64>(2)?.max(0) as u64,
                    updated_at: row.get::<_, i64>(3)?.max(0) as u64,
                    node_origin: row.get(4)?,
                })
            })
            .optional()
            .map_err(|error| {
                RouteError::Store(format!("Failed to query machine_routes: {error}"))
            })?;
        if let Some(route) = route {
            routes.insert(route.machine_id.clone(), route);
        }
    }
    Ok(routes)
}

/// Control's store as one consistent read, for one node.
struct StoreRead {
    node: RelayNodeRecord,
    routes: HashMap<String, MachineRouteRecord>,
    enrollments: HashMap<String, Enrollment>,
    /// The asked sessions that were signed out or expired.
    ended_sessions: Vec<String>,
}

impl NodeApi {
    fn link(&self, node: &NodeIdentity) -> Arc<NodeLink> {
        self.relay.nodes().link(&node.node_id)
    }

    async fn identify(&self, headers: &HeaderMap) -> Result<NodeIdentity, NodeError> {
        let node_id = headers
            .get(NODE_ID_HEADER)
            .and_then(|value| value.to_str().ok());
        let (Some(node_id), Some(token)) = (node_id, bearer(headers)) else {
            return Err(NodeError::Unauthorized);
        };
        let node = NodeIdentity {
            node_id: node_id.to_string(),
            token,
        };
        let (data_dir, checked) = (self.data_dir.clone(), node.clone());
        blocking(move || {
            Ok(lease_read(&data_dir, |conn| {
                verify_node_token(conn, &checked.node_id, &checked.token)
            })?)
        })
        .await?;
        if served_contract(headers, SUPPORTED_NODE_CONTRACTS).is_none() {
            return Err(NodeError::ContractUnsupported);
        }
        self.link(&node).view.lock().last_request = Instant::now();
        Ok(node)
    }

    /// The machine's route, when it leads to `node` and is not newer than `epoch`.
    async fn routed_here(
        &self,
        node: &NodeIdentity,
        machine_id: &str,
        epoch: Option<u64>,
    ) -> Result<MachineRouteRecord, NodeError> {
        let data_dir = self.data_dir.clone();
        let (node_id, machine_id) = (node.node_id.clone(), machine_id.to_string());
        let control_origin = self.relay.control_origin();
        blocking(move || {
            let (route, checked) = lease_read(&data_dir, |conn| {
                let read = read_transaction(conn)?;
                let route = get_route(&read, &machine_id)?;
                let epoch = epoch.unwrap_or(u64::MAX);
                let checked = verify_route_epoch(&read, &machine_id, &node_id, epoch);
                Ok::<_, RouteError>((route, checked))
            })?;
            let refused = match (checked, route) {
                (Ok(()), Some(route)) => return Ok(route),
                (
                    Err(RouteError::WrongNode {
                        presented_node_id, ..
                    }),
                    route,
                ) => {
                    let mut refusal = home_relay_moved(route.as_ref(), control_origin.as_deref());
                    if let Some(details) = refusal.details.as_mut() {
                        details["presentedNodeId"] = presented_node_id.into();
                    }
                    refusal
                }
                (Err(error), _) => return Err(error.into()),
                // Only `node-0` passes without a stored route, and no token is issued for it.
                (Ok(()), None) => return Err(NodeError::Unauthorized),
            };
            Err(AccountGatewayError::Refused(refused).into())
        })
        .await
    }

    async fn read_store(
        &self,
        node: &NodeIdentity,
        machine_ids: HashSet<String>,
        sessions: Vec<String>,
    ) -> Result<StoreRead, NodeError> {
        let (data_dir, node) = (self.data_dir.clone(), node.clone());
        blocking(move || {
            Ok(lease_read(&data_dir, |conn| {
                let read = read_transaction(conn)?;
                let node = verify_node_token(&read, &node.node_id, &node.token)?;
                let routes = read_routes_for_machines(&read, &machine_ids)?;
                let (enrollments, ended_sessions) = read_held_access(&read, machine_ids, sessions)?;
                Ok::<_, RouteError>(StoreRead {
                    node,
                    routes,
                    enrollments,
                    ended_sessions,
                })
            })?)
        })
        .await
    }

    /// What to say about each machine, given the enrollment the node holds it under.
    async fn standings(
        &self,
        held: Vec<(String, Option<String>)>,
        store: &StoreRead,
    ) -> Result<Vec<MachineStanding>, NodeError> {
        let owners = held
            .iter()
            .filter_map(|(machine_id, _)| store.enrollments.get(machine_id))
            .map(|enrollment| enrollment.owner_user_id.clone())
            .collect();
        let owners = self.gateway.owner_access(owners).await?;
        Ok(held
            .into_iter()
            .map(|(machine_id, held_under)| {
                let enrollment = store.enrollments.get(&machine_id);
                let route = store.routes.get(&machine_id).cloned();
                standing(machine_id, held_under, enrollment, &owners, route)
            })
            .collect())
    }

    /// Compares the store with what the node was told and tells it what changed. Billing is
    /// evaluated only for machines that changed or whose owner the suspension sweep reported;
    /// snapshots evaluate it for all of them.
    async fn refresh(&self, node: &NodeIdentity) -> Result<(), NodeError> {
        let link = self.link(node);
        let _turn = link.turn.write().await;
        let (told, sessions, recheck) = {
            let view = link.view.lock();
            let told: Vec<MachineStanding> = view
                .machines
                .values()
                .map(|held| held.standing.clone())
                .collect();
            let sessions: Vec<String> = view.sessions.keys().cloned().collect();
            (told, sessions, view.recheck.clone())
        };
        let machine_ids = told.iter().map(|told| told.machine_id.clone()).collect();
        let store = self.read_store(node, machine_ids, sessions).await?;
        let changed = told
            .into_iter()
            .filter(|told| {
                let enrollment = store.enrollments.get(&told.machine_id);
                recheck.contains(&told.machine_id)
                    || store.routes.get(&told.machine_id) != told.route.as_ref()
                    || enrollment.map(|e| &e.enrollment_id) != told.enrollment_id.as_ref()
            })
            .map(|told| (told.machine_id, told.enrollment_id))
            .collect();
        let standings = self.standings(changed, &store).await?;

        let mut view = link.view.lock();
        for standing in standings {
            let Some(held) = view.machines.get_mut(&standing.machine_id) else {
                continue;
            };
            let news = is_news(&held.standing, &standing);
            held.standing = standing.clone();
            if standing.access == MachineAccess::Revoked {
                view.machines.remove(&standing.machine_id);
            }
            if news {
                view.tell(|revision| NodeEvent::Machine { revision, standing });
            }
        }
        view.recheck
            .retain(|machine_id| !recheck.contains(machine_id));
        for session in store.ended_sessions {
            if view.sessions.remove(&session).is_some() {
                view.tell(|revision| NodeEvent::SessionRevoked { revision, session });
            }
        }
        let state = store.node.state;
        // Before its first snapshot the node knows no state that could have changed.
        if view.state.replace(state).is_some_and(|told| told != state) {
            view.tell(|revision| NodeEvent::NodeState { revision, state });
        }
        Ok(())
    }

    async fn stream_events(&self, node: NodeIdentity, mut socket: WebSocket) {
        let link = self.link(&node);
        let (stream, mut frames) = mpsc::channel(MAX_UNSENT_FRAMES);
        {
            // Only the view holds the sender, so a newer stream or an overflow ends this one.
            let mut view = link.view.lock();
            view.stream = Some(stream);
            let revision = view.revision;
            view.send(NodeEvent::Hello {
                feed_id: self.relay.nodes().feed_id.clone(),
                revision,
            });
        }

        let start = tokio::time::Instant::now();
        let mut refresh = interval_at(start, self.timing.refresh);
        refresh.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut alive = interval_at(start + self.timing.alive, self.timing.alive);
        alive.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut idle_at = start + self.timing.idle;

        let reason = loop {
            tokio::select! {
                frame = frames.recv() => {
                    let Some(frame) = frame else {
                        break NODE_RESYNC_REQUIRED;
                    };
                    let text = serde_json::to_string(&frame).expect("node events serialize");
                    let sent = timeout(STREAM_SEND_TIMEOUT, socket.send(Message::Text(text.into())));
                    if !matches!(sent.await, Ok(Ok(()))) {
                        return;
                    }
                    continue;
                }
                message = socket.recv() => {
                    match message {
                        None | Some(Err(_)) | Some(Ok(Message::Close(_))) => return,
                        Some(Ok(_)) => idle_at = tokio::time::Instant::now() + self.timing.idle,
                    }
                    continue;
                }
                _ = alive.tick() => {
                    let mut view = link.view.lock();
                    let revision = view.revision;
                    view.send(NodeEvent::Alive { revision });
                    continue;
                }
                _ = tokio::time::sleep_until(idle_at) => break NODE_STREAM_IDLE,
                _ = refresh.tick() => {}
                _ = link.wake.notified() => {}
            }
            match self.refresh(&node).await {
                Ok(()) => {}
                // The store gave no answer: nothing is known to have changed. The next tick retries.
                Err(NodeError::Account(error)) => {
                    tracing::error!(node_id = %node.node_id, %error, "could not refresh a data node");
                }
                Err(_) => break NODE_UNAUTHORIZED,
            }
        };
        let close = Message::Close(Some(CloseFrame {
            code: close_code::POLICY,
            reason: reason.into(),
        }));
        let _ = timeout(STREAM_SEND_TIMEOUT, socket.send(close)).await;
    }
}

#[cfg(test)]
#[path = "control_tests.rs"]
pub(super) mod tests;
