//! HTTP route tests for remote vault lease device binding and live revocation streaming.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

#[cfg(target_os = "linux")]
use keyferryx_core::lease::{ArgSlot, ExecLeaseInput, LeasePurpose};
#[cfg(target_os = "linux")]
use keyferryx_core::presence::{PresenceMethod, ScriptedPresence};
use uuid::Uuid;

use crate::daemon::server::DaemonServer;
use crate::remote::attach_identity::load_or_generate_attach_identity;
use crate::remote::auth::{DeviceAccessScope, DevicePermission};
use crate::remote::machine_protocol::ErrorEnvelope;
use crate::remote::server::create_remote_router;
use crate::remote::state::RemoteGatewayState;
#[cfg(target_os = "linux")]
use crate::vault::broker_host::{VaultBrokerHost, VaultBrokerSlot};
#[cfg(target_os = "linux")]
use crate::vault::remote_lease::test_support::{
    allow_file_identity, exec_invocation, find_printenv, seal_test_grant, TestGrantSpec,
};
use crate::vault::remote_lease::VaultLeaseRequestV1;
#[cfg(target_os = "linux")]
use crate::vault::remote_lease::{
    now_unix_secs, run_revocation_ndjson_stream, RemoteLeaseError, RemoteVaultBroker,
};

fn issue_machine_token(
    state: &RemoteGatewayState,
    attach_public_key: Option<String>,
    account_machine_id: Option<String>,
) -> (String, String) {
    let pairing_token = format!("pair-{}", Uuid::new_v4());
    state
        .auth_manager
        .register_account_machine_capability(
            &pairing_token,
            DevicePermission::Control,
            DeviceAccessScope::Machine,
            attach_public_key,
            account_machine_id,
        )
        .unwrap();
    let (bearer, device) = state
        .auth_manager
        .exchange_pairing_code(&pairing_token, "remote-test-device")
        .unwrap();
    (bearer, device.id)
}

async fn spawn_router(
    state: Arc<RemoteGatewayState>,
) -> (
    SocketAddr,
    tokio::sync::oneshot::Sender<()>,
    tokio::task::JoinHandle<()>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let handle = tokio::spawn(async move {
        axum::serve(listener, create_remote_router(state))
            .with_graceful_shutdown(async {
                let _ = stop_rx.await;
            })
            .await
            .unwrap();
    });
    (addr, stop_tx, handle)
}

async fn assert_error_status(resp: reqwest::Response, expected_status: u16, expected_code: &str) {
    assert_eq!(resp.status().as_u16(), expected_status);
    let err: ErrorEnvelope = serde_json::from_slice(&resp.bytes().await.unwrap()).unwrap();
    assert_eq!(err.error.code, expected_code);
}

fn sample_lease_request(
    remote_machine_id: &str,
    remote_attach_pubkey_b64: &str,
) -> VaultLeaseRequestV1 {
    VaultLeaseRequestV1 {
        item: Uuid::new_v4().to_string(),
        pin: "http-binding-test".to_owned(),
        reason: "http binding test".to_owned(),
        remote_machine_id: remote_machine_id.to_owned(),
        remote_attach_pubkey_b64: remote_attach_pubkey_b64.to_owned(),
    }
}

