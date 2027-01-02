//! Listener binding, published origins and remote server start.

use super::*;

pub use crate::daemon::protocol::DirectGatewayGateStatus;

pub use ferryx_remote_core::security_settings::{
    is_insecure_direct_allowed, set_allow_insecure_direct, ALLOW_INSECURE_DIRECT,
};

/// The origins this host can honestly offer a paired client, derived from what it actually
/// bound. Only listeners a remote machine could dial appear here: the loopback listener is
/// always private, so `LoopbackOnly` publishes nothing at all. A gated LAN listener is
/// excluded too - it refuses to serve, so offering it would only cost a failed connect.
///
/// The scheme is `http` because the gateway terminates no TLS itself; a caller upgrades it
/// to `ws`/`wss` per request. Confidentiality on these paths comes from the overlay (a
/// proven Tailscale address) or from the operator's explicit insecure opt-in.
pub fn published_origins_for(
    gate: &DirectGatewayGateStatus,
) -> Vec<crate::paired_host::inventory::PublishedOrigin> {
    use crate::paired_host::inventory::{PublishedOrigin, PublishedOriginKind};
    let (kind, address) = match gate {
        DirectGatewayGateStatus::LoopbackOnly => return Vec::new(),
        DirectGatewayGateStatus::OverlaySecure { address } => {
            (PublishedOriginKind::Tailscale, address)
        }
        DirectGatewayGateStatus::InsecureLanAllowed { address } => {
            (PublishedOriginKind::Lan, address)
        }
        // A gated listener never started serving, so there is nothing to offer.
        DirectGatewayGateStatus::InsecureLanGated { .. } => return Vec::new(),
    };
    if address.ip().is_loopback() {
        return Vec::new();
    }
    vec![PublishedOrigin {
        kind,
        origin: format!("http://{address}"),
        observed_at: crate::paired_host::direct_wire::unix_now_ms(),
    }]
}

/// Republish this machine's dialable origins once its listeners were (re)classified, or clear
/// them when it stopped serving. Callers pass the live gate status; nothing here guesses.
pub fn publish_gateway_origins(state: &RemoteGatewayState, gate: &DirectGatewayGateStatus) {
    *state.published_origins.write() = published_origins_for(gate);
}

pub struct RemoteServerHandle {
    pub shutdown_tx: tokio::sync::oneshot::Sender<()>,
    pub relay_task: Option<tokio::task::JoinHandle<()>>,
    // Keeps every spawned listener task alive for the handle's lifetime; each
    // task independently unwinds `is_running`/`bound_address` on shutdown, so
    // handles are not required for correctness, only to avoid detached-task
    // warnings and to make the fan-out explicit at the call site.
    pub _extra_shutdown_txs: Vec<tokio::sync::oneshot::Sender<()>>,
    /// State this handle published its relay client into, if any, plus that publication's
    /// epoch. Retained so stopping clears its own client and leaves a newer owner's in place.
    pub published_relay: Option<(Arc<RemoteGatewayState>, u64)>,
    /// Every socket this gateway listens on, closed by `stop` itself.
    pub listeners: Vec<GatewayListener>,
    pub gate_status: DirectGatewayGateStatus,
}

/// A gateway listening socket shared by its accept loop and the handle that owns the gateway,
/// so stopping closes the socket at once instead of whenever the serve task next runs. A
/// handover predecessor exits right after its commit: a close left to that task never happened,
/// and the successor found the port still bound.
#[derive(Clone)]
pub struct GatewayListener {
    pub socket: Arc<parking_lot::Mutex<Option<tokio::net::TcpListener>>>,
    pub local_addr: SocketAddr,
}

impl GatewayListener {
    pub fn new(listener: tokio::net::TcpListener, local_addr: SocketAddr) -> Self {
        Self {
            socket: Arc::new(parking_lot::Mutex::new(Some(listener))),
            local_addr,
        }
    }

    pub fn close(&self) {
        drop(self.socket.lock().take());
    }
}

