//! Thin re-export of [`ferryx_hub_runtime::hub_runtime`] plus the `DaemonServer` /
//! `ferryx_account` / `ferryx_relay`-coupled hub runtime test suites.

pub use ferryx_hub_runtime::hub_runtime::*;

pub mod chat_dispatch;
pub mod chat_events;
pub mod chat_tokens;

#[cfg(test)]
#[allow(unused_imports)]
use {
    crate::agent_control::{AgentControlOp, AgentControlState},
    crate::daemon::client::DaemonClient,
    crate::daemon::protocol::{DaemonRequest, DaemonResponse},
    crate::daemon::server::DaemonServer,
    crate::remote::reference_chat::types::{ReferencePart, ReferencePromptAnswer, ReferenceTurn},
    crate::remote::state::RemoteGatewayState,
    async_trait::async_trait,
    ferryx_hub::agent_control::{AgentControl, AgentOp, TaskLauncher},
    ferryx_hub::running_bot::BotSlot,
    ferryx_hub::sessions::watch::Observation,
    ferryx_hub::{Hub, HubConfig, HubError},
    ferryx_hub_runtime::HubDaemonHost,
    serde_json::{json, Value},
    std::sync::Arc,
};

mod bridge;
mod checkpoint;
mod cli;
mod control;
mod control_socket;
mod cron;
mod engine_api;
mod generation;
mod lease;
mod lifecycle;
mod mcp;
mod observer;
mod panel;

pub use bridge::*;
pub use checkpoint::*;
pub use cli::*;
pub use control::*;
pub use engine_api::*;
pub use lease::*;
pub use lifecycle::*;
pub use mcp::*;
pub use panel::*;

pub(crate) use observer::*;

pub(crate) use cron::{hand_over_cron, settle_cron_before_exit};

use control_socket::*;
use cron::*;
use generation::*;

/// Capability a daemon advertises once it serves `DaemonRequest::SupervisorSetup`.
pub const SUPERVISOR_SETUP_CAPABILITY: &str = "supervisorSetupV1";

pub(crate) mod lane_launch;
mod paired_lane;
pub(crate) mod panel_autonomy;

#[cfg(all(test, unix))]
#[path = "hub_runtime/replay_bridge_tests.rs"]
mod replay_bridge_tests;

struct DaemonBridge {
    client: DaemonClient,
    /// The in-process gateway, when the bridge runs inside the daemon. A confirmed send needs
    /// it to watch the observer log; without it a send counts as started once accepted.
    gateway: Option<Arc<crate::remote::RemoteGatewayState>>,
    /// The hub generation whose supervisor dispatches this bridge delivers
    /// ([`DaemonBridge::for_generation`]); `None` outside one.
    generation: Option<BridgeGeneration>,
}

/// What a generation's bridge checks before it sends a supervisor dispatch: the generation's
/// typing-fence revocations (a local pane) and the hub store the claim is re-read from right
/// before a paired host is sent to.
#[derive(Clone)]
struct BridgeGeneration {
    revocations: Arc<ferryx_hub::supervisor::delivery::Revocations>,
    pool: ferryx_hub::goals::SqlitePool,
}

/// One `ferryx hub cron run-now` request.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RunNow {
    job: String,
    json: bool,
    /// Recorded on the run's `cron_runs.started_by`: `run-now` unless the caller names itself
    /// (a cron goal's verifier passes `verifier:<goal_id>`).
    started_by: String,
}

