use std::time::Duration;

use serde_json::json;

use super::*;

#[test]
fn backoff_doubles_from_the_interval_and_stops_at_the_cap() {
    assert_eq!(backoff(1), SYNC_INTERVAL);
    assert_eq!(backoff(2), SYNC_INTERVAL * 2);
    assert_eq!(backoff(3), SYNC_INTERVAL * 4);
    assert_eq!(backoff(30), MAX_BACKOFF);
    assert_eq!(backoff(u32::MAX), MAX_BACKOFF);
    assert!(MAX_BACKOFF >= Duration::from_secs(60));
}

#[test]
fn a_revoked_host_row_is_recognised_and_an_active_one_is_not() {
    let rows = json!([
        { "deviceId": "a", "revokedAt": null },
        { "deviceId": "b", "revokedAt": 1_700_000_000 },
    ]);
    assert!(!device_revoked(&rows, "a"));
    assert!(device_revoked(&rows, "b"));
    assert!(!device_revoked(&rows, "missing"));
}

#[test]
fn links_round_trip_and_an_unreadable_file_reads_as_empty() {
    let home = tempfile::tempdir().unwrap();
    assert_eq!(load_links(home.path()), Links::default());
    let mut links = Links::default();
    links.hosts.insert(
        "host-1".to_owned(),
        HostLink {
            host_device_id: "device-1".to_owned(),
            generation: "3".to_owned(),
            removed: true,
        },
    );
    save_links(home.path(), &links).unwrap();
    assert_eq!(load_links(home.path()), links);
    std::fs::write(home.path().join(LINKS_FILE), b"{not json").unwrap();
    assert_eq!(load_links(home.path()), Links::default());
}

#[test]
fn a_failure_schedules_a_retry_and_a_success_clears_it() {
    let host = "auto-sync-test-host";
    record(host, Err("HOST_UNSUPPORTED".to_owned()));
    assert!(!is_due(host));
    {
        let hosts = coordinator().hosts.lock().unwrap();
        let state = hosts.get(host).unwrap();
        assert_eq!(state.last_error.as_deref(), Some("HOST_UNSUPPORTED"));
        assert_eq!(state.failures, 1);
    }
    record(host, Ok(()));
    assert!(is_due(host));
    let hosts = coordinator().hosts.lock().unwrap();
    let state = hosts.get(host).unwrap();
    assert!(state.last_error.is_none());
    assert!(state.last_sync_at_ms.is_some());
}

#[tokio::test]
async fn sync_now_clears_every_backoff() {
    let host = "auto-sync-now-host";
    record(host, Err("TIMEOUT".to_owned()));
    assert!(!is_due(host));
    let home = tempfile::tempdir().unwrap();
    let reply = try_dispatch(home.path(), "sync.now", None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reply, json!({ "ok": true }));
    assert!(is_due(host));
    assert!(try_dispatch(home.path(), "items.list", None)
        .await
        .is_none());
}

#[test]
fn capability_probing_gates_causal_sync_on_host_and_signed_intro() {
    assert!(!capabilities_include(
        &json!({ "capabilities": ["vaultSyncV1"] }),
        VAULT_CAUSAL_CAPABILITY
    ));
    assert!(capabilities_include(
        &json!({ "capabilities": ["vaultSyncV1", "vaultCausalV1"] }),
        VAULT_CAUSAL_CAPABILITY
    ));
    assert!(!capabilities_include(
        &json!({}),
        VAULT_CAUSAL_CAPABILITY
    ));

    let legacy_intro = VaultDeviceIntroV1 {
        sender_device_id: "dev-1".to_owned(),
        devices: Vec::new(),
        signature_b64: String::new(),
        capabilities: None,
    };
    assert!(!intro_supports_causal(&legacy_intro));

    let causal_intro = VaultDeviceIntroV1 {
        capabilities: Some(vec!["vaultSyncV1".to_owned(), "vaultCausalV1".to_owned()]),
        ..legacy_intro
    };
    assert!(intro_supports_causal(&causal_intro));
}
