//! The control channel to the machine's home relay node, beside the directory channel.
//!
//! The directory channel ([`RelayClient::run_directory_channel`]) announces the route; this
//! module follows it. A node only announces sessions: account grants, supervisor leases and bots,
//! session allocation and the home relay frames stay on the directory channel.

use super::*;
use tokio::task::JoinSet;

/// Failed attempts in a row after which the canonical relay serves the machine again.
const FAILURES_BEFORE_FALLBACK: u32 = 2;
/// The waits after a fallback double from the first to the last. [`jittered`] shortens a wait to
/// half of it at most, so the home is retried after 30 s to 10 min.
const FIRST_FALLBACK_WAIT: Duration = Duration::from_secs(60);
const LAST_FALLBACK_WAIT: Duration = Duration::from_secs(600);

/// The attempts at one route since its home last held a channel for [`HEALTHY_SESSION_UPTIME`].
#[derive(Default)]
struct Attempts {
    failed: u32,
    lost: bool,
}

impl Attempts {
    fn fell_back(&self) -> bool {
        self.failed >= FAILURES_BEFORE_FALLBACK
    }

    /// Counts a channel that did not last. The first loss is not a failure yet: the home gets two
    /// more attempts. After that, a node that admits the machine and drops it fails like one that
    /// refuses it.
    fn channel_dropped(&mut self) {
        if self.lost || self.fell_back() {
            self.failed += 1;
        } else {
            self.lost = true;
            self.failed = 0;
        }
    }

    /// The longest wait before the next attempt.
    fn wait(&self) -> Duration {
        match self.failed.checked_sub(FAILURES_BEFORE_FALLBACK) {
            None => INITIAL_BACKOFF * (self.failed + 1),
            Some(retries) => FIRST_FALLBACK_WAIT
                .saturating_mul(2u32.saturating_pow(retries))
                .min(LAST_FALLBACK_WAIT),
        }
    }
}

/// A node channel that takes new sessions. Dropping it retires the channel, which then closes as
/// soon as its sessions have ended.
struct NodeChannel {
    _retire: oneshot::Sender<()>,
    /// Resolves once the control socket is gone.
    closed: oneshot::Receiver<()>,
}

/// Follows `home`'s route until dropped, which also ends every node channel and its sessions.
pub(super) async fn follow(
    client: &RelayClient,
    home: &HomeLink,
    identity: &MachineIdentity,
    local_route: LocalRouteLink,
) {
    let mut routes = home.route.subscribe();
    let mut follower = Follower {
        client,
        identity,
        local_route,
        current: None,
        channels: JoinSet::new(),
    };
    loop {
        let route = routes.borrow_and_update().clone();
        if let Some(route) = &route {
            client.save_home_route(home, route).await;
        }
        tokio::select! {
            _ = routes.changed() => {}
            () = follower.follow_route(route) => {}
        }
    }
}

struct Follower<'a> {
    client: &'a RelayClient,
    identity: &'a MachineIdentity,
    local_route: LocalRouteLink,
    /// The node channel new sessions arrive on. It is replaced only after its successor was
    /// admitted.
    current: Option<NodeChannel>,
    /// Every node channel, retired ones included, each with the sessions it announced.
    channels: JoinSet<()>,
}