impl axum::serve::Listener for GatewayListener {
    type Io = tokio::net::TcpStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let accepted = std::future::poll_fn(|cx| match self.socket.lock().as_ref() {
                Some(listener) => listener.poll_accept(cx).map(Some),
                None => std::task::Poll::Ready(None),
            })
            .await;
            match accepted {
                Some(Ok(connection)) => return connection,
                // As axum's own TcpListener: a failed connection is skipped, any other error
                // (descriptor exhaustion) is retried after a pause instead of spinning.
                Some(Err(error)) => {
                    if !matches!(
                        error.kind(),
                        std::io::ErrorKind::ConnectionRefused
                            | std::io::ErrorKind::ConnectionAborted
                            | std::io::ErrorKind::ConnectionReset
                    ) {
                        tracing::error!(%error, "remote gateway accept failed");
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                }
                // Closed by its handle, which also signals the graceful shutdown that ends
                // the serve loop waiting here.
                None => std::future::pending::<()>().await,
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        Ok(self.local_addr)
    }
}

/// The relay client of a gateway without an operator machine token. Only this one learns from the
/// relay's challenge whether it can be assigned a home relay, so only this one follows a route.
pub fn machine_key_relay_client(
    state: &RemoteGatewayState,
    relay_url: &str,
    identity: crate::remote::auth::MachineIdentity,
    gateway: SocketAddr,
) -> crate::remote::relay_client::RelayClient {
    let client = crate::remote::relay_client::RelayClient::with_identity(
        relay_url,
        identity,
        gateway.to_string(),
    );
    match super::capability_routes::gateway_identity_dir(state) {
        Ok(dir) => client.with_home_route_dir(&dir),
        Err(error) => {
            tracing::warn!("this machine cannot follow a home relay: {error}");
            client
        }
    }
}

impl RemoteServerHandle {
    /// Everything a relay start needs from the configuration and this machine, checked without
    /// touching the running gateway: the relay origin and the machine identity.
    pub async fn check_relay(
        state: &Arc<RemoteGatewayState>,
        relay_url: Option<&str>,
    ) -> Result<(String, crate::remote::auth::MachineIdentity), String> {
        let url = relay_url
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .unwrap_or(crate::remote::state::DEFAULT_RELAY_URL);
        crate::remote::relay_client::validate_relay_url(
            url,
            crate::remote::relay_client::is_insecure_relay_allowed(),
        )
        .map_err(|error| format!("Invalid relay configuration: {error}"))?;
        let identity = load_gateway_identity(Arc::clone(state))
            .await
            .map_err(|_| "Machine identity unavailable".to_string())?;
        Ok((url.to_owned(), identity))
    }

    /// Prepare a replacement without changing the active listener or relay publication.
    pub async fn prepare_relay(
        state: Arc<RemoteGatewayState>,
        relay_url: Option<&str>,
        address: SocketAddr,
    ) -> Result<crate::remote::relay_client::RelayClient, String> {
        let (url, identity) = Self::check_relay(&state, relay_url).await?;
        let client = match std::env::var("FERRYX_MACHINE_TOKEN")
            .ok()
            .filter(|token| !token.trim().is_empty())
        {
            Some(token) => crate::remote::relay_client::RelayClient::with_gateway(
                url,
                token,
                address.to_string(),
            ),
            None => machine_key_relay_client(&state, &url, identity.clone(), address),
        };
        Ok(client
            .with_machine_id(&identity.machine_id)
            .with_auth_manager((*state.auth_manager).clone())
            .with_fallback_urls(crate::remote::relay_client::fallback_relay_urls_from_env()))
    }

