use super::*;
use crate::paired_host::{
    inventory::{AuthStatus, MigrationReceipt},
    service::{PairRequest, Secret},
};

/// Serves the daemon's request loop in process, whose unoptimized poll frame overflows a 2 MiB
/// worker stack; like the daemon itself it runs on
/// [`crate::cli::DAEMON_WORKER_STACK_BYTES`] workers, whatever `RUST_MIN_STACK` says.
#[test]
fn native_daemon_relay_inventory_roundtrip() {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_stack_size(crate::cli::DAEMON_WORKER_STACK_BYTES)
        .enable_all()
        .build()
        .unwrap()
        .block_on(native_daemon_relay_inventory_roundtrip_body());
}

async fn native_daemon_relay_inventory_roundtrip_body() {
    let root = tempfile::tempdir().unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(60), exercise(root.path())).await;
    let path = root.path().to_owned();
    root.close().unwrap();
    eprintln!(
        "A13 cleanup private_root={} absent={}",
        path.display(),
        !path.exists()
    );
    outcome.unwrap().unwrap();
}
struct GatewayGuard(Arc<DaemonServer>);
impl Drop for GatewayGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.0.remote_server_handle.lock().take() {
            handle.stop();
        }
    }
}
async fn exercise(root: &Path) -> anyhow::Result<()> {
    use anyhow::{ensure, Context};
    let data = root.join("data");
    fs::create_dir_all(&data)?;
    let mut daemon =
        DaemonServer::new_with_paths(Some(data.join("config")), Some(data.join("auth")));
    daemon.paired_hosts =
        crate::paired_host::service::PairedHostService::open_test_loopback(data.clone());
    let daemon = Arc::new(daemon);
    let _gateway_guard = GatewayGuard(Arc::clone(&daemon));
    let socket = root.join("native.sock");
    let listener = tokio::net::UnixListener::bind(&socket)?;
    let owner = Arc::clone(&daemon);
    let mut tasks = tokio::task::JoinSet::new();
    tasks.spawn(async move {
        let mut clients = tokio::task::JoinSet::new();
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    let owner = Arc::clone(&owner);
                    clients.spawn(async move { owner.handle_client(stream).await });
                }
                Err(error) => return Err(error),
            }
        }
    });
    let relay_state = crate::remote::relay_server::RelayState::new_with_key_store(
        vec![],
        root.join("relay-keys.json"),
    )
    .map_err(anyhow::Error::msg)?;
    let relay_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let origin = format!("http://{}", relay_listener.local_addr()?);
    tasks.spawn(async move {
        axum::serve(
            relay_listener,
            crate::remote::relay_server::relay_router(relay_state)
                .into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
    });
    let result = async {
        daemon.configure_gateway(RemoteGatewayConfig { mode: RemoteNetworkMode::Relay, port: 0,
            relay_url: Some(origin.clone()), ..Default::default() }).await.map_err(anyhow::Error::msg)?;
        let client = crate::daemon::client::DaemonClient::new_with_socket(socket.clone());
        ensure!(client.paired_host_list().await.map_err(|e| anyhow::anyhow!(e.code))?.is_empty(), "new inventory not empty");
        let coordinator = daemon.remote_state.relay_pairing.read().as_ref()
            .map(|p| p.coordinator.clone()).context("published relay coordinator")?;
        let issue = |scope| {
            let coordinator = coordinator.clone();
            async move {
                // The existing issuer does not receive relay-consumed notifications.
                // Explicitly expire its completed PIN before the next issuance.
                if coordinator.state() == crate::remote::protocol::PairingState::Ready {
                    coordinator.transition(crate::remote::protocol::PairingState::Expired)?;
                }
                coordinator.generate_scoped_pairing(Duration::from_secs(60), DevicePermission::Control, scope).await
            }
        };
        let first = issue(crate::remote::auth::DeviceAccessScope::Machine).await.map_err(anyhow::Error::msg)?;
        let host = client.paired_host_pair(PairRequest { relay_origin: origin.clone(), pin: Secret(first.pin), display_label: "Fixture host".into() })
            .await.map_err(|e| anyhow::anyhow!(e.code))?;
        ensure!(host.generation.0 == 1 && host.auth_status == AuthStatus::Paired, "first adoption mismatch");
        // An independent gateway on the same relay establishes real credential isolation.
        let other_data = root.join("other");
        fs::create_dir_all(&other_data)?;
        let other = Arc::new(DaemonServer::new_with_paths(Some(other_data.join("config")), Some(other_data.join("auth"))));
        let _other_guard = GatewayGuard(Arc::clone(&other));
        other.configure_gateway(RemoteGatewayConfig { mode: RemoteNetworkMode::Relay, port: 0,
            relay_url: Some(origin.clone()), ..Default::default() }).await.map_err(anyhow::Error::msg)?;
        let other_coordinator = other.remote_state.relay_pairing.read().as_ref().map(|p| p.coordinator.clone()).context("other coordinator")?;
        let other_pin = other_coordinator.generate_scoped_pairing(Duration::from_secs(60), DevicePermission::Control,
            crate::remote::auth::DeviceAccessScope::Machine).await.map_err(anyhow::Error::msg)?;
        let other_host = client.paired_host_pair(PairRequest { relay_origin: origin.clone(), pin: Secret(other_pin.pin), display_label: "Other host".into() })
            .await.map_err(|e| anyhow::anyhow!(e.code))?;
        ensure!(other_host.host_id != host.host_id, "gateway identities aliased");
        let other_lease = daemon.paired_hosts.test_capture(other_host.host_id.clone(), other_host.generation).await.map_err(|e| anyhow::anyhow!(e.code))?;
        client.paired_host_forget(other_host.host_id.clone(), other_host.generation).await.map_err(|e| anyhow::anyhow!(e.code))?;
        ensure!(other_lease.token().is_err(), "other forget did not cancel its lease");
        ensure!(client.paired_host_read(MigrationReceipt { host_id: host.host_id.clone(), generation: host.generation }).await.map_err(|e| anyhow::anyhow!(e.code))? == host, "cross-host forget mutated first host");
        ensure!(!other.remote_state.auth_manager.list_devices().is_empty(), "other forget revoked remote grant");
        let lease = daemon.paired_hosts.test_capture(host.host_id.clone(), host.generation).await.map_err(|e| anyhow::anyhow!(e.code))?;
        let mut cancelled = lease.cancellation();
        let token = lease.token()?.to_owned();
        let migrate_err = client.paired_host_migrate_legacy(crate::paired_host::service::MigrationRequest {
            relay_origin: origin.clone(), machine_id: host.machine_id.clone(), display_label: host.display_label.clone(), device_token: Secret(token.clone()),
        }).await.unwrap_err();
        ensure!(migrate_err.code == "REPAIR_REQUIRED", "legacy plaintext migration must be refused with REPAIR_REQUIRED");
        ensure!(client.paired_host_read(MigrationReceipt { host_id: host.host_id.clone(), generation: host.generation }).await.map_err(|e| anyhow::anyhow!(e.code))? == host, "rejected migration mutated host");
        let serialized = serde_json::to_string(&host)?;
        ensure!(!serialized.contains(&token) && !serialized.contains("deviceToken"), "native projection leaked credential");
        use std::os::unix::fs::PermissionsExt;
        ensure!(fs::metadata(data.join("paired-hosts.v1.json"))?.permissions().mode() & 0o777 == 0o600, "credential file not private");
        ensure!(fs::metadata(&data)?.permissions().mode() & 0o777 == 0o700, "credential directory not private");
        let second = issue(crate::remote::auth::DeviceAccessScope::Machine).await.map_err(anyhow::Error::msg)?;
        let repaired = client.paired_host_pair(PairRequest { relay_origin: origin.clone(), pin: Secret(second.pin), display_label: "Fixture host".into() })
            .await.map_err(|e| anyhow::anyhow!(e.code))?;
        ensure!(repaired.generation.0 == 2 && repaired.host_id == host.host_id, "re-pair identity/generation mismatch");
        cancelled.changed().await?;
        ensure!(*cancelled.borrow() && lease.token().is_err(), "lease not cancelled");
        ensure!(client.paired_host_forget(host.host_id.clone(), host.generation).await.unwrap_err().code == "PAIRED_HOST_STALE_GENERATION", "stale forget admitted");
        let receipt = MigrationReceipt { host_id: repaired.host_id.clone(), generation: repaired.generation };
        ensure!(client.paired_host_read(receipt).await.map_err(|e| anyhow::anyhow!(e.code))? == repaired, "durable readback mismatch");
        let restart = crate::paired_host::service::PairedHostService::open_test_loopback(data.clone());
        // A restarted service has probed nothing yet, so it truthfully reports the host not online.
        let restarted = crate::paired_host::inventory::HostView { online: false, ..repaired.clone() };
        ensure!(restart.list().await.map_err(|e| anyhow::anyhow!(e.code))? == vec![restarted], "restart persistence mismatch");
        drop(restart);
        let migration = crate::paired_host::service::MigrationRequest { relay_origin: origin.clone(), machine_id: repaired.machine_id.clone(), display_label: repaired.display_label.clone(), device_token: Secret(token.clone()) };
        ensure!(client.paired_host_migrate_legacy(migration).await.unwrap_err().code == "REPAIR_REQUIRED", "old credential replaced re-pair");
        ensure!(client.paired_host_list().await.map_err(|e| anyhow::anyhow!(e.code))? == vec![repaired.clone()], "failed migration damaged inventory");
        let mirror = issue(crate::remote::auth::DeviceAccessScope::Mirror).await.map_err(anyhow::Error::msg)?;
        let mirrored = client.paired_host_pair(PairRequest { relay_origin: origin.clone(), pin: Secret(mirror.pin), display_label: "Fixture host".into() })
            .await.map_err(|e| anyhow::anyhow!(e.code))?;
        ensure!(mirrored.generation.0 == 3 && mirrored.auth_status == AuthStatus::NeedsMachineGrant, "mirror elevated");
        client.paired_host_forget(mirrored.host_id, mirrored.generation).await.map_err(|e| anyhow::anyhow!(e.code))?;
        ensure!(client.paired_host_list().await.map_err(|e| anyhow::anyhow!(e.code))?.is_empty(), "forget retained local host");
        ensure!(!daemon.remote_state.auth_manager.list_devices().is_empty(), "forget revoked remote devices");
        eprintln!("A13 real_uds=true relay_pair_exchange=true scope_negotiation=true re_pair=1,2,3 stale_forget=rejected lease_cancelled=true durable_readback=true restart=true failed_migration_preserved=true local_forget=true cross_host_isolation=true modes=700,600");
        Ok::<_, anyhow::Error>(())
    }.await;
    if let Some(handle) = daemon.remote_server_handle.lock().take() {
        handle.stop();
    }
    tasks.shutdown().await;
    drop(daemon);
    fs::remove_file(socket)?;
    result
}