impl Follower<'_> {
    /// Keeps the machine at `route`'s node. Never returns; the caller drops it for a new route.
    async fn follow_route(&mut self, route: Option<HomeRoute>) {
        let Some(route) = route else {
            return std::future::pending().await;
        };
        let client = self.client;
        let report = |state| client.report_home_relay_state(route.route_epoch, state);
        if route.node_id == CONTROL_NODE_ID {
            // The directory channel reaches that relay already. A second control channel to the
            // same process would displace it.
            self.directory_admitted().await;
            self.current = None;
            report(HomeRelayState::Home);
            return std::future::pending().await;
        }
        let mut attempts = Attempts::default();
        // The sessions of this node end when its channel comes back from another local address. The
        // watch belongs to this route: the directory channel and a former home may be reached from
        // different addresses of the same network, and a move is not a network change.
        let (active_local_ip, _) = watch::channel::<ActiveLocalIp>((0, None));
        loop {
            match client.connect_node(&route, self.identity).await {
                Ok((socket, local_ip)) => {
                    publish_local_ip(&active_local_ip, local_ip);
                    tracing::info!(
                        node_id = %route.node_id,
                        route_epoch = route.route_epoch,
                        "home relay node admitted this machine"
                    );
                    let channel = self.serve(&route, socket, active_local_ip.subscribe());
                    let closed = &mut self.current.insert(channel).closed;
                    // After a fallback the node first has to show that it keeps the channel, or
                    // sessions would jump between it and the canonical relay.
                    if !attempts.fell_back() {
                        report(HomeRelayState::Home);
                    }
                    let steady = tokio::time::timeout(HEALTHY_SESSION_UPTIME, &mut *closed);
                    if steady.await.is_err() {
                        attempts = Attempts::default();
                        report(HomeRelayState::Home);
                        let _ = closed.await;
                    }
                    attempts.channel_dropped();
                }
                Err(error) => {
                    attempts.failed += 1;
                    tracing::warn!(
                        node_id = %route.node_id,
                        route_epoch = route.route_epoch,
                        "home relay node is not usable: {}",
                        describe_control_failure(&error)
                    );
                }
            }
            if attempts.fell_back() {
                report(HomeRelayState::Fallback);
                // Without a directory channel a former home is all the machine has left.
                if client.control_channel_accepted() {
                    self.current = None;
                }
            }
            // Computed in its own statement: the thread-local rng is !Send and must not be held
            // across the await.
            let wait = jittered(attempts.wait(), &mut rand::thread_rng());
            tokio::time::sleep(wait).await;
        }
    }

    async fn directory_admitted(&self) {
        let mut session = self.client.subscribe_lease_capability();
        // The sender lives in the client, so this ends only with an admitted session.
        let _ = session.wait_for(Option::is_some).await;
    }

    /// Serves an admitted node channel in a task of its own.
    fn serve(
        &mut self,
        route: &HomeRoute,
        socket: ControlSocket,
        active_local_ip: watch::Receiver<ActiveLocalIp>,
    ) -> NodeChannel {
        while let Some(ended) = self.channels.try_join_next() {
            log_failed_session(ended);
        }
        let (retire, retired) = oneshot::channel();
        let (closing, closed) = oneshot::channel();
        let client = self.client.clone();
        let route = route.clone();
        let local_route = self.local_route.clone();
        self.channels.spawn(async move {
            let mut sessions = JoinSet::new();
            let ended = client
                .serve_node_channel(
                    &route.origin,
                    socket,
                    active_local_ip,
                    local_route,
                    retired,
                    &mut sessions,
                )
                .await;
            tracing::info!(
                node_id = %route.node_id,
                route_epoch = route.route_epoch,
                "home relay node channel ended: {}",
                ended.unwrap_or_else(|error| format!("{error:#}"))
            );
            drop(closing);
            // Every session has a socket of its own, so the open ones outlive the channel.
            while let Some(ended) = sessions.join_next().await {
                log_failed_session(ended);
            }
        });
        NodeChannel {
            _retire: retire,
            closed,
        }
    }
}

impl RelayClient {
    /// Opens a control channel to `route`'s node and returns it, with the local address it is
    /// bound to, once the node admitted this machine.
    async fn connect_node(
        &self,
        route: &HomeRoute,
        identity: &MachineIdentity,
    ) -> anyhow::Result<(ControlSocket, Option<std::net::IpAddr>)> {
        within_connect_timeout(self.control_timeouts.connect, async {
            let ws_bridge = ws_bridge_enabled(std::env::var_os(WS_BRIDGE_KILL_SWITCH_ENV));
            let mut request =
                self.upgrade_request(control_url_at(&route.origin)?, ws_bridge, false)?;
            request
                .headers_mut()
                .insert(ROUTE_EPOCH_HEADER, route.route_epoch.into());
            let (mut socket, _, local_ip) =
                ferryx_remote_core::tcp_keepalive::connect_relay_websocket(request, None).await?;
            let origin = reqwest::Url::parse(&route.origin)?;
            let host = origin.host_str().unwrap_or_default();
            // The enrollment token and the device key are for the canonical relay alone.
            answer_challenge(
                &mut socket,
                identity,
                Some(host.trim_matches(['[', ']'])),
                None,
                None,
            )
            .await?;
            Ok((socket, local_ip))
        })
        .await
    }