    /// Swap only the outbound supervisor; HTTP connections and PTY ownership stay intact.
    pub fn replace_relay(
        &mut self,
        state: Arc<RemoteGatewayState>,
        client: crate::remote::relay_client::RelayClient,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let prev_task = self.relay_task.take();
        if let Some(ref task) = prev_task {
            task.abort();
        }
        let epoch =
            crate::remote::state::RELAY_EPOCH.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        *state.relay_epoch.write() = Some(epoch);
        *state.relay_client.write() = Some(client.clone());
        state.push.set_relay_push(Some(Arc::new(client.clone())));
        self.published_relay = Some((state, epoch));
        crate::supervisor_bridge::supervisor_gateway_bridge().note_relay_published();
        self.relay_task = Some(ferryx_foundation::task::spawn(
            async move { client.run().await },
        ));
        prev_task
    }

    pub fn is_external_bound(&self) -> bool {
        !self._extra_shutdown_txs.is_empty()
    }

    pub fn gate_status(&self) -> DirectGatewayGateStatus {
        self.gate_status.clone()
    }

    pub fn stop(mut self) -> Option<tokio::task::JoinHandle<()>> {
        let task = self.relay_task.take();
        if let Some(ref t) = task {
            t.abort();
        }
        // A stopped relay must not stay published as the live one. Only clear our own
        // publication.
        if let Some((state, epoch)) = self.published_relay.take() {
            let mut slot = state.relay_epoch.write();
            if *slot == Some(epoch) {
                *slot = None;
                *state.relay_client.write() = None;
                state.push.set_relay_push(None);
            }
        }
        for listener in &self.listeners {
            listener.close();
        }
        let _ = self.shutdown_tx.send(());
        for tx in self._extra_shutdown_txs {
            let _ = tx.send(());
        }
        task
    }

    /// [`Self::stop`] that returns once the relay client ended and every address this gateway
    /// listened on can be bound again. Answers those addresses.
    pub async fn stop_and_release(self) -> Vec<SocketAddr> {
        let addresses: Vec<_> = self.listeners.iter().map(|l| l.local_addr).collect();
        if let Some(relay_task) = self.stop() {
            // Aborted by `stop`: a cancellation is the expected outcome.
            let _ = relay_task.await;
        }
        wait_until_released(&addresses).await;
        addresses
    }
}

/// Waits until no listener holds any of `addresses`. Our own sockets are closed by then, but a
/// child process forked meanwhile keeps a copy until its exec. An address another program holds
/// is given up after a few seconds; the bind that follows reports it.
pub async fn wait_until_released(addresses: &[SocketAddr]) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    for address in addresses {
        while tokio::time::Instant::now() < deadline {
            match tokio::net::TcpListener::bind(address).await {
                Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                _ => break,
            }
        }
    }
}

/// Binds a single listener and spawns the axum server loop on it, wiring the
/// shutdown receiver and `is_running`/`bound_address` bookkeeping. Returns
/// the bound local address, a shutdown sender and the listener for the caller to hold.
///
/// Builds the router after binding and publishing `state.bound_address` (when
/// `track_bound_address` is set) so routes wired inside `create_remote_router` — notably
/// `attach_router`'s loopback target — see the real bound port even
/// for loopback-only grant servers and ephemeral (`port == 0`) binds.
pub async fn bind_and_serve(
    bind_addr: SocketAddr,
    state: Arc<RemoteGatewayState>,
    build_router: impl FnOnce() -> Router,
    track_bound_address: bool,
) -> Result<
    (
        SocketAddr,
        tokio::sync::oneshot::Sender<()>,
        GatewayListener,
    ),
    String,