#[tokio::test]
async fn vault_lease_route_rejects_identity_mismatches_and_missing_attach_key_before_vault() {
    let root = tempfile::tempdir().unwrap();
    let server = DaemonServer::new_with_paths(
        Some(root.path().join("data/config")),
        Some(root.path().join("data/auth")),
    );
    let state = server.remote_state().clone();
    let remote_identity = load_or_generate_attach_identity(&root.path().join("remote")).unwrap();
    let attacker_identity =
        load_or_generate_attach_identity(&root.path().join("attacker")).unwrap();

    let (enrolled_token, _) = issue_machine_token(
        &state,
        Some(remote_identity.public_key.clone()),
        Some("enrolled-machine-1".to_owned()),
    );
    let (fallback_token, fallback_device_id) =
        issue_machine_token(&state, Some(remote_identity.public_key.clone()), None);
    let (no_key_token, no_key_device_id) = issue_machine_token(&state, None, None);

    let (addr, stop_tx, http_server) = spawn_router(Arc::clone(&state)).await;
    let client = reqwest::Client::builder()
        .no_proxy()
        .pool_max_idle_per_host(0)
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let url = format!("http://{addr}/api/v1/vault/lease");

    let cases = [
        (
            &enrolled_token,
            "spoofed-machine",
            remote_identity.public_key.as_str(),
            403,
            "MACHINE_IDENTITY_MISMATCH",
        ),
        (
            &enrolled_token,
            "enrolled-machine-1",
            attacker_identity.public_key.as_str(),
            403,
            "ATTACH_KEY_MISMATCH",
        ),
        (
            &fallback_token,
            "not-fallback-device",
            remote_identity.public_key.as_str(),
            403,
            "MACHINE_IDENTITY_MISMATCH",
        ),
        (
            &no_key_token,
            no_key_device_id.as_str(),
            remote_identity.public_key.as_str(),
            403,
            "ATTACH_KEY_MISSING",
        ),
        (
            &fallback_token,
            fallback_device_id.as_str(),
            remote_identity.public_key.as_str(),
            503,
            "BROKER_UNAVAILABLE",
        ),
    ];
    for (token, machine_id, pubkey, expected_status, expected_code) in cases {
        let resp = client
            .post(&url)
            .bearer_auth(token)
            .json(&sample_lease_request(machine_id, pubkey))
            .send()
            .await
            .unwrap();
        assert_error_status(resp, expected_status, expected_code).await;
    }

    drop(client);
    let _ = stop_tx.send(());
    http_server.await.unwrap();
    state.finish_agent_stamp_writer();
}

#[tokio::test]
async fn vault_lease_routes_require_machine_scope_and_control_and_answer_bad_queries_in_json() {
    let root = tempfile::tempdir().unwrap();
    let server = DaemonServer::new_with_paths(
        Some(root.path().join("data/config")),
        Some(root.path().join("data/auth")),
    );
    let state = server.remote_state().clone();
    let identity = load_or_generate_attach_identity(&root.path().join("remote")).unwrap();
    let mirror_code = state
        .auth_manager
        .issue_mirror_test_grant(DevicePermission::Control);
    let (mirror_token, mirror) = state
        .auth_manager
        .exchange_pairing_code(&mirror_code, "phone")
        .unwrap();
    // Pairing never issues a view-only machine device; one persisted by an older build is forced.
    let (view_token, view_id) =
        issue_machine_token(&state, Some(identity.public_key.clone()), None);
    state
        .auth_manager
        .force_device_permission(&view_id, DevicePermission::View);
    let view = state
        .auth_manager
        .list_devices()
        .into_iter()
        .find(|device| device.id == view_id)
        .unwrap();
    let (control_token, _) = issue_machine_token(&state, Some(identity.public_key.clone()), None);

    let (addr, stop_tx, http_server) = spawn_router(Arc::clone(&state)).await;
    let client = reqwest::Client::builder()
        .no_proxy()
        .pool_max_idle_per_host(0)
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let lease_url = format!("http://{addr}/api/v1/vault/lease");
    let page_url = format!("http://{addr}/api/v1/vault/revocations/page?after=0");
    for (token, device) in [(&mirror_token, &mirror), (&view_token, &view)] {
        let resp = client
            .post(&lease_url)
            .bearer_auth(token)
            .json(&sample_lease_request(&device.id, &identity.public_key))
            .send()
            .await
            .unwrap();
        assert_error_status(resp, 403, "MACHINE_ACCESS_REQUIRED").await;
        let resp = client
            .get(&page_url)
            .bearer_auth(token)
            .send()
            .await
            .unwrap();
        assert_error_status(resp, 403, "MACHINE_ACCESS_REQUIRED").await;
    }
    for bad in ["", "?after=x", "?after=0&cursor=1"] {
        let resp = client
            .get(format!("http://{addr}/api/v1/vault/revocations/page{bad}"))
            .bearer_auth(&control_token)
            .send()
            .await
            .unwrap();
        assert_error_status(resp, 400, "INVALID_REQUEST").await;
    }

    drop(client);
    let _ = stop_tx.send(());
    http_server.await.unwrap();
    state.finish_agent_stamp_writer();
}

