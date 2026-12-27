//! Switching the running gateway between modes on one fixed port, as the desktop does: every mode
//! binds the same loopback port, so the old listener has to be gone before the new one binds.

use super::*;
use ferryx_daemon::remote::auth::DevicePermission;
use ferryx_daemon::remote::server::{start_remote_server_with_resolver, DIRECT_GATE_TEST_MUTEX};
use ferryx_daemon::remote::state::{InterfaceResolver, SystemInterfaceResolver};

struct Gateway {
    server: DaemonServer,
    relay: tokio::net::TcpListener,
    root: tempfile::TempDir,
    port: u16,
    token: String,
}

impl Drop for Gateway {
    fn drop(&mut self) {
        if let Some(handle) = self.server.remote_server_handle.lock().take() {
            handle.stop();
        }
    }
}

/// A free port below every platform's ephemeral range, so no parallel test is handed it by an
/// ephemeral bind while a switch has it released.
fn free_port() -> u16 {
    static NEXT: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);
    let base = 20_000 + (std::process::id() % 10_000) as u16;
    loop {
        let port = base + NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
}

impl Gateway {
    async fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let server = DaemonServer::new_with_paths(
            Some(root.path().join("config.json")),
            Some(root.path().join("auth.json")),
        );
        let auth = &server.remote_state.auth_manager;
        let grant = auth.issue_mirror_test_grant(DevicePermission::Control);
        let (token, _) = auth
            .exchange_pairing_code(&grant, "gateway-switch")
            .unwrap();
        Self {
            server,
            relay: tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(),
            root,
            port: free_port(),
            token,
        }
    }

    fn config(&self, mode: RemoteNetworkMode) -> RemoteGatewayConfig {
        RemoteGatewayConfig {
            mode,
            port: self.port,
            allow_control: true,
            relay_url: (mode == RemoteNetworkMode::Relay)
                .then(|| format!("http://{}", self.relay.local_addr().unwrap())),
        }
    }

    async fn switch(&self, mode: RemoteNetworkMode) -> Result<(), String> {
        self.server.configure_gateway(self.config(mode)).await
    }

    fn saved(&self) -> serde_json::Value {
        let file = std::fs::read(self.root.path().join("config.json")).unwrap();
        serde_json::from_slice(&file).unwrap()
    }

    /// `mode` is live, saved and serving an authorized device on the fixed port.
    async fn assert_serves(&self, mode: RemoteNetworkMode) {
        assert_eq!(self.saved()["mode"], serde_json::to_value(mode).unwrap());
        self.assert_live(mode).await;
    }

    /// `mode` is live and serving an authorized device on the fixed port.
    async fn assert_live(&self, mode: RemoteNetworkMode) {
        let state = &self.server.remote_state;
        assert_eq!(state.config.read().mode, mode);
        assert_eq!(state.config.read().port, self.port);
        assert!(*state.is_running.read());
        assert_eq!(
            state.bound_address.read().as_deref(),
            Some(format!("127.0.0.1:{}", self.port).as_str())
        );
        assert!(self.server.remote_server_handle.lock().is_some());
        let relayed = mode == RemoteNetworkMode::Relay;
        assert_eq!(state.relay_client.read().is_some(), relayed);
        assert_eq!(state.relay_epoch.read().is_some(), relayed);
        let status = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap()
            .get(format!("http://127.0.0.1:{}/api/v1/devices", self.port))
            .bearer_auth(&self.token)
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(status, reqwest::StatusCode::OK);
    }

    /// A device connection the old listener accepted; it stays open across the switch.
    async fn accepted_connection(&self) -> tokio::net::TcpStream {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", self.port))
            .await
            .unwrap();
        stream
            .write_all(b"GET /api/v1/health HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .await
            .unwrap();
        let mut status = [0; 12];
        tokio::time::timeout(Duration::from_secs(10), stream.read_exact(&mut status))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&status, b"HTTP/1.1 200");
        stream
    }
}

#[tokio::test]
async fn local_network_switches_to_relay_and_back_on_the_same_port() {
    let _guard = DIRECT_GATE_TEST_MUTEX.lock().await;
    let gateway = Gateway::new().await;
    gateway
        .switch(RemoteNetworkMode::LocalNetwork)
        .await
        .unwrap();
    gateway.assert_serves(RemoteNetworkMode::LocalNetwork).await;

    let _open = gateway.accepted_connection().await;
    gateway.switch(RemoteNetworkMode::Relay).await.unwrap();
    gateway.assert_serves(RemoteNetworkMode::Relay).await;

    let _open = gateway.accepted_connection().await;
    gateway
        .switch(RemoteNetworkMode::LocalNetwork)
        .await
        .unwrap();
    gateway.assert_serves(RemoteNetworkMode::LocalNetwork).await;
}

#[tokio::test]
async fn relay_switches_to_local_network_on_the_same_port() {
    let _guard = DIRECT_GATE_TEST_MUTEX.lock().await;
    let gateway = Gateway::new().await;
    gateway.switch(RemoteNetworkMode::Relay).await.unwrap();
    gateway.assert_serves(RemoteNetworkMode::Relay).await;

    gateway
        .switch(RemoteNetworkMode::LocalNetwork)
        .await
        .unwrap();
    gateway.assert_serves(RemoteNetworkMode::LocalNetwork).await;
}