> {
    let listener = tokio::net::TcpListener::bind(bind_addr)
        .await
        .map_err(|e| format!("Failed to bind to {bind_addr}: {e}"))?;

    let local_addr = listener
        .local_addr()
        .map_err(|e| format!("Failed to get local address: {e}"))?;

    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();

    let epoch = track_bound_address.then(|| {
        // Held over the epoch change, so a previous listener that is just ending either clears
        // its own address before this one is published or sees the new epoch and clears nothing.
        let mut bound_address = state.bound_address.write();
        *bound_address = Some(local_addr.to_string());
        state
            .primary_listener_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1
    });

    let router = build_router();

    let listener = GatewayListener::new(listener, local_addr);
    let closer = listener.clone();
    // Nagle off: terminal echoes and other small frames must not wait on delayed ACKs.
    let listener = axum::serve::ListenerExt::tap_io(listener, |tcp| {
        let _ = tcp.set_nodelay(true);
    });

    let state_clone = Arc::clone(&state);
    ferryx_foundation::task::spawn(async move {
        // The peer address keys the per-source pairing failure budget.
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            let _ = shutdown_rx.await;
        })
        .await
        .ok();

        let Some(epoch) = epoch else { return };
        let mut bound_address = state_clone.bound_address.write();
        if state_clone
            .primary_listener_epoch
            .load(std::sync::atomic::Ordering::SeqCst)
            == epoch
        {
            *bound_address = None;
            *state_clone.is_running.write() = false;
            // The gateway is no longer serving, so it must stop advertising itself: a stale
            // origin would send every later attach into a refused connect before the relay
            // fallback ran.
            *state_clone.published_origins.write() = Vec::new();
        }
    });

    Ok((local_addr, shutdown_tx, closer))
}

/// Starts the remote gateway HTTP/WebSocket server.
///
/// The server ALWAYS binds a loopback (`127.0.0.1`) listener, regardless of
/// mode, so that same-machine callers (e.g. companion tooling) keep working.
/// When the configured mode requires exposing the gateway on an external
/// interface (`LocalNetwork` or `Tailscale`), an additional listener is
/// bound on that specific resolved interface address. The server never binds
/// the wildcard address `0.0.0.0`: doing so would expose the gateway on every
/// interface, including ones the user did not opt into.
pub async fn start_remote_server(
    state: Arc<RemoteGatewayState>,
) -> Result<(RemoteServerHandle, SocketAddr), String> {
    start_remote_server_with_resolver(
        state,
        Arc::new(crate::remote::state::SystemInterfaceResolver),
    )
    .await
}

/// Same as [`start_remote_server`] but takes an explicit
/// [`InterfaceResolver`], primarily so tests can inject deterministic
/// addresses instead of depending on the host's real network interfaces.
pub async fn start_remote_server_with_resolver(
    state: Arc<RemoteGatewayState>,
    resolver: Arc<dyn crate::remote::state::InterfaceResolver>,
) -> Result<(RemoteServerHandle, SocketAddr), String> {
    start_remote_server_with_resolver_and_insecure_opt_in(
        state,
        resolver,
        is_insecure_direct_allowed(),
    )
    .await
}

pub async fn start_remote_server_with_resolver_and_insecure_opt_in(
    state: Arc<RemoteGatewayState>,
    resolver: Arc<dyn crate::remote::state::InterfaceResolver>,
    allow_insecure_direct: bool,
) -> Result<(RemoteServerHandle, SocketAddr), String> {
    start_remote_server_inner(state, resolver, allow_insecure_direct, None).await
}

/// Starts only the baseline loopback listener on `port` while the saved mode stays `Off`, for a
/// grant to a caller that reaches it through an SSH forward. No external interface, no relay;
/// the saved config is neither read for a mode nor changed.
pub async fn start_loopback_only_remote_server(
    state: Arc<RemoteGatewayState>,
    port: u16,
) -> Result<(RemoteServerHandle, SocketAddr), String> {
    start_remote_server_inner(
        state,
        Arc::new(crate::remote::state::SystemInterfaceResolver),
        false,
        Some(port),
    )
    .await
}

