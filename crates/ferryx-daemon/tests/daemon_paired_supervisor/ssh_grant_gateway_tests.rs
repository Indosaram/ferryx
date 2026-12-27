use super::*;
use ferryx_daemon::remote::auth::DevicePermission;
use ferryx_daemon::remote::server::{DirectGatewayGateStatus, DIRECT_GATE_TEST_MUTEX};
use ferryx_daemon::remote::state::InterfaceResolver;

fn off_server(dir: &Path) -> DaemonServer {
    DaemonServer::new_with_paths(
        Some(dir.join("remote-config.json")),
        Some(dir.join("remote-auth.json")),
    )
}

fn mode_config(mode: RemoteNetworkMode, port: u16) -> RemoteGatewayConfig {
    RemoteGatewayConfig {
        mode,
        port,
        allow_control: true,
        relay_url: None,
    }
}

fn bound(server: &DaemonServer) -> Option<std::net::SocketAddr> {
    server
        .remote_state
        .bound_address
        .read()
        .as_deref()
        .map(|address| address.parse().expect("bound address parses"))
}

/// Starts the grant listener on an OS-assigned port and checks it is loopback-only.
async fn start_grant_gateway(server: &DaemonServer) -> std::net::SocketAddr {
    let port = server
        .ensure_grant_gateway(0)
        .await
        .expect("an Off gateway starts its loopback listener for a grant");
    let address = bound(server).expect("the grant listener records its address");
    assert_eq!(address.port(), port);
    assert_eq!(
        address.ip(),
        std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
        "the grant listener binds 127.0.0.1 only"
    );
    assert!(*server.remote_state.is_running.read());
    address
}

#[tokio::test]
async fn grant_on_an_off_gateway_starts_only_the_loopback_listener() {
    let _guard = DIRECT_GATE_TEST_MUTEX.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let server = off_server(dir.path());
    let config_path = dir.path().join("remote-config.json");
    let saved_config = std::fs::read(&config_path).ok();
    assert_eq!(
        server.remote_state.config.read().mode,
        RemoteNetworkMode::Off
    );

    let address = start_grant_gateway(&server).await;

    assert_eq!(
        server.remote_state.config.read().mode,
        RemoteNetworkMode::Off,
        "the saved mode stays Off"
    );
    assert_eq!(
        std::fs::read(&config_path).ok(),
        saved_config,
        "the grant listener persists nothing"
    );
    assert!(matches!(
        server
            .remote_server_handle
            .lock()
            .as_ref()
            .map(|handle| &handle.gate_status),
        Some(DirectGatewayGateStatus::LoopbackOnly)
    ));
    assert!(
        server.remote_state.published_origins.read().is_empty(),
        "a loopback-only gateway advertises no direct origin"
    );
    tokio::net::TcpStream::connect(address)
        .await
        .expect("the grant listener accepts on loopback");
    if let Ok(lan) = ferryx_daemon::remote::state::SystemInterfaceResolver.local_network_address() {
        assert!(
            tokio::net::TcpStream::connect((lan, address.port()))
                .await
                .is_err(),
            "the grant listener must not accept on the non-loopback address {lan}"
        );
    }
    assert_eq!(
        server.ensure_grant_gateway(0).await,
        Ok(address.port()),
        "a second grant reuses the running listener"
    );

    server
        .configure_gateway(mode_config(RemoteNetworkMode::Off, 0))
        .await
        .unwrap();
}

#[tokio::test]
async fn grant_refuses_a_configured_mode_whose_gateway_is_down() {
    let dir = tempfile::tempdir().unwrap();
    let server = off_server(dir.path());
    for mode in [
        RemoteNetworkMode::LocalNetwork,
        RemoteNetworkMode::Tailscale,
        RemoteNetworkMode::Relay,
    ] {
        server.remote_state.config.write().mode = mode;
        let refused = server.ensure_grant_gateway(0).await;
        assert!(
            matches!(refused, Err(("REMOTE_GATEWAY_OFF", _))),
            "{mode:?}: {refused:?}"
        );
        assert!(!*server.remote_state.is_running.read());
        assert!(server.remote_server_handle.lock().is_none());
    }
}