    /// Opens the sessions the node at `origin` announces until the socket ends, or, once
    /// `retired`, until they have ended. Returns why it stopped.
    async fn serve_node_channel(
        &self,
        origin: &str,
        socket: ControlSocket,
        active_local_ip: watch::Receiver<ActiveLocalIp>,
        mut local_route: LocalRouteLink,
        mut retired: oneshot::Receiver<()>,
        sessions: &mut JoinSet<()>,
    ) -> anyhow::Result<String> {
        let (mut write, mut read) = socket.split();
        let mut ping_interval = control_ping_interval(self.control_timeouts.ping);
        let mut last_inbound = tokio::time::Instant::now();
        let mut retiring = false;
        let local_ip = active_local_ip.borrow().1;
        loop {
            if retiring && sessions.is_empty() {
                send_control(&mut write, Message::Close(None)).await?;
                return Ok("the machine moved and its last session here ended".into());
            }
            let message = tokio::select! {
                _ = &mut retired, if !retiring => {
                    retiring = true;
                    continue;
                }
                _ = ping_interval.tick() => {
                    ping_control(&mut write, last_inbound, self.control_timeouts.idle).await?;
                    continue;
                }
                () = local_route.address_gone(local_ip) => {
                    return Err(ControlAddressGone.into());
                }
                Some(ended) = sessions.join_next(), if !sessions.is_empty() => {
                    log_failed_session(ended);
                    continue;
                }
                message = read.next() => message,
            };
            last_inbound = tokio::time::Instant::now();
            match message {
                Some(Ok(Message::Text(text))) => {
                    match serde_json::from_str::<SessionRequest>(&text) {
                        Ok(request) => {
                            let url = data_url_at(origin, &request.session_id);
                            let ip_watch = Some(active_local_ip.clone());
                            self.open_session(sessions, url, request, ip_watch);
                        }
                        Err(error) => {
                            tracing::warn!(
                                "ignored a frame that a relay node does not send: {error}"
                            )
                        }
                    }
                }
                Some(Ok(Message::Ping(payload))) => {
                    send_control(&mut write, Message::Pong(payload)).await?
                }
                Some(Ok(Message::Close(frame))) => return Ok(close_reason(frame)),
                Some(Ok(_)) => {}
                Some(Err(error)) => return Err(error.into()),
                None => return Ok("the connection ended".into()),
            }
        }
    }

    /// Takes the route saved by an earlier run. It never fails the start.
    pub(super) async fn restore_home_route(&self, home: &HomeLink) {
        let Some(path) = home.file.clone() else {
            return;
        };
        let relay_url = self.relay_url.clone();
        let saved = ferryx_foundation::blocking::run_blocking(move || {
            Ok(home_route_file::load(&path, &relay_url))
        })
        .await;
        match saved {
            Ok(Some(route)) => {
                if let Err(refusal) = self.offer_home_route(route) {
                    tracing::warn!("ignored the saved home relay route: {refusal}");
                }
            }
            Ok(None) => {}
            Err(error) => tracing::warn!("cannot read the saved home relay route: {error}"),
        }
    }

    async fn save_home_route(&self, home: &HomeLink, route: &HomeRoute) {
        let Some(path) = home.file.clone() else {
            return;
        };
        let (relay_url, route) = (self.relay_url.clone(), route.clone());
        let saved = ferryx_foundation::blocking::run_blocking(move || {
            home_route_file::save(&path, &relay_url, &route)
                .map_err(ferryx_foundation::ipc_error::IpcError::internal)
        })
        .await;
        if let Err(error) = saved {
            tracing::warn!("cannot save the home relay route: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn home_relay_client_retries_twice_and_then_every_30_seconds_to_10_minutes() {
        let mut attempts = Attempts::default();
        let mut waits = Vec::new();
        for _ in 0..8 {
            waits.push((attempts.fell_back(), attempts.wait().as_millis()));
            attempts.failed += 1;
        }
        assert_eq!(
            waits,
            [
                (false, 500),
                (false, 1_000),
                (true, 60_000),
                (true, 120_000),
                (true, 240_000),
                (true, 480_000),
                (true, 600_000),
                (true, 600_000),
            ]
        );
        attempts.failed = u32::MAX;
        assert_eq!(attempts.wait(), LAST_FALLBACK_WAIT);
        let shortest = jittered(
            FIRST_FALLBACK_WAIT,
            &mut rand::rngs::mock::StepRng::new(0, 0),
        );
        assert_eq!(shortest, Duration::from_secs(30));
    }

    #[test]
    fn home_relay_client_counts_drops_after_the_first_loss() {
        let mut attempts = Attempts {
            failed: 1,
            lost: false,
        };
        let mut fell_back = Vec::new();
        for _ in 0..3 {
            attempts.channel_dropped();
            fell_back.push(attempts.fell_back());
        }
        assert_eq!(fell_back, [false, false, true]);
        // A fallback is over only once a channel lasted.
        let mut refused = Attempts {
            failed: FAILURES_BEFORE_FALLBACK,
            lost: false,
        };
        refused.channel_dropped();
        assert!(refused.fell_back());
    }
}