/// `loopback_only_port`: [`start_loopback_only_remote_server`]; `None` serves the saved mode.
pub async fn start_remote_server_inner(
    state: Arc<RemoteGatewayState>,
    resolver: Arc<dyn crate::remote::state::InterfaceResolver>,
    allow_insecure_direct: bool,
    loopback_only_port: Option<u16>,
) -> Result<(RemoteServerHandle, SocketAddr), String> {
    let mut config = state.config.read().clone();
    match loopback_only_port {
        Some(port) => {
            config.mode = RemoteNetworkMode::Off;
            config.relay_url = None;
            config.port = port;
        }
        None if config.mode == RemoteNetworkMode::Off => {
            return Err("Remote gateway is OFF".into());
        }
        None => {}
    }

    let relay_url = config
        .relay_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .or_else(|| {
            if config.mode == RemoteNetworkMode::Relay {
                Some(crate::remote::state::DEFAULT_RELAY_URL)
            } else {
                None
            }
        });
    if config.mode == RemoteNetworkMode::Relay {
        if let Some(url) = relay_url {
            crate::remote::relay_client::validate_relay_url(
                url,
                crate::remote::relay_client::is_insecure_relay_allowed(),
            )
            .map_err(|err| format!("Invalid relay configuration: {err}"))?;
        }
    }
    let relay_token = std::env::var("FERRYX_MACHINE_TOKEN")
        .ok()
        .filter(|token| !token.trim().is_empty());
    let relay_identity = if config.mode == RemoteNetworkMode::Relay {
        Some(
            load_gateway_identity(Arc::clone(&state))
                .await
                .map_err(|_| "Machine identity unavailable".to_string())?,
        )
    } else {
        None
    };

    // Baseline listener: always loopback, never the wildcard address.
    let loopback_addr: SocketAddr = (std::net::Ipv4Addr::LOCALHOST, config.port).into();
    reference_chat_sweep_recorded_staging(&state);
    let router_state = Arc::clone(&state);
    let (primary_local_addr, shutdown_tx, primary_listener) = bind_and_serve(
        loopback_addr,
        Arc::clone(&state),
        move || create_remote_router(router_state),
        true,
    )
    .await?;
    let mut listeners = vec![primary_listener];

    *state.is_running.write() = true;
    *state.bound_address.write() = Some(primary_local_addr.to_string());

    // Open the team machine now, not on the first team op: its send-queue worker recovers
    // persisted scheduled sends (a mid-dispatch send becomes unknown) and triage marks are
    // re-seeded as soon as the gateway is back after a daemon restart.
    if state.machine_services.is_some() {
        let team_state = Arc::clone(&state);
        ferryx_foundation::task::spawn(async move {
            if let Err(error) = agent_control_service::team_machine(&team_state).await {
                tracing::warn!(error = %error.message, "team machine did not open at gateway startup");
            }
        });
    }

    let mut extra_shutdown_txs = Vec::new();

    // Extra listener on the specific external interface the mode requires.
    // Resolution or bind failures abort startup and tear down the loopback
    // listener that was already bound above, rather than ever widening the
    // bind to 0.0.0.0 as a fallback.
    let resolved = if loopback_only_port.is_some() {
        Ok(None)
    } else {
        resolver.resolve(config.mode)
    };
    let mut gate_status = DirectGatewayGateStatus::LoopbackOnly;
    match resolved {
        // The baseline loopback listener already covers loopback addresses;
        // skip binding a second listener on the same address/port rather
        // than attempting (and failing) a duplicate bind.
        Ok(Some(extra_ip)) if extra_ip.is_loopback() => {
            gate_status = DirectGatewayGateStatus::LoopbackOnly;
        }
        Ok(Some(extra_ip)) => {
            // P19: Distinguish transports with a proven encryption overlay (e.g. Tailscale)
            // from generic LAN (LocalNetwork). Non-loopback direct mode without proven overlay
            // requires an explicit insecure opt-in; otherwise the non-loopback interface
            // is gated and refuses to serve plaintext HTTP/WebSocket.
            let is_overlay = (config.mode == RemoteNetworkMode::Tailscale
                || crate::remote::state::is_tailscale_cgnat_address(&extra_ip))
                && crate::remote::state::verify_active_trusted_overlay(&extra_ip);
            let insecure_opt_in = allow_insecure_direct || is_insecure_direct_allowed();
            let extra_addr: SocketAddr = (extra_ip, primary_local_addr.port()).into();

            if !is_overlay && !insecure_opt_in {
                let reason = format!(
                    "Insecure direct gateway on local network interface ({extra_ip}) is gated: \
                     LocalNetwork mode binds unencrypted HTTP/WebSocket without TLS, exposing \
                     credentials and terminal streams to same-L2 attackers. \
                     Use an encrypted overlay (Tailscale) or set FERRYX_ALLOW_INSECURE_DIRECT=1."
                );
                tracing::warn!("{reason}");
                gate_status = DirectGatewayGateStatus::InsecureLanGated {
                    address: extra_addr,
                    reason,
                };
            } else {
                if !is_overlay && insecure_opt_in {
                    tracing::warn!(
                        "WARNING: Remote direct gateway bound to non-loopback interface {extra_addr} \
                         without TLS. Plaintext HTTP/WebSocket traffic (pairing tokens, bearer credentials, \
                         terminal streams) is exposed to same-L2 network observers. This configuration is INSECURE."
                    );
                    gate_status = DirectGatewayGateStatus::InsecureLanAllowed {
                        address: extra_addr,
                    };
                } else {
                    gate_status = DirectGatewayGateStatus::OverlaySecure {
                        address: extra_addr,
                    };
                }

                // Use the actual bound loopback port when the caller requested
                // an OS-assigned port (0), so the external listener matches it.
                let extra_router_state = Arc::clone(&state);
                let extra_bind_addr = external_listener_bind_addr(extra_addr);
                match bind_and_serve(
                    extra_bind_addr,
                    Arc::clone(&state),
                    move || create_remote_router(extra_router_state),
                    false,
                )
                .await
                {
                    Ok((_extra_local_addr, extra_shutdown_tx, extra_listener)) => {
                        extra_shutdown_txs.push(extra_shutdown_tx);
                        listeners.push(extra_listener);
                    }
                    Err(err) => {
                        for listener in &listeners {
                            listener.close();
                        }
                        let _ = shutdown_tx.send(());
                        *state.is_running.write() = false;
                        *state.bound_address.write() = None;
                        return Err(err);
                    }
                }
            }
        }
        Ok(None) => {}
        Err(err) => {
            for listener in &listeners {
                listener.close();
            }
            let _ = shutdown_tx.send(());
            *state.is_running.write() = false;
            *state.bound_address.write() = None;
            return Err(err);
        }
    }

    // Plan todo 10: an account-enrolled host must hold a signed entitlement lease before a
    // direct offer is admitted. Enrollment is a private-file read, so it is resolved once here
    // on a blocking worker instead of on the reactor inside `negotiate`, and the renewal loop
    // plus the lease-to-bridge cancellation watch start exactly once. Hosts with no enrollment
    // record start nothing and keep their LAN, static-token and selfhost trust paths.
    let lease_dir = state.identity_dir.clone();
    // Enrolled machines pin the account public key on first contact so the lease (and account
    // direct auto-trust) verify without an operator env var. Best-effort: on failure the lease
    // context stays unresolved, exactly as before, and the next start retries.
    if let Err(error) = crate::remote::direct_lease::ensure_account_public_key(
        lease_dir.as_deref(),
        &crate::paired_host::direct_autotrust::account_http(),
    )
    .await
    {
        if error != crate::remote::direct_lease::AccountKeyPinError::NotEnrolled {
            tracing::warn!("account public key not pinned: {error}");
        }
    }
    let lease_wiring = match ferryx_foundation::blocking::run_blocking(move || {
        Ok(crate::remote::direct_lease::HostLeaseWiring::resolve(
            lease_dir.as_deref(),
        ))
    })
    .await
    {
        Ok(wiring) => wiring,
        Err(error) => {
            tracing::warn!("account lease wiring unavailable at startup: {error}");
            crate::remote::direct_lease::HostLeaseWiring::none()
        }
    };
    crate::remote::direct_api::start_account_lease_gate(
        &state,
        crate::remote::direct_api::global_manager(),
        lease_wiring,
    );

    let mut published_relay: Option<(Arc<RemoteGatewayState>, u64)> = None;
    let relay_task = relay_url
        .filter(|_| config.mode == RemoteNetworkMode::Relay)
        .map(|url| {
            let mut client = match relay_token {
                Some(token) => crate::remote::relay_client::RelayClient::with_gateway(
                    url,
                    token,
                    primary_local_addr.to_string(),
                ),
                None => machine_key_relay_client(
                    &state,
                    &url,
                    relay_identity
                        .clone()
                        .expect("relay identity loaded before binding"),
                    primary_local_addr,
                ),
            };
            if let Some(identity) = &relay_identity {
                client = client.with_machine_id(&identity.machine_id);
            }
            let client = client
                .with_auth_manager((*state.auth_manager).clone())
                .with_fallback_urls(crate::remote::relay_client::fallback_relay_urls_from_env());
            let epoch = crate::remote::state::RELAY_EPOCH
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            *state.relay_epoch.write() = Some(epoch);
            published_relay = Some((Arc::clone(&state), epoch));
            *state.relay_client.write() = Some(client.clone());
            state.push.set_relay_push(Some(Arc::new(client.clone())));
            // The hub's lease client binds to this relay (it may have started without one).
            crate::supervisor_bridge::supervisor_gateway_bridge().note_relay_published();
            // run invokes connect_control and keeps servicing reverse tunnels/reconnects.
            ferryx_foundation::task::spawn(async move { client.run().await })
        });

    // The classification above is final for this start: advertise exactly what a remote client
    // could dial, so its attach can race a direct path instead of always paying the relay.
    publish_gateway_origins(&state, &gate_status);

    Ok((
        RemoteServerHandle {
            shutdown_tx,
            relay_task,
            published_relay,
            _extra_shutdown_txs: extra_shutdown_txs,
            listeners,
            gate_status,
        },
        primary_local_addr,
    ))
}