#[tokio::test]
async fn configuring_local_network_replaces_the_grant_listener_on_its_port() {
    let _guard = DIRECT_GATE_TEST_MUTEX.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let server = off_server(dir.path());
    let grant = start_grant_gateway(&server).await;

    server
        .configure_gateway(mode_config(RemoteNetworkMode::LocalNetwork, grant.port()))
        .await
        .expect("LocalNetwork binds the port the grant listener released");

    assert_eq!(
        server.remote_state.config.read().mode,
        RemoteNetworkMode::LocalNetwork
    );
    assert!(*server.remote_state.is_running.read());
    assert_eq!(bound(&server), Some(grant));
    let persisted = std::fs::read_to_string(dir.path().join("remote-config.json"))
        .expect("the configured mode is persisted");
    assert!(persisted.contains("localNetwork"), "{persisted}");
    tokio::net::TcpStream::connect(grant)
        .await
        .expect("the LocalNetwork gateway serves loopback");

    server
        .configure_gateway(mode_config(RemoteNetworkMode::Off, 0))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_failed_switch_from_off_brings_the_grant_listener_back() {
    let _guard = DIRECT_GATE_TEST_MUTEX.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let server = off_server(dir.path());
    let grant = start_grant_gateway(&server).await;
    let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let held_port = held.local_addr().unwrap().port();

    let error = server
        .configure_gateway(mode_config(RemoteNetworkMode::LocalNetwork, held_port))
        .await
        .expect_err("another listener holds the new port");

    assert!(error.contains("Failed to bind"), "{error}");
    assert_eq!(
        server.remote_state.config.read().mode,
        RemoteNetworkMode::Off
    );
    assert_eq!(bound(&server), Some(grant));
    tokio::net::TcpStream::connect(grant)
        .await
        .expect("SSH-paired devices still reach the grant listener");

    server
        .configure_gateway(mode_config(RemoteNetworkMode::Off, 0))
        .await
        .unwrap();
}

#[tokio::test]
async fn configuring_off_stops_the_grant_listener() {
    let _guard = DIRECT_GATE_TEST_MUTEX.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let server = off_server(dir.path());
    let grant = start_grant_gateway(&server).await;

    server
        .configure_gateway(mode_config(RemoteNetworkMode::Off, 0))
        .await
        .unwrap();

    assert!(!*server.remote_state.is_running.read());
    assert_eq!(bound(&server), None);
    assert!(server.remote_server_handle.lock().is_none());
    assert!(
        tokio::net::TcpStream::connect(grant).await.is_err(),
        "the grant listener's socket is closed"
    );
    assert_eq!(
        server.remote_state.config.read().mode,
        RemoteNetworkMode::Off
    );
}

/// Pairs an attach-bound machine device the way an SSH login grant exchange does.
fn link_ssh_device(server: &DaemonServer) {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let auth = &server.remote_state.auth_manager;
    let token = auth
        .issue_ssh_login_grant(&STANDARD.encode([7u8; 32]))
        .unwrap();
    let (_, device) = auth
        .exchange_pairing_code_from(&token, "Ferryx Desktop", None, None, None)
        .unwrap();
    assert!(device.ssh_login_grant);
}

/// A reopened daemon whose only Machine device with an attach key never came from an SSH
/// grant must not open the loopback listener.
async fn assert_reopened_off_daemon_restores_nothing(dir: &Path) {
    let server = off_server(dir);
    assert!(!server
        .remote_state
        .auth_manager
        .holds_live_ssh_login_grant_device());
    assert_eq!(server.restore_remote_gateway_once(0).await, None);
    assert_eq!(bound(&server), None);
    assert!(server.remote_server_handle.lock().is_none());
}

#[tokio::test]
async fn a_pin_paired_machine_device_does_not_restore_the_grant_listener() {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let dir = tempfile::tempdir().unwrap();
    {
        let server = off_server(dir.path());
        let auth = &server.remote_state.auth_manager;
        let code = auth
            .issue_test_grant(
                DevicePermission::Control,
                ferryx_daemon::remote::auth::DeviceAccessScope::Machine,
            )
            .unwrap();
        let key = STANDARD.encode([9u8; 32]);
        let (_, device) = auth
            .exchange_pairing_code_from(&code, "Phone", None, Some(&key), None)
            .unwrap();
        assert!(device.attach_public_key.is_some() && !device.ssh_login_grant);
    }
    assert_reopened_off_daemon_restores_nothing(dir.path()).await;
}

#[tokio::test]
async fn an_account_grant_device_does_not_restore_the_grant_listener() {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let dir = tempfile::tempdir().unwrap();
    {
        let server = off_server(dir.path());
        let auth = &server.remote_state.auth_manager;
        let token = "account-grant-capability-token-for-the-restore-test";
        auth.register_account_machine_capability(
            token,
            DevicePermission::Control,
            ferryx_daemon::remote::auth::DeviceAccessScope::Machine,
            Some(STANDARD.encode([5u8; 32])),
            Some("account-machine".into()),
        )
        .unwrap();
        let (_, device) = auth
            .exchange_pairing_code_from(token, "Laptop", None, None, None)
            .unwrap();
        assert!(device.attach_public_key.is_some() && !device.ssh_login_grant);
    }
    assert_reopened_off_daemon_restores_nothing(dir.path()).await;
}

/// Delivers a machine grant of the account to `server`, as the relay control channel does when
/// another device of the owner pairs with this machine.
fn deliver_account_grant(server: &DaemonServer, account_vouched: bool) {
    use ferryx_daemon::remote::account_protocol::{
        AccountGrantOffer, AccountGrantOfferEnvelope, AccountGrantScope,
    };
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let secret = x25519_dalek::StaticSecret::random_from_rng(rand::rngs::OsRng);
    let attach = ferryx_daemon::remote::attach_identity::AttachIdentity {
        public_key: STANDARD.encode(x25519_dalek::PublicKey::from(&secret).as_bytes()),
        private_key: STANDARD.encode(secret.to_bytes()),
    };
    let offer = AccountGrantOffer {
        grant_id: "grant-1".into(),
        machine_id: "first".into(),
        enrollment_epoch: "1".into(),
        pairing_token: uuid::Uuid::new_v4().simple().to_string().repeat(2),
        device_label: "second".into(),
        installation_id: "second-install".into(),
        grant_scope: AccountGrantScope::Machine,
        expires_at: 600,
        device_attach_public_key: STANDARD.encode([9u8; 32]),
        account_machine_id: None,
    };
    let plaintext = serde_json::to_vec(&offer).unwrap();
    let sealed =
        ferryx_daemon::remote::sealed_offer::seal_offer(&attach.public_key, "first", "1", &plaintext)
            .unwrap();
    let envelope = AccountGrantOfferEnvelope {
        machine_id: "first".into(),
        enrollment_epoch: "1".into(),
        sealed: STANDARD.encode(sealed),
    };
    ferryx_daemon::account::offer_sink::apply_grant_offer(
        &server.remote_state.auth_manager,
        &attach,
        "first",
        "1",
        &envelope,
        account_vouched,
        1,
    )
    .unwrap();
}

fn a_pass_that_found_a_peer() -> ferryx_daemon::paired_host::account_reconcile::ReconcileReport {
    ferryx_daemon::paired_host::account_reconcile::ReconcileReport {
        already_usable: vec!["second".into()],
        ..Default::default()
    }
}

/// The machine that enrolled first starts with no peer; the next pass is an hour away when the
/// second machine pairs with it.
#[tokio::test]
async fn the_first_account_peer_opens_agent_control_before_the_next_pass() {
    let dir = tempfile::tempdir().unwrap();
    let server = Arc::new(off_server(dir.path()));
    let policy = Arc::clone(&server.remote_state.agent_control_policy);
    assert!(!policy.enabled(), "a machine without a peer stays closed");
    let mut switch = policy.subscribe();
    let passes = server.spawn_account_reconcile(Duration::from_secs(3600));

    deliver_account_grant(&server, true);

    tokio::time::timeout(Duration::from_secs(60), switch.wait_for(|on| *on))
        .await
        .expect("the peer opens agent control, not the next pass")
        .unwrap();
    assert!(
        off_server(dir.path())
            .remote_state
            .agent_control_policy
            .enabled(),
        "saved for the next start"
    );
    passes.abort();
}

/// The owner turns agent control off; neither a peer, a pass nor a restart turns it on again.
#[tokio::test]
async fn an_owner_who_turned_agent_control_off_keeps_it_off() {
    let dir = tempfile::tempdir().unwrap();
    let server = off_server(dir.path());
    let enabled = |server: &DaemonServer| server.remote_state.agent_control_policy.enabled();
    server
        .reconcile_and_open_account_machines(async { a_pass_that_found_a_peer() })
        .await;
    assert!(enabled(&server), "a paired machine opens by itself");

    server
        .remote_state
        .set_agent_control(false, Vec::new())
        .unwrap();
    assert!(!server.open_agent_control_for_account().await);
    server
        .reconcile_and_open_account_machines(async { a_pass_that_found_a_peer() })
        .await;
    assert!(!enabled(&server), "a pass kept the owner's choice");

    let restarted = off_server(dir.path());
    restarted
        .reconcile_and_open_account_machines(async { a_pass_that_found_a_peer() })
        .await;
    assert!(!enabled(&restarted), "so did a pass after a restart");
}

/// Anyone who can seal an offer to this machine's key can send one; only the account's
/// signature makes it a peer.
#[tokio::test]
async fn a_grant_the_account_did_not_sign_is_no_peer() {
    let dir = tempfile::tempdir().unwrap();
    let server = off_server(dir.path());
    let admitted = server.remote_state.auth_manager.account_peer_admitted();
    deliver_account_grant(&server, false);
    assert!(futures_util::FutureExt::now_or_never(admitted.notified()).is_none());
    deliver_account_grant(&server, true);
    assert!(futures_util::FutureExt::now_or_never(admitted.notified()).is_some());
}

#[test]
fn a_device_stored_without_the_ssh_grant_field_loads_as_not_ssh() {
    let device = ferryx_daemon::remote::auth::DeviceInfo {
        id: "d".into(),
        name: "n".into(),
        permission: DevicePermission::Control,
        access_scope: ferryx_daemon::remote::auth::DeviceAccessScope::Machine,
        created_at: 1,
        last_seen_at: 1,
        revoked: false,
        installation_id: None,
        attach_public_key: None,
        account_machine_id: None,
        ssh_login_grant: false,
    };
    let stored = serde_json::to_value(&device).unwrap();
    assert!(
        stored.get("sshLoginGrant").is_none(),
        "a false flag is not written, so older builds see the record they always did"
    );
    let loaded: ferryx_daemon::remote::auth::DeviceInfo = serde_json::from_value(stored).unwrap();
    assert!(!loaded.ssh_login_grant);
}

#[tokio::test]
async fn configuring_off_during_a_boot_restore_leaves_no_listener() {
    let _guard = DIRECT_GATE_TEST_MUTEX.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let server = Arc::new(off_server(dir.path()));
    server.remote_state.config.write().mode = RemoteNetworkMode::LocalNetwork;
    // Hold the configure lock as a racing configure does, let the restore start, then turn
    // the mode Off before releasing the lock.
    let configure = server.remote_configure_lock.lock().await;
    let restoring = Arc::clone(&server);
    let restore = tokio::spawn(async move { restoring.restore_remote_gateway_once(0).await });
    tokio::task::yield_now().await;
    server.remote_state.config.write().mode = RemoteNetworkMode::Off;
    drop(configure);
    assert_eq!(restore.await.unwrap(), None);
    assert!(!*server.remote_state.is_running.read());
    assert!(server.remote_server_handle.lock().is_none());
}

#[tokio::test]
async fn boot_with_off_and_a_linked_ssh_device_restores_only_the_loopback_listener() {
    let _guard = DIRECT_GATE_TEST_MUTEX.lock().await;
    let dir = tempfile::tempdir().unwrap();
    link_ssh_device(&off_server(dir.path()));
    // A restarted or handed-over daemon reloads the device from the same auth store.
    let server = off_server(dir.path());
    assert_eq!(server.restore_remote_gateway_once(0).await, None);
    let address = bound(&server).expect("the grant listener is restored");
    assert_eq!(
        address.ip(),
        std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
    );
    assert_eq!(
        server.remote_state.config.read().mode,
        RemoteNetworkMode::Off
    );
    assert!(!dir.path().join("remote-config.json").exists());
    // A second restore pass keeps the running listener.
    assert_eq!(server.restore_remote_gateway_once(0).await, None);
    assert_eq!(bound(&server), Some(address));
    tokio::net::TcpStream::connect(address).await.unwrap();
    server
        .configure_gateway(mode_config(RemoteNetworkMode::Off, 0))
        .await
        .unwrap();
}

#[tokio::test]
async fn boot_with_off_and_no_linked_device_starts_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let server = off_server(dir.path());
    assert_eq!(server.restore_remote_gateway_once(0).await, None);
    assert!(!*server.remote_state.is_running.read());
    assert!(server.remote_server_handle.lock().is_none());
}

#[tokio::test]
async fn boot_with_local_network_restores_the_saved_mode() {
    let _guard = DIRECT_GATE_TEST_MUTEX.lock().await;
    let dir = tempfile::tempdir().unwrap();
    off_server(dir.path())
        .configure_gateway(mode_config(RemoteNetworkMode::LocalNetwork, 0))
        .await
        .unwrap();
    let server = off_server(dir.path());
    assert_eq!(
        server.remote_state.config.read().mode,
        RemoteNetworkMode::LocalNetwork
    );
    assert_eq!(server.restore_remote_gateway_once(0).await, None);
    assert!(*server.remote_state.is_running.read());
    assert!(server.remote_server_handle.lock().is_some());
    server
        .configure_gateway(mode_config(RemoteNetworkMode::Off, 0))
        .await
        .unwrap();
}