/// A [`TaskRegistry`](ferryx_hub::lifecycle::TaskRegistry) of this test thread, as [`hub_slot!`]
/// scopes the hub's other state: a test neither counts nor ends the tasks of one beside it.
#[cfg(test)]
struct ThreadTasks(fn() -> &'static ferryx_hub::lifecycle::TaskRegistry);

#[cfg(test)]
impl std::ops::Deref for ThreadTasks {
    type Target = ferryx_hub::lifecycle::TaskRegistry;

    fn deref(&self) -> &Self::Target {
        (self.0)()
    }
}

/// Declares a process-wide task registry, one per thread under `cfg(test)`.
macro_rules! hub_tasks {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[cfg(not(test))]
        static $name: ferryx_hub::lifecycle::TaskRegistry = ferryx_hub::lifecycle::TaskRegistry::new();
        $(#[$meta])*
        #[cfg(test)]
        static $name: ThreadTasks = ThreadTasks(|| {
            thread_local! {
                static TASKS: &'static ferryx_hub::lifecycle::TaskRegistry = Box::leak(Box::default());
            }
            TASKS.with(|tasks| *tasks)
        });
    };
}

hub_tasks! {
    /// Every hub task in this daemon: the generation (Slack, cron, HTTP, watchers) and the control
    /// listener. A handover commit retires it from a synchronous callback.
    HUB_TASKS
}

hub_tasks! {
    /// The tasks an open hub runs besides its generation and the control listener: the checkpoint
    /// publisher and the lease client's followers. Aborted when the hub parks again.
    BOOT_TASKS
}

hub_tasks! {
    /// The lease client itself, apart from [`BOOT_TASKS`]: a bot switch ends the followers first
    /// and the client only after it sent the release.
    LEASE_CLIENT
}

hub_tasks! {
    /// The scheduler and cron sockets of the open hub: restarted on the new pool when a promotion
    /// swaps an imported database in, aborted when the hub parks, retired at a handover commit.
    CRON_TASKS
}

/// The opened hub and its running generation, for the desktop's Supervisor view.
type SupervisorView = (Arc<Hub>, Arc<tokio::sync::Mutex<Option<Generation>>>);

/// A swappable process-wide value. Under `cfg(test)` each test thread has its own, so tests
/// drive the product's accessors without sharing state with tests running beside them.
#[cfg(not(test))]
type Slot<T> = std::sync::RwLock<Option<T>>;
#[cfg(test)]
type Slot<T> = std::thread::LocalKey<std::cell::RefCell<Option<T>>>;

#[cfg(not(test))]
fn slot_get<T: Clone>(slot: &'static Slot<T>) -> Option<T> {
    slot.read().unwrap_or_else(|e| e.into_inner()).clone()
}

#[cfg(not(test))]
fn slot_set<T>(slot: &'static Slot<T>, value: Option<T>) {
    *slot.write().unwrap_or_else(|e| e.into_inner()) = value;
}

#[cfg(test)]
fn slot_get<T: Clone + 'static>(slot: &'static Slot<T>) -> Option<T> {
    slot.with(|value| value.borrow().clone())
}

#[cfg(test)]
fn slot_set<T: 'static>(slot: &'static Slot<T>, value: Option<T>) {
    slot.with(|current| *current.borrow_mut() = value);
}