pub async fn start_remote_server_strict_with_resolver(
    state: Arc<RemoteGatewayState>,
    resolver: Arc<dyn crate::remote::state::InterfaceResolver>,
) -> Result<(RemoteServerHandle, SocketAddr), String> {
    let (handle, addr) = start_remote_server_with_resolver(Arc::clone(&state), resolver).await?;
    if let DirectGatewayGateStatus::InsecureLanGated { reason, .. } = &handle.gate_status {
        let err_reason = reason.clone();
        handle.stop();
        *state.is_running.write() = false;
        *state.bound_address.write() = None;
        return Err(err_reason);
    }
    Ok((handle, addr))
}

#[cfg(any(test, feature = "test-support"))]
pub static DIRECT_GATE_TEST_MUTEX: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The socket the external (non-loopback) listener binds for a classified interface address.
#[cfg(not(any(test, feature = "test-support")))]
pub fn external_listener_bind_addr(address: SocketAddr) -> SocketAddr {
    address
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    pub static EXTERNAL_LISTENER_ON_LOOPBACK: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

/// Test seam: while the returned guard lives, the external listener started on this thread binds
/// an ephemeral loopback port instead of the resolved interface address. Gate classification
/// still runs on the resolved address, so overlay tests can use a fixed CGNAT address without
/// the host owning it.
#[cfg(any(test, feature = "test-support"))]
pub struct ExternalListenerOnLoopback(pub ());

#[cfg(any(test, feature = "test-support"))]
impl ExternalListenerOnLoopback {
    pub fn enable() -> Self {
        EXTERNAL_LISTENER_ON_LOOPBACK.with(|redirect| redirect.set(true));
        Self(())
    }
}

#[cfg(any(test, feature = "test-support"))]
impl Drop for ExternalListenerOnLoopback {
    fn drop(&mut self) {
        EXTERNAL_LISTENER_ON_LOOPBACK.with(|redirect| redirect.set(false));
    }
}

#[cfg(any(test, feature = "test-support"))]
pub fn external_listener_bind_addr(address: SocketAddr) -> SocketAddr {
    if EXTERNAL_LISTENER_ON_LOOPBACK.with(std::cell::Cell::get) {
        (std::net::Ipv4Addr::LOCALHOST, 0).into()
    } else {
        address
    }
}
