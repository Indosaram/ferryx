//! The control relay's side of a machine's home route: what it tells the daemon on the directory
//! channel, and which home it publishes to clients.

use super::*;
use crate::account::relay_routes::{
    assign_machine, get_route, get_route_in, home_node_in, list_routes, HomeNode,
    MachineRouteRecord, RouteError, CONTROL_NODE_ID,
};
use crate::account::service::HomeRelayProbe;
use crate::account::store::store_sqlite::lease_transaction;
use crate::remote::protocol::{HomeRelay, HomeRelayFrame, HomeRelayState, HomeRoute};
use std::path::PathBuf;

/// How often an open directory channel compares the stored route with what its daemon knows.
const ROUTE_REFRESH: Duration = Duration::from_secs(10);
/// Refusal of a node that is asked for a machine it does not own.
pub(crate) const HOME_RELAY_MOVED: &str = "HOME_RELAY_MOVED";

#[derive(Clone)]
struct RouteStore {
    data_dir: PathBuf,
    /// The canonical relay's own origin, which is also `node-0`.
    control_origin: String,
    /// Off, every machine goes back to `node-0`: nothing is published or forwarded, and daemons
    /// hear only about that return.
    routing: bool,
}

/// The kill switch: `FERRYX_RELAY_HOME_ROUTING=0` on control turns home routing off.
fn home_routing_from_env() -> bool {
    !std::env::var("FERRYX_RELAY_HOME_ROUTING").is_ok_and(|value| value.trim() == "0")
}

struct StateReport {
    generation: u64,
    route_epoch: u64,
    state: HomeRelayState,
}

pub(super) struct HomeRoutes {
    /// Set only on a relay that embeds the account service.
    store: Mutex<Option<RouteStore>>,
    /// The last state each daemon reported on its present directory channel, by machine.
    reports: Mutex<HashMap<String, StateReport>>,
    refresh: Mutex<Duration>,
}

impl HomeRoutes {
    pub(super) fn new() -> Self {
        Self {
            store: Mutex::new(None),
            reports: Mutex::new(HashMap::new()),
            refresh: Mutex::new(ROUTE_REFRESH),
        }
    }

    /// Whether this relay knows machine routes, also when it only returns machines from them.
    pub(super) fn enabled(&self) -> bool {
        self.store.lock().is_some()
    }

    /// Whether the kill switch is on.
    pub(super) fn is_switched_off(&self) -> bool {
        self.store
            .lock()
            .as_ref()
            .is_some_and(|store| !store.routing)
    }
}

impl RouteStore {
    async fn blocking<T, F>(&self, operation: F) -> Result<T, RouteError>
    where
        T: Send + 'static,
        F: FnOnce(&RouteStore) -> Result<T, RouteError> + Send + 'static,
    {
        let store = self.clone();
        crate::ipc::run_blocking(move || Ok(operation(&store)))
            .await
            .unwrap_or_else(|error| Err(RouteError::Store(error.to_string())))
    }

    fn announcement(&self, route: MachineRouteRecord) -> HomeRoute {
        HomeRoute {
            node_id: route.node_id,
            origin: route
                .node_origin
                .unwrap_or_else(|| self.control_origin.clone()),
            route_epoch: route.route_epoch,
        }
    }

    /// Puts a machine that is routed to a node back on `node-0` under a new epoch.
    fn return_machine(&self, machine_id: &str) -> Result<Option<MachineRouteRecord>, RouteError> {
        // Almost every machine is there already, and this look needs no write lock.
        if !is_on_a_node(get_route_in(&self.data_dir, machine_id)?.as_ref()) {
            return Ok(None);
        }
        lease_transaction(&self.data_dir, |tx| return_machine(tx, machine_id))
    }

    fn return_every_machine(&self) -> Result<usize, RouteError> {
        lease_transaction(&self.data_dir, |tx| {
            let mut routes = list_routes(tx)?;
            routes.retain(|route| route.node_id != CONTROL_NODE_ID);
            for route in &routes {
                assign_machine(tx, &route.machine_id, CONTROL_NODE_ID, current_time_secs())?;
            }
            Ok(routes.len())
        })
    }

    /// The stored route as an open directory channel has to announce it.
    fn current(&self, machine_id: &str) -> Result<Option<MachineRouteRecord>, RouteError> {
        if !self.routing {
            // Not there any more, unless the start could not write or an operator assigned one.
            if let Some(returned) = self.return_machine(machine_id)? {
                return Ok(Some(returned));
            }
        }
        get_route_in(&self.data_dir, machine_id)
    }