// Needs the Linux file identity the broker opts into for tests (other OSes require the real keystore).
#[cfg(target_os = "linux")]
#[tokio::test]
async fn vault_revocations_http_stream_delivers_live_owner_revoke_to_remote_broker() {
    allow_file_identity();
    let root = tempfile::tempdir().unwrap();
    let master_home = root.path().join("master-vault");
    let master_runtime = root.path().join("master-runtime");
    std::fs::create_dir_all(&master_home).unwrap();
    std::fs::create_dir_all(&master_runtime).unwrap();

    let presence = Arc::new(ScriptedPresence::new([Ok(PresenceMethod::Scripted)]));
    let host =
        VaultBrokerHost::start_in(master_home, master_runtime, presence, Duration::ZERO).await;
    assert!(host.status().ready, "{:?}", host.status());
    let slot = Arc::new(VaultBrokerSlot::new());
    slot.publish(host).await;

    let server = DaemonServer::new_with_paths(
        Some(root.path().join("data/config")),
        Some(root.path().join("data/auth")),
    );
    let state = server.remote_state().clone();
    state.set_vault_broker(Arc::clone(&slot));

    let remote_home = tempfile::tempdir().unwrap();
    let remote_identity = load_or_generate_attach_identity(remote_home.path()).unwrap();
    let (token, _) = issue_machine_token(
        &state,
        Some(remote_identity.public_key.clone()),
        Some("remote-stream-1".to_owned()),
    );
    let (addr, stop_tx, http_server) = spawn_router(Arc::clone(&state)).await;
    let client = reqwest::Client::builder()
        .no_proxy()
        .pool_max_idle_per_host(0)
        .build()
        .unwrap();
    let url = format!("http://{addr}/api/v1/vault/revocations");

    let unauth = client.get(&url).send().await.unwrap();
    assert_eq!(unauth.status().as_u16(), 401);

    let response = client.get(&url).bearer_auth(&token).send().await.unwrap();
    assert_eq!(response.status().as_u16(), 200);
    assert_eq!(
        response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("application/x-ndjson")
    );

    let remote_broker = Arc::new(RemoteVaultBroker::new(
        remote_identity.clone(),
        "remote-stream-1".to_owned(),
    ));
    let purpose = LeasePurpose::exec(ExecLeaseInput {
        program_path: find_printenv(),
        argv_template: vec![ArgSlot::Literal("VAULT_SECRET".to_owned())],
        env_name: "VAULT_SECRET".to_owned(),
        interpreter_approved: false,
    })
    .unwrap();
    let grant = seal_test_grant(TestGrantSpec {
        pubkey: &remote_identity.public_key,
        machine_id: "remote-stream-1",
        purpose,
        expires_at: now_unix_secs() + 600,
        max_uses: 2,
    });
    let lease_id = remote_broker.unseal_grant(&grant).unwrap();
    assert_eq!(remote_broker.active_grant_count(), 1);

    let mut applied = remote_broker.subscribe_revocation_applied();
    let subscriber = tokio::spawn(run_revocation_ndjson_stream(
        Arc::clone(&remote_broker),
        response.bytes_stream(),
    ));
    slot.owner(
        "revoke-http-1".to_owned(),
        serde_json::json!({
            "method": "revoke",
            "params": { "target": "lease", "lease_id": lease_id.to_string() }
        }),
    )
    .await
    .expect("owner revoke via VaultBrokerSlot");

    tokio::time::timeout(Duration::from_secs(5), applied.changed())
        .await
        .expect("live HTTP revocation delivered")
        .expect("revocation watch open");

    assert_eq!(remote_broker.active_grant_count(), 0);
    let err = remote_broker
        .execute_pinned(
            lease_id,
            exec_invocation(remote_home.path(), Duration::from_secs(5)),
        )
        .await
        .expect_err("revoked grant must fail execution");
    assert_eq!(err, RemoteLeaseError::Revoked);

    subscriber.abort();
    let _ = subscriber.await;
    drop(client);
    let _ = stop_tx.send(());
    http_server.await.unwrap();
    slot.stop().await;
    state.finish_agent_stamp_writer();
}
