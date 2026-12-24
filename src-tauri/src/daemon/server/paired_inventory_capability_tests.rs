use super::*;
use crate::paired_host::inventory::{GrantScope, Inventory, Pairing};

/// Handshake and `GetCapabilities` compute capabilities per request, so a fence lifted by a
/// later valid write is advertised again to the next client without a daemon restart.
#[tokio::test]
async fn the_inventory_capability_returns_once_the_fence_lifts() {
    let root = tempfile::tempdir().expect("temp dir");
    let file = root.path().join("paired-hosts.v1.json");
    let mut server = DaemonServer::new();
    server.set_test_pairing_directory(root.path().to_path_buf());
    let advertised = |capabilities: Vec<String>| {
        capabilities
            .iter()
            .any(|capability| capability == "pairedHostInventoryV1")
    };
    assert!(advertised(server.capabilities(true).await));

    // Written by another process while the daemon runs, as `ferryx-cli cloud` does.
    Inventory::open(root.path())
        .unwrap()
        .pair(&Pairing {
            relay_origin: "https://relay.example".into(),
            machine_id: "cloud-box".into(),
            display_label: "Cloud box".into(),
            grant_scope: GrantScope::Machine,
            device_token: "fixture-token-cloud-box".into(),
        })
        .unwrap();
    assert!(
        advertised(server.capabilities(true).await),
        "a valid external write keeps the capability"
    );

    let valid = std::fs::read(&file).unwrap();
    std::fs::write(&file, b"{not json").unwrap();
    assert!(
        !advertised(server.capabilities(true).await),
        "an invalid file withdraws it"
    );
    std::fs::write(&file, &valid).unwrap();
    assert!(
        advertised(server.capabilities(true).await),
        "a valid write re-advertises it"
    );
}