    /// The route the daemon has to learn, or `None` when its saved one is control's own.
    fn settle(
        &self,
        machine_id: &str,
        saved: Option<&HomeRoute>,
    ) -> Result<Option<HomeRoute>, RouteError> {
        let agreed = match (saved, self.current(machine_id)?) {
            (None, stored) => stored.is_none_or(|stored| stored.node_id == CONTROL_NODE_ID),
            (Some(_), None) => false,
            (Some(saved), Some(stored)) => {
                saved.node_id == stored.node_id && saved.route_epoch == stored.route_epoch
            }
        };
        if agreed {
            return Ok(None);
        }
        let now = current_time_secs();
        let saved_epoch = saved.map_or(0, |saved| saved.route_epoch);
        let route = lease_transaction(&self.data_dir, |tx| {
            let stored = get_route(tx, machine_id)?;
            let wanted = stored
                .as_ref()
                .map_or(CONTROL_NODE_ID, |stored| stored.node_id.as_str());
            let route = match (assign_machine(tx, machine_id, wanted, now), &stored) {
                (Err(RouteError::NodeDraining(_)), Some(stored))
                    if stored.route_epoch > saved_epoch =>
                {
                    stored.clone()
                }
                (
                    Err(
                        RouteError::NodeDraining(_)
                        | RouteError::NodeDown(_)
                        | RouteError::NodeRevoked(_)
                        | RouteError::UnknownNode(_),
                    ),
                    _,
                ) => assign_machine(tx, machine_id, CONTROL_NODE_ID, now)?,
                (assigned, _) => assigned?,
            };
            // The daemon would refuse it, so the assignment is rolled back.
            if route.route_epoch <= saved_epoch {
                return Err(RouteError::StaleEpoch {
                    expected: saved_epoch,
                    presented: route.route_epoch,
                });
            }
            Ok(route)
        })?;
        Ok(Some(self.announcement(route)))
    }
}

fn is_on_a_node(route: Option<&MachineRouteRecord>) -> bool {
    route.is_some_and(|route| route.node_id != CONTROL_NODE_ID)
}

/// Reads the route again under the write lock, so that a newer assignment is not undone.
pub(super) fn return_machine(
    conn: &rusqlite::Connection,
    machine_id: &str,
) -> Result<Option<MachineRouteRecord>, RouteError> {
    if !is_on_a_node(get_route(conn, machine_id)?.as_ref()) {
        return Ok(None);
    }
    assign_machine(conn, machine_id, CONTROL_NODE_ID, current_time_secs()).map(Some)
}

/// A route store failure on the directory channel. The channel itself keeps working.
fn log_route_error(machine_id: &str, error: &RouteError) {
    // An account store without route tables has no routes; that is not a failure.
    if !matches!(error, RouteError::Unsupported) {
        tracing::warn!(machine_id, %error, "home route is unavailable");
    }
}

/// One directory channel whose two ends both offered `homeRelayV1`.
pub(super) struct HomeChannel {
    machine_id: String,
    generation: u64,
    store: RouteStore,
    /// The epoch the daemon has. `None` until it reported its saved route.
    known_epoch: Option<u64>,
    /// The daemon's saved route while the store failed to say whether it holds.
    unsettled: Option<HomeRoute>,
    refresh: tokio::time::Interval,
}

impl HomeChannel {
    pub(super) async fn refresh_due(channel: &mut Option<Self>) {
        match channel {
            Some(channel) => {
                channel.refresh.tick().await;
            }
            None => std::future::pending().await,
        }
    }

    /// The announcement for a route that changed since the daemon last heard of one.
    pub(super) async fn changed_route(&mut self) -> Option<HomeRelayFrame> {
        let known_epoch = self.known_epoch?;
        if let Some(saved) = self.unsettled.take() {
            return self.settle(Some(saved)).await;
        }
        let machine_id = self.machine_id.clone();
        let route = self
            .store
            .blocking(move |store| store.current(&machine_id))
            .await
            .unwrap_or_else(|error| {
                log_route_error(&self.machine_id, &error);
                None
            })
            .filter(|route| route.route_epoch > known_epoch)?;
        self.known_epoch = Some(route.route_epoch);
        Some(HomeRelayFrame::Announce(self.store.announcement(route)))
    }

    /// Compares the daemon's saved route with the stored one. When the store fails, the next
    /// refresh tries again.
    async fn settle(&mut self, saved: Option<HomeRoute>) -> Option<HomeRelayFrame> {
        let (machine_id, compared) = (self.machine_id.clone(), saved.clone());
        let settled = self
            .store
            .blocking(move |store| store.settle(&machine_id, compared.as_ref()))
            .await;
        let route = settled.unwrap_or_else(|error| {
            log_route_error(&self.machine_id, &error);
            if matches!(error, RouteError::Store(_)) {
                self.unsettled = saved;
            }
            None
        })?;
        self.known_epoch = Some(route.route_epoch);
        Some(HomeRelayFrame::Announce(route))
    }