/// Declares a [`Slot`], empty until set.
macro_rules! hub_slot {
    ($(#[$meta:meta])* $name:ident: $ty:ty) => {
        $(#[$meta])*
        #[cfg(not(test))]
        static $name: Slot<$ty> = std::sync::RwLock::new(None);
        #[cfg(test)]
        thread_local! {
            $(#[$meta])*
            static $name: std::cell::RefCell<Option<$ty>> = const { std::cell::RefCell::new(None) };
        }
    };
}

hub_slot! {
    /// The lease client handle a move drives, installed with the lease gate.
    LEASE_HANDLE: crate::daemon::supervisor_lease_client::SupervisorLeaseHandle
}

hub_slot! {
    /// The lease client's stop signal (the `wanted` watch [`follow_lease`] follows), installed by
    /// [`spawn_lease_client`].
    LEASE_STOP: Arc<tokio::sync::watch::Sender<bool>>
}

hub_slot! {
    /// The opened hub and its running generation, for the desktop's Supervisor view. Swappable:
    /// a promotion that imports a staged hub database replaces the hub (see [`promote_generation`]).
    SUPERVISOR_VIEW: SupervisorView
}

hub_slot! {
    /// The autonomy service over the current hub's stores (with its recovery scheduler, session
    /// tools and paired-host fleet). Swapped with the hub: see [`panel_autonomy::install`].
    PANEL_AUTONOMY: panel_autonomy::Installed
}

/// The current hub and running slot, `None` until this daemon opened the hub.
fn supervisor_view() -> Option<SupervisorView> {
    // Read first, checked after: a switch stops hosting the bot before it swaps this slot.
    let view = slot_get(&SUPERVISOR_VIEW);
    if !admitted_is_hosted() {
        return None;
    }
    view
}

/// What a start needs besides the running slot, swapped together with [`SUPERVISOR_VIEW`].
fn supervisor_launch() -> Option<HubLaunch> {
    let launch = slot_get(&SUPERVISOR_LAUNCH);
    if !admitted_is_hosted() {
        return None;
    }
    launch
}

/// Publishes the hub and launch inputs the view, the phone and control.sock act on.
fn publish_hub(launch: &HubLaunch, running: &Arc<tokio::sync::Mutex<Option<Generation>>>) {
    slot_set(
        &SUPERVISOR_VIEW,
        Some((Arc::clone(&launch.hub), Arc::clone(running))),
    );
    slot_set(&SUPERVISOR_LAUNCH, Some(launch.clone()));
    HUB_PUBLISHED.send_replace(true);
}

/// What opening a parked hub needs: the daemon and the hub config `start` read.
#[derive(Clone)]
struct HubInputs {
    server: Arc<DaemonServer>,
    config: HubConfig,
}

hub_slot! {
    /// The pool the running scheduler uses: what a standby merges the holder's pulled job
    /// definitions into (`merge_pulled_definitions`). Cleared when the hub parks.
    CRON_POOL: ferryx_hub::goals::SqlitePool
}

hub_slot! {
    /// The holder this standby last read, when its release says nothing of the owner's stop: it
    /// neither takes this machine's stop nor passes a "resume" on ([`holder_events`]).
    OLDER_HOLDER: holder_link::Holder
}

hub_slot! {
    /// The daemon whose hub a bot switch replaces, set once `start` made it the hub's owner. Unlike
    /// [`HUB_INPUTS`] it is set even when the hosted bot's config cannot be read.
    HUB_SERVER: Arc<DaemonServer>
}

hub_slot! {
    /// Set once `start` ran: from then on a hub that is not open is parked (see [`ensure_open`]).
    HUB_INPUTS: HubInputs
}

hub_slot! {
    /// When the last attempt to open the hub failed; cleared by an open that succeeded.
    OPEN_FAILED_AT: tokio::time::Instant
}

/// Coalesces raw typing into bursts: at most one admitted note per pane per
/// `HUMAN_TYPING_WINDOW_MS`.
#[derive(Default)]
struct KeystrokeBursts {
    recorded_at: parking_lot::Mutex<std::collections::HashMap<String, u64>>,
}

hub_slot! {
    /// What a start needs besides the running slot: the hub, its config and its bridge.
    SUPERVISOR_LAUNCH: HubLaunch
}

/// The lease of a machine that needs one (enrolled, or capability latched) while no relay
/// client exists: Standby, or Provisional once [`BOOT_UNREACHABLE_AFTER`] passed and the
/// persisted provisional rule allows it. Never a holder with fence 0. Replaced by the real
/// lease client when a relay is published (see `follow_relay`).
///
/// [`BOOT_UNREACHABLE_AFTER`]: crate::daemon::supervisor_lease_client::BOOT_UNREACHABLE_AFTER
struct PendingLease {
    /// The role the provisional rule gives a boot that cannot reach the relay.
    unreachable_role: crate::daemon::supervisor_lease_role::Role,
    provisional: std::sync::atomic::AtomicBool,
    /// Set once the boot wait passed without a relay client: from then on a missing client is
    /// a fault to report, not a restore in progress.
    boot_wait_passed: std::sync::atomic::AtomicBool,
    /// Whether the remote gateway mode is not Relay (read at each status).
    relay_mode_off: Box<dyn Fn() -> bool + Send + Sync>,
    /// Why this pending lease never runs a generation (no hosted bot, or a bot that needs an
    /// account); `None` for a lease the relay will arbitrate.
    blocked: Option<(&'static str, &'static str)>,
}

/// What boot reads to decide whether this machine needs the lease: whether it is enrolled in
/// an account, the one bot it hosts, and that bot's persisted lease state.
struct BootLeaseFacts {
    enrolled: bool,
    persisted: Option<crate::daemon::supervisor_lease_role::PersistedLease>,
    hosted: HostedBot,
}

hub_slot! {
    /// The lease client this daemon runs, installed by [`start`] and rebound by [`follow_relay`].
    LEASE_GATE: Arc<dyn LeaseGate>
}

hub_slot! {
    /// The running generation's dispatcher fence gate, for the hosts it could not reach.
    FENCE_GATE: Arc<ferryx_hub::supervisor::fence_gate::FenceGate>
}

/// What the Telegram connector would run with now: whether a bot token resolves, and the
/// owner's numeric id. Both are read fresh, off the runtime threads, so `ferryx hub telegram
/// set-token` and `set-owner` apply at the next `ferryx hub start` without a daemon restart.
/// Always empty in a build without `hub-telegram`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct TelegramSetup {
    token: bool,
    owner: Option<String>,
}

/// A lease that answers only on `thread`; every other thread sees a holder.
#[cfg(test)]
struct ThreadScopedLease {
    lease: Arc<dyn LeaseGate>,
    thread: std::thread::ThreadId,
}

/// The lease client's [`crate::daemon::supervisor_lease_client::HubSwitch`]: its start/stop decisions, followed by [`follow_lease`].
struct HubLeaseSwitch {
    wanted: Arc<tokio::sync::watch::Sender<bool>>,
}

#[derive(Clone)]
struct HubLaunch {
    server: Arc<DaemonServer>,
    config: HubConfig,
    hub: Arc<Hub>,
    bridge: Arc<DaemonBridge>,
    #[cfg(any(feature = "hub-slack", feature = "hub-discord"))]
    profiles: ferryx_hub::chat::router::ProfileRouter,
    #[cfg(any(feature = "hub-slack", feature = "hub-discord"))]
    meta_session_id: String,
    /// Stored replies, the supervisor pane and the generation's tasks.
    effects: Arc<dyn GenerationEffects>,
}

struct Generation {
    tasks: Vec<tokio::task::JoinHandle<()>>,
    mhc_supervisor: Option<ferryx_hub::meta::mhc_supervisor::MhcSupervisor>,
    /// This generation's supervisor state ([`ferryx_hub::supervisor::SupervisorRuntime`]):
    /// every task above acts in it, and none of it reaches the next generation.
    supervisor: Arc<ferryx_hub::supervisor::SupervisorRuntime>,
    /// The process-wide transports this generation installed, cleared at its end only while
    /// they are still the installed ones.
    installed: Installed,
}

/// See [`Generation::installed`].
#[derive(Default)]
struct Installed {
    paired: Option<Arc<dyn ferryx_hub::paired_lane::PairedLaneHost>>,
    fence_gate: Option<Arc<ferryx_hub::supervisor::fence_gate::FenceGate>>,
    #[cfg(feature = "hub-slack")]
    slack_turns: Option<Arc<ferryx_hub::chat::slack_turn::SlackTurnConfig>>,
}

hub_slot! {
    /// The running generation's supervisor runtime, for the requests served outside its tasks
    /// (the desktop, the phone and control.sock); see [`generation_runtime`].
    SUPERVISOR_RUNTIME: Arc<ferryx_hub::supervisor::SupervisorRuntime>
}

/// Runtime state owned by one concurrently hosted supervisor bot.
pub struct BotRuntimeEntry {
    pub scope: ferryx_hub::running_bot::BotScope,
    pub http_router: Option<axum::Router>,
}

/// Registry of concurrently hosted supervisor bots keyed by [`SupervisorId`].
///
/// Holds each bot's isolated [`BotScope`] and the loopback HTTP router served in it, so
/// [`build_multiplexed_http_router`] can mount every hosted bot. A bot's lease, checkpoint and
/// generation are not kept here.
#[derive(Default)]
pub struct BotRuntimeRegistry {
    entries: parking_lot::RwLock<
        std::collections::HashMap<ferryx_hub::supervisor_home::SupervisorId, BotRuntimeEntry>,
    >,
}

impl BotRuntimeRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(
        &self,
        bot_id: ferryx_hub::supervisor_home::SupervisorId,
        entry: BotRuntimeEntry,
    ) {
        self.entries.write().insert(bot_id, entry);
    }

    pub fn scope_of(
        &self,
        bot_id: &ferryx_hub::supervisor_home::SupervisorId,
    ) -> Option<ferryx_hub::running_bot::BotScope> {
        self.entries.read().get(bot_id).map(|e| e.scope.clone())
    }

    pub fn set_http_router(
        &self,
        bot_id: &ferryx_hub::supervisor_home::SupervisorId,
        router: axum::Router,
    ) {
        if let Some(entry) = self.entries.write().get_mut(bot_id) {
            entry.http_router = Some(router);
        }
    }

    pub fn http_routers(
        &self,
    ) -> Vec<(
        ferryx_hub::supervisor_home::SupervisorId,
        ferryx_hub::running_bot::BotScope,
        axum::Router,
    )> {
        self.entries
            .read()
            .iter()
            .filter_map(|(id, entry)| {
                entry
                    .http_router
                    .as_ref()
                    .map(|router| (id.clone(), entry.scope.clone(), router.clone()))
            })
            .collect()
    }

    pub fn clear(&self) {
        self.entries.write().clear();
    }
}

/// Process-wide (or per-test-thread under `cfg(test)`) registry of active bot runtimes.
pub fn bot_runtime_registry() -> &'static BotRuntimeRegistry {
    #[cfg(not(test))]
    {
        static REGISTRY: std::sync::LazyLock<BotRuntimeRegistry> =
            std::sync::LazyLock::new(BotRuntimeRegistry::new);
        &REGISTRY
    }
    #[cfg(test)]
    {
        thread_local! {
            static REGISTRY: &'static BotRuntimeRegistry =
                Box::leak(Box::new(BotRuntimeRegistry::new()));
        }
        REGISTRY.with(|registry| *registry)
    }
}