/// Hosts without Tailscale get a loopback overlay address, so the mode starts everywhere.
struct LoopbackOverlay;

impl InterfaceResolver for LoopbackOverlay {
    fn local_network_address(&self) -> Result<std::net::Ipv4Addr, String> {
        Err("no local network interface".into())
    }

    fn tailscale_address(&self) -> Result<std::net::Ipv4Addr, String> {
        Ok(std::net::Ipv4Addr::LOCALHOST)
    }
}

#[tokio::test]
async fn tailscale_switches_to_relay_on_the_same_port() {
    let gateway = Gateway::new().await;
    let state = Arc::clone(&gateway.server.remote_state);
    *state.config.write() = gateway.config(RemoteNetworkMode::Tailscale);
    state.persist_config().unwrap();
    let (handle, _) = start_remote_server_with_resolver(state, Arc::new(LoopbackOverlay))
        .await
        .unwrap();
    *gateway.server.remote_server_handle.lock() = Some(handle);
    gateway.assert_serves(RemoteNetworkMode::Tailscale).await;

    gateway.switch(RemoteNetworkMode::Relay).await.unwrap();
    gateway.assert_serves(RemoteNetworkMode::Relay).await;
}

#[tokio::test]
async fn a_failed_switch_brings_the_previous_mode_back() {
    let _guard = DIRECT_GATE_TEST_MUTEX.lock().await;
    let gateway = Gateway::new().await;
    for (previous, next) in [
        (RemoteNetworkMode::Relay, RemoteNetworkMode::LocalNetwork),
        (RemoteNetworkMode::LocalNetwork, RemoteNetworkMode::Relay),
    ] {
        gateway.switch(previous).await.unwrap();
        let saved = gateway.saved();
        let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut config = gateway.config(next);
        config.port = held.local_addr().unwrap().port();

        let error = gateway
            .server
            .configure_gateway(config)
            .await
            .expect_err("another listener holds the new port");

        assert!(error.contains("Failed to bind"), "{error}");
        assert_eq!(gateway.saved(), saved);
        gateway.assert_serves(previous).await;
    }
}

/// The new mode fails after it bound the port, so that partial start has to release it again.
#[tokio::test]
async fn a_switch_to_an_unavailable_tailscale_brings_the_relay_back() {
    if SystemInterfaceResolver.tailscale_address().is_ok() {
        eprintln!("skipped: this host has an active Tailscale interface");
        return;
    }
    let gateway = Gateway::new().await;
    gateway.switch(RemoteNetworkMode::Relay).await.unwrap();

    let error = gateway
        .switch(RemoteNetworkMode::Tailscale)
        .await
        .expect_err("no Tailscale interface");

    assert!(error.contains("no active Tailscale"), "{error}");
    gateway.assert_serves(RemoteNetworkMode::Relay).await;
}

#[tokio::test]
async fn an_invalid_relay_is_refused_before_the_running_gateway_is_touched() {
    let _guard = DIRECT_GATE_TEST_MUTEX.lock().await;
    let gateway = Gateway::new().await;
    gateway
        .switch(RemoteNetworkMode::LocalNetwork)
        .await
        .unwrap();
    let listener = |gateway: &Gateway| {
        gateway
            .server
            .remote_state
            .primary_listener_epoch
            .load(std::sync::atomic::Ordering::SeqCst)
    };
    let running = listener(&gateway);
    let mut config = gateway.config(RemoteNetworkMode::Relay);
    config.relay_url = Some("http://relay.example.com".into());

    let error = gateway
        .server
        .configure_gateway(config)
        .await
        .expect_err("a plaintext public relay is refused");

    assert!(error.contains("Invalid relay configuration"), "{error}");
    assert_eq!(
        listener(&gateway),
        running,
        "the listener was not restarted"
    );
    gateway.assert_serves(RemoteNetworkMode::LocalNetwork).await;
}

/// A full or read-only data directory must not cost a headless host its gateway at boot. A
/// switch the user asks for reports the save error and leaves the saved mode running.
#[tokio::test]
async fn a_config_that_cannot_be_saved_never_stops_a_restored_gateway() {
    let _guard = DIRECT_GATE_TEST_MUTEX.lock().await;
    let gateway = Gateway::new().await;
    let state = &gateway.server.remote_state;
    *state.config.write() = gateway.config(RemoteNetworkMode::Relay);
    // No platform replaces a directory with the config file, not even for root.
    let config_path = gateway.root.path().join("config.json");
    let _ = std::fs::remove_file(&config_path);
    std::fs::create_dir(&config_path).unwrap();
    assert!(state.persist_config().is_err());

    let restored = gateway
        .server
        .restore_remote_gateway_once(gateway.port)
        .await;

    assert_eq!(restored, None);
    gateway.assert_live(RemoteNetworkMode::Relay).await;

    let error = gateway
        .switch(RemoteNetworkMode::LocalNetwork)
        .await
        .expect_err("the new mode cannot be saved");

    assert!(error.contains("Failed to persist"), "{error}");
    assert!(
        error.contains("previous remote access mode is running"),
        "{error}"
    );
    gateway.assert_live(RemoteNetworkMode::Relay).await;
}