    /// Handles the daemon's saved route or state; the answer goes back on the channel.
    async fn receive(
        &mut self,
        state: &RelayState,
        frame: HomeRelayFrame,
    ) -> Option<HomeRelayFrame> {
        match frame {
            HomeRelayFrame::SavedRoute { route: saved } if self.known_epoch.is_none() => {
                self.known_epoch = Some(saved.as_ref().map_or(0, |saved| saved.route_epoch));
                self.settle(saved).await
            }
            HomeRelayFrame::State {
                route_epoch,
                state: reported,
            } => {
                state.record_home_state(&self.machine_id, self.generation, route_epoch, reported);
                None
            }
            HomeRelayFrame::SavedRoute { .. } | HomeRelayFrame::Announce(_) => {
                tracing::warn!(machine_id = %self.machine_id, "ignored an unexpected home relay frame");
                None
            }
        }
    }
}

impl From<HomeNode> for HomeRelay {
    fn from(home: HomeNode) -> Self {
        Self {
            home_origin: home.origin,
            route_epoch: home.route_epoch,
        }
    }
}

impl RelayInner {
    /// The data node that serves `machine_id` now: the one its route names, once that very node
    /// holds the machine under the route's epoch, and unless the daemon reports that it fell back
    /// or serves another epoch. Reads the store.
    fn home_node(&self, machine_id: &str) -> Option<HomeNode> {
        let store = self.home_routes.store.lock().clone()?;
        if !store.routing {
            return None;
        }
        let (node_id, route_epoch) = self.nodes.admitted(machine_id)?;
        let home = home_node_in(&store.data_dir, machine_id)
            .unwrap_or_else(|error| {
                log_route_error(machine_id, &error);
                None
            })
            .filter(|home| home.node_id == node_id && home.route_epoch == route_epoch)?;
        let serves = self
            .home_routes
            .reports
            .lock()
            .get(machine_id)
            .is_none_or(|report| {
                report.state == HomeRelayState::Home && report.route_epoch == route_epoch
            });
        serves.then_some(home)
    }
}

impl RelayState {
    /// Gives this relay the stored machine routes. `control_origin` is its canonical origin.
    pub(crate) fn set_home_route_store(&self, data_dir: PathBuf, control_origin: String) {
        self.open_home_route_store(data_dir, control_origin, home_routing_from_env());
    }

    pub(super) fn open_home_route_store(
        &self,
        data_dir: PathBuf,
        control_origin: String,
        routing: bool,
    ) {
        let store = RouteStore {
            data_dir,
            control_origin,
            routing,
        };
        if !routing {
            match store.return_every_machine() {
                Ok(machines) => {
                    tracing::warn!(machines, "home routing is off; machines returned to node-0");
                }
                // Each directory channel tries again for its own machine.
                Err(error) => {
                    tracing::error!(%error, "home routing is off, but routes were not returned");
                }
            }
        }
        *self.inner.home_routes.store.lock() = Some(store);
    }

    pub(crate) fn control_origin(&self) -> Option<String> {
        let store = self.inner.home_routes.store.lock();
        store.as_ref().map(|store| store.control_origin.clone())
    }

    /// Lets the account service publish the same homes as this relay.
    pub(super) fn home_relay_probe(&self) -> HomeRelayProbe {
        let inner = Arc::downgrade(&self.inner);
        Arc::new(move |machine_id: &str| {
            let home = inner.upgrade()?.home_node(machine_id)?;
            Some(HomeRelay::from(home))
        })
    }

    /// The machine's published home, for a response that carries it.
    pub(crate) async fn home_relay(&self, machine_id: &str) -> Option<HomeRelay> {
        self.home_node(machine_id).await.map(HomeRelay::from)
    }