async fn scope_bot_http_middleware(
    axum::extract::State(scope): axum::extract::State<ferryx_hub::running_bot::BotScope>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    scope.scope(next.run(request)).await
}

/// Multiplexes loopback HTTP (`127.0.0.1:9119`) by mounting `/bots/{supervisor_id}/...` routed
/// through each hosted bot's [`BotScope`] middleware while preserving root routes mapped to the
/// primary hosted bot (defaulting to `"default"`).
pub(crate) fn build_multiplexed_http_router(
    primary_bot: &ferryx_hub::supervisor_home::SupervisorId,
    primary_scope: ferryx_hub::running_bot::BotScope,
    primary_router: axum::Router,
    registry: &BotRuntimeRegistry,
) -> axum::Router {
    let scoped_primary = primary_router.layer(axum::middleware::from_fn_with_state(
        primary_scope,
        scope_bot_http_middleware,
    ));
    let mut app = scoped_primary
        .clone()
        .nest(&format!("/bots/{}", primary_bot.as_str()), scoped_primary);
    for (bot_id, scope, router) in registry.http_routers() {
        if &bot_id == primary_bot {
            continue;
        }
        let scoped = router.layer(axum::middleware::from_fn_with_state(
            scope,
            scope_bot_http_middleware,
        ));
        app = app.nest(&format!("/bots/{}", bot_id.as_str()), scoped);
    }
    app
}

/// What one agent observation settles. An idle reading without a pending prompt ends the
/// supervisor run on that pane (`pty_run`): the supervisor's completion path grades it once.
/// An idle reading after a working one also ends the legacy turn that may still run there
/// (`legacy_turn`), which is only cleared, never graded. `worked` holds the panes seen working.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Settles {
    pty_run: bool,
    legacy_turn: bool,
}

#[cfg(test)]
mod tests;
