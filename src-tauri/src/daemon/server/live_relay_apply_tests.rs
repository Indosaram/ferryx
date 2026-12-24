use super::*;

struct Gateway(DaemonServer, [tokio::net::TcpListener; 2]);

impl Drop for Gateway {
    fn drop(&mut self) {
        if let Some(handle) = self.0.remote_server_handle.lock().take() {
            handle.stop();
        }
    }
}

async fn fixture(root: &Path) -> (Gateway, std::net::SocketAddr, String) {
    let server = Gateway(
        DaemonServer::new_with_paths(
            Some(root.join("config.json")),
            Some(root.join("auth.json")),
        ),
        [
            tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(),
            tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(),
        ],
    );
    server
        .0
        .configure_gateway(RemoteGatewayConfig {
            mode: RemoteNetworkMode::Relay,
            port: 0,
            relay_url: Some(format!("http://{}", server.1[0].local_addr().unwrap())),
            ..Default::default()
        })
        .await
        .unwrap();
    let address = server
        .0
        .remote_state
        .bound_address
        .read()
        .as_ref()
        .unwrap()
        .parse()
        .unwrap();
    let pin = server
        .0
        .remote_state
        .auth_manager
        .create_pairing_code(DevicePermission::Control);
    let (token, _) = server
        .0
        .remote_state
        .auth_manager
        .exchange_pairing_code(&pin, "relay-apply")
        .unwrap();
    (server, address, token)
}

async fn assert_listener(address: std::net::SocketAddr, token: &str) {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    assert_eq!(
        client
            .get(format!("http://{address}/api/v1/health"))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::OK
    );
    assert_eq!(
        client
            .get(format!("http://{address}/api/v1/devices"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::OK
    );
}

#[tokio::test]
async fn same_port_relay_apply_preserves_listener_and_auth() {
    let root = tempfile::tempdir().unwrap();
    let (server, address, token) = fixture(root.path()).await;
    let previous_epoch = server
        .0
        .remote_state
        .relay_pairing
        .read()
        .as_ref()
        .unwrap()
        .epoch;
    assert_listener(address, &token).await;
    let mut config = server.0.remote_state.config.read().clone();
    config.port = address.port();
    let next_url = format!("http://{}", server.1[1].local_addr().unwrap());
    config.relay_url = Some(next_url.clone());

    server.0.configure_gateway(config).await.unwrap();

    assert!(*server.0.remote_state.is_running.read());
    assert_eq!(
        server.0.remote_state.bound_address.read().as_deref(),
        Some(address.to_string().as_str())
    );
    assert_ne!(
        server
            .0
            .remote_state
            .relay_pairing
            .read()
            .as_ref()
            .unwrap()
            .epoch,
        previous_epoch
    );
    let persisted: serde_json::Value =
        serde_json::from_slice(&fs::read(root.path().join("config.json")).unwrap()).unwrap();
    assert_eq!(persisted["relayUrl"], next_url);
    assert_eq!(persisted["port"], address.port());
    assert_listener(address, &token).await;
}

#[tokio::test]
async fn invalid_relay_apply_preserves_config_publication_and_listener() {
    let root = tempfile::tempdir().unwrap();
    let (server, address, token) = fixture(root.path()).await;
    let previous_epoch = server
        .0
        .remote_state
        .relay_pairing
        .read()
        .as_ref()
        .unwrap()
        .epoch;
    let previous_file = fs::read(root.path().join("config.json")).unwrap();
    let previous_config = serde_json::to_value(&*server.0.remote_state.config.read()).unwrap();

    for url in ["not a URL", "http://relay.example.com"] {
        let mut config = server.0.remote_state.config.read().clone();
        config.relay_url = Some(url.into());
        assert!(server.0.configure_gateway(config).await.is_err());

        assert_eq!(
            serde_json::to_value(&*server.0.remote_state.config.read()).unwrap(),
            previous_config
        );
        assert_eq!(
            fs::read(root.path().join("config.json")).unwrap(),
            previous_file
        );
        assert_eq!(
            server
                .0
                .remote_state
                .relay_pairing
                .read()
                .as_ref()
                .unwrap()
                .epoch,
            previous_epoch
        );
        assert!(*server.0.remote_state.is_running.read());
        assert_eq!(
            server.0.remote_state.bound_address.read().as_deref(),
            Some(address.to_string().as_str())
        );
        assert_listener(address, &token).await;
    }
}

/// A committed predecessor exits right after its commit, so the gateway it restored at boot
/// must have released its port and relay client when the commit returns, not whenever the
/// serve task next runs. The commit runs on this single-threaded runtime without yielding,
/// so no task can close anything between the commit and the bind below.
#[cfg(unix)]
#[tokio::test]
async fn handover_commit_releases_the_gateway_port_and_relay_before_returning() {
    let root = tempfile::tempdir().unwrap();
    let (server, address, _token) = fixture(root.path()).await;
    assert!(server.0.remote_state.relay_client.read().is_some());
    let manager = &server.0.handover_manager;
    manager.force_prepared_for_test(root.path().join("legacy.sock"));
    manager.set_retirement_action(|| {});

    manager
        .commit_handover_v5(&server.0.terminal_service)
        .expect("commit");

    // A child another test is spawning holds a copy of the listener between its fork and its
    // exec, so the bind may be refused for that moment. This loop never yields to the runtime,
    // so a close left to the serve task still fails here.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let rebound = loop {
        match std::net::TcpListener::bind(address) {
            Err(error)
                if error.kind() == std::io::ErrorKind::AddrInUse
                    && std::time::Instant::now() < deadline =>
            {
                std::thread::yield_now();
            }
            result => break result,
        }
    };
    assert!(
        rebound.is_ok(),
        "the successor must be able to bind {address} once the commit returns: {rebound:?}"
    );
    assert!(server.0.remote_server_handle.lock().is_none());
    assert!(server.0.remote_state.relay_client.read().is_none());
    assert!(server.0.remote_state.relay_pairing.read().is_none());
    assert!(!*server.0.remote_state.is_running.read());
}

struct StopOnDrop(Arc<DaemonServer>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.remote_server_handle.lock().take() {
            handle.stop();
        }
    }
}