    /// The node behind the published home, for forwarding.
    pub(super) async fn home_node(&self, machine_id: &str) -> Option<HomeNode> {
        let (inner, machine_id) = (self.inner.clone(), machine_id.to_string());
        crate::ipc::run_blocking(move || Ok(inner.home_node(&machine_id)))
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "home relay lookup failed");
                None
            })
    }

    /// Starts the home route side of an authenticated directory channel. A daemon that cannot
    /// follow a route gets its machine back on `node-0` instead.
    pub(super) async fn open_home_channel(
        &self,
        machine_id: &str,
        channel: &ControlChannel,
    ) -> Option<HomeChannel> {
        let store = self.inner.home_routes.store.lock().clone()?;
        self.inner.home_routes.reports.lock().remove(machine_id);
        if channel.supports(HOME_RELAY_CAPABILITY) {
            let period = *self.inner.home_routes.refresh.lock();
            let mut refresh =
                tokio::time::interval_at(tokio::time::Instant::now() + period, period);
            refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            return Some(HomeChannel {
                machine_id: machine_id.to_string(),
                generation: channel.generation,
                store,
                known_epoch: None,
                unsettled: None,
                refresh,
            });
        }
        let machine = machine_id.to_string();
        let returned = store
            .blocking(move |store| store.return_machine(&machine))
            .await;
        match returned {
            Ok(Some(route)) => tracing::warn!(
                machine_id,
                route_epoch = route.route_epoch,
                "machine returned to node-0: its daemon does not support a home relay"
            ),
            Ok(None) => {}
            Err(error) => log_route_error(machine_id, &error),
        }
        None
    }

    /// Consumes `text` when it is a home relay frame, whatever else it might also look like.
    /// `Some` holds the answer to send, if any.
    pub(super) async fn receive_home_frame(
        &self,
        channel: &mut Option<HomeChannel>,
        text: &str,
    ) -> Option<Option<HomeRelayFrame>> {
        Some(match (HomeRelayFrame::parse(text)?, channel) {
            (Ok(frame), Some(channel)) => channel.receive(self, frame).await,
            (Ok(_), None) => {
                tracing::warn!("ignored a home relay frame on a channel without homeRelayV1");
                None
            }
            (Err(error), _) => {
                tracing::warn!(%error, "ignored a malformed home relay frame");
                None
            }
        })
    }

    fn record_home_state(
        &self,
        machine_id: &str,
        generation: u64,
        route_epoch: u64,
        state: HomeRelayState,
    ) {
        // Held across the insert, so a channel that was just replaced cannot report any more.
        let channels = self.inner.control_channels.lock();
        if channels
            .get(machine_id)
            .is_some_and(|live| live.generation == generation)
        {
            self.inner.home_routes.reports.lock().insert(
                machine_id.to_string(),
                StateReport {
                    generation,
                    route_epoch,
                    state,
                },
            );
        }
    }

    /// Whether the daemon reported that it serves `machine_id` under `route_epoch` or a newer one.
    pub(crate) fn reported_home(&self, machine_id: &str, route_epoch: u64) -> bool {
        self.inner
            .home_routes
            .reports
            .lock()
            .get(machine_id)
            .is_some_and(|report| {
                report.state == HomeRelayState::Home && report.route_epoch >= route_epoch
            })
    }

    /// Stands for the report of a daemon on its directory channel.
    #[cfg(test)]
    pub(crate) fn report_home(&self, machine_id: &str, route_epoch: u64) {
        self.inner.home_routes.reports.lock().insert(
            machine_id.to_string(),
            StateReport {
                generation: 0,
                route_epoch,
                state: HomeRelayState::Home,
            },
        );
    }

    pub(super) fn close_home_channel(&self, channel: Option<HomeChannel>) {
        let Some(channel) = channel else { return };
        let mut reports = self.inner.home_routes.reports.lock();
        if reports
            .get(&channel.machine_id)
            .is_some_and(|report| report.generation == channel.generation)
        {
            reports.remove(&channel.machine_id);
        }
    }

    /// Overrides the route refresh period of directory channels opened afterwards.
    #[cfg(test)]
    pub(crate) fn set_home_route_refresh(&self, period: Duration) {
        *self.inner.home_routes.refresh.lock() = period;
    }
}

pub(super) async fn send_home_frame(socket: &mut WebSocket, frame: &HomeRelayFrame) -> bool {
    let payload = serde_json::to_string(frame).expect("a home relay frame serializes");
    matches!(
        timeout(TRANSFER_TIMEOUT, socket.send(Message::Text(payload.into()))).await,
        Ok(Ok(()))
    )
}

/// Adds the published home to a machine's own JSON answer.
pub(super) fn with_home_relay(body: Bytes, home: HomeRelay) -> Bytes {
    match serde_json::from_slice(&body) {
        Ok(serde_json::Value::Object(mut answer)) => {
            answer.insert("homeOrigin".into(), home.home_origin.into());
            answer.insert("routeEpoch".into(), home.route_epoch.into());
            serde_json::Value::Object(answer).to_string().into()
        }
        _ => body,
    }
}

/// The refusal of a node that is asked for a machine it does not own. Without a stored `route`
/// the machine is on the canonical relay, `control_origin`. Its details are only for a caller who
/// may use the machine.
pub(crate) fn home_relay_moved(
    route: Option<&MachineRouteRecord>,
    control_origin: Option<&str>,
) -> AccountRefusal {
    let node_id = route.map_or(CONTROL_NODE_ID, |route| route.node_id.as_str());
    let home_origin = route
        .and_then(|route| route.node_origin.as_deref())
        .or(control_origin);
    let mut details = serde_json::json!({
        "homeOrigin": home_origin,
        "expectedNodeId": node_id,
    });
    if let Some(route) = route {
        details["routeEpoch"] = route.route_epoch.into();
    }
    AccountRefusal::new(
        StatusCode::CONFLICT,
        HOME_RELAY_MOVED,
        "the machine has moved to another relay",
    )
    .with_details(details)
}