/// A booting daemon whose persisted config asks for a relay gateway, and a listener holding
/// the port that gateway binds, as a predecessor that has not exited yet does.
async fn boot_with_held_port(
    root: &Path,
) -> (
    StopOnDrop,
    tokio::net::TcpListener,
    std::net::TcpListener,
    u16,
) {
    let relay = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let holder = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = holder.local_addr().unwrap().port();
    let server = Arc::new(DaemonServer::new_with_paths(
        Some(root.join("config.json")),
        Some(root.join("auth.json")),
    ));
    *server.remote_state.config.write() = RemoteGatewayConfig {
        mode: RemoteNetworkMode::Relay,
        port,
        relay_url: Some(format!("http://{}", relay.local_addr().unwrap())),
        ..Default::default()
    };
    (StopOnDrop(server), relay, holder, port)
}

#[tokio::test]
async fn boot_restore_binds_the_gateway_once_the_held_port_is_released() {
    let root = tempfile::tempdir().unwrap();
    let (server, _relay, holder, port) = boot_with_held_port(root.path()).await;
    let error = server
        .0
        .restore_remote_gateway_once(port)
        .await
        .expect("a held port is reported for a retry");
    assert!(server.0.remote_server_handle.lock().is_none());

    drop(holder);
    tokio::time::timeout(
        Duration::from_secs(10),
        Arc::clone(&server.0).retry_remote_gateway_restore(
            port,
            error,
            Duration::from_millis(20),
        ),
    )
    .await
    .expect("the retry ends once the port is free");

    assert!(server.0.remote_server_handle.lock().is_some());
    assert!(server.0.remote_state.relay_client.read().is_some());
    assert_eq!(
        server.0.remote_state.bound_address.read().as_deref(),
        Some(format!("127.0.0.1:{port}").as_str())
    );
}

/// A port held far past any fixed budget (a stray child that never exits) is still
/// retried; turning the gateway off ends the retry without binding.
#[tokio::test(start_paused = true)]
async fn boot_restore_keeps_retrying_while_the_port_stays_held_until_turned_off() {
    let root = tempfile::tempdir().unwrap();
    let (server, _relay, _holder, port) = boot_with_held_port(root.path()).await;
    let error = server
        .0
        .restore_remote_gateway_once(port)
        .await
        .expect("a held port is reported for a retry");
    let retry = tokio::spawn(Arc::clone(&server.0).retry_remote_gateway_restore(
        port,
        error,
        crate::daemon::gateway_restore::FIRST_DELAY,
    ));

    tokio::time::sleep(Duration::from_secs(6 * 3600)).await;
    assert!(!retry.is_finished(), "a held port is retried for hours");
    assert!(server.0.remote_server_handle.lock().is_none());

    server.0.remote_state.config.write().mode = RemoteNetworkMode::Off;
    tokio::time::timeout(Duration::from_secs(120), retry)
        .await
        .expect("turning the gateway off ends the retry")
        .unwrap();
    assert!(server.0.remote_server_handle.lock().is_none());
    assert!(!*server.0.remote_state.is_running.read());
}

/// A predecessor that committed a handover never takes the gateway port back, even when
/// the port it waited for is released afterwards.
#[tokio::test]
async fn boot_restore_stops_after_a_handover_commit() {
    let root = tempfile::tempdir().unwrap();
    let (server, _relay, holder, port) = boot_with_held_port(root.path()).await;
    let error = server
        .0
        .restore_remote_gateway_once(port)
        .await
        .expect("a held port is reported for a retry");
    let retry = tokio::spawn(Arc::clone(&server.0).retry_remote_gateway_restore(
        port,
        error,
        Duration::from_millis(20),
    ));
    // The retry registers its commit hook before its first wait.
    tokio::task::yield_now().await;
    let manager = &server.0.handover_manager;
    manager.force_prepared_for_test(root.path().join("legacy.sock"));
    manager.set_retirement_action(|| {});
    manager
        .commit_handover_v5(&server.0.terminal_service)
        .expect("commit");
    drop(holder);

    tokio::time::timeout(Duration::from_secs(10), retry)
        .await
        .expect("a committed handover ends the retry")
        .unwrap();
    assert!(server.0.remote_server_handle.lock().is_none());
    assert!(std::net::TcpListener::bind(("127.0.0.1", port)).is_ok());
}
