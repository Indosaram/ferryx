use super::*;
use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine as _;
use keyferryx_core::identity::{
    load_for_broker, DeviceId, IdentityError, IdentityStore, MemoryStore, Secret,
};
use keyferryx_core::presence::{PresenceMethod, ScriptedPresence};
use keyferryx_core::service::owner::ItemInput;
use keyferryx_core::service::protocol::ApprovalInfo;
use keyferryx_core::service::provider_admin::ItemPatch;
use keyferryx_core::service::use_layer::{FIELD_HTTP_HEADER, FIELD_HTTP_HOSTS};
use keyferryx_core::service::{approval_request_digest, Broker, RemoteAttestation};
use keyferryx_core::store::ItemKind;
use serde_json::{json, Value};
use std::sync::Mutex;
use std::time::Duration;
use tower::ServiceExt as _;

use crate::terminal::TerminalService;
use crate::vault::approvers::ApproverRequest;
use crate::vault::holder::VAULT_USE_MAX_REQUEST_BYTES;
use crate::vault::{VaultBrokerHost, VaultBrokerSlot};

const CANARY: &str = "KFX-ROUTE-CANARY-9b41e";
const WAIT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Default)]
struct SyncMemoryStore(Mutex<MemoryStore>);

impl IdentityStore for SyncMemoryStore {
    fn load(&self, device: DeviceId) -> Result<Option<Secret>, IdentityError> {
        self.0.lock().expect("store lock").load(device)
    }

    fn store(&self, device: DeviceId, secret: &Secret) -> Result<(), IdentityError> {
        self.0.lock().expect("store lock").store(device, secret)
    }

    fn delete(&self, device: DeviceId) -> Result<(), IdentityError> {
        self.0.lock().expect("store lock").delete(device)
    }
}

struct VaultRouteHarness {
    _dir: tempfile::TempDir,
    state: Arc<RemoteGatewayState>,
    router: Router,
    broker: Option<Arc<Broker>>,
}

impl VaultRouteHarness {
    async fn new(with_broker: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let state = Arc::new(RemoteGatewayState::new_with_paths(
            Arc::new(TerminalService::default()),
            crate::worktree::WorkspaceRegistry::new(),
            Some(dir.path().join("remote-config.json")),
            Some(dir.path().join("remote-auth.json")),
        ));

        let broker = if with_broker {
            let home = dir.path().join("vault-home");
            let runtime = dir.path().join("vault-runtime");
            std::fs::create_dir_all(&home).unwrap();
            std::fs::create_dir_all(&runtime).unwrap();
            let presence = Arc::new(ScriptedPresence::new(
                (0..4).map(|_| Ok(PresenceMethod::Scripted)),
            ));
            let identity = Arc::new(SyncMemoryStore::default());
            let host = VaultBrokerHost::start_in_with_identity(
                home,
                runtime,
                presence,
                Duration::ZERO,
                identity,
            )
            .await;
            assert!(host.status().ready, "broker not ready: {:?}", host.status());
            let slot = Arc::new(VaultBrokerSlot::new());
            slot.publish(host).await;
            let broker = slot.broker().await.expect("published broker");
            state.set_vault_broker(slot);
            Some(broker)
        } else {
            None
        };

        let router = create_remote_router(Arc::clone(&state));
        Self {
            _dir: dir,
            state,
            router,
            broker,
        }
    }

    fn issue_token(
        &self,
        permission: DevicePermission,
        scope: DeviceAccessScope,
    ) -> (String, String) {
        self.issue_token_with_attach(permission, scope, None)
    }

    fn issue_token_with_attach(
        &self,
        permission: DevicePermission,
        scope: DeviceAccessScope,
        attach_public_key: Option<String>,
    ) -> (String, String) {
        let code = uuid::Uuid::new_v4().to_string();
        self.state
            .auth_manager
            .register_scoped_pairing_capability_with_attach(
                &code,
                permission,
                scope,
                attach_public_key,
            )
            .unwrap();
        let (token, device) = self
            .state
            .auth_manager
            .exchange_pairing_code(&code, "vault-route-test")
            .unwrap();
        (token, device.id)
    }

    fn broker(&self) -> Arc<Broker> {
        Arc::clone(self.broker.as_ref().expect("broker handle"))
    }

    fn seed_canary_item(&self, title: &str) -> String {
        self.broker()
            .owner_item_add_with(
                &ItemInput {
                    id: None,
                    kind: ItemKind::ApiKey,
                    title: title.to_owned(),
                    username: None,
                    secret: CANARY.to_owned(),
                    origin: None,
                    tags: Vec::new(),
                },
                ItemPatch {
                    settings: std::collections::BTreeMap::from([
                        (
                            FIELD_HTTP_HOSTS.to_owned(),
                            Some("api.example.test".to_owned()),
                        ),
                        (
                            FIELD_HTTP_HEADER.to_owned(),
                            Some("Authorization".to_owned()),
                        ),
                    ]),
                    ..ItemPatch::default()
                },
            )
            .expect("seed canary item")
            .to_string()
    }

    async fn send(
        &self,
        method: &str,
        uri: &str,
        token: Option<&str>,
        body: Vec<u8>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "localhost");
        if let Some(token) = token {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let req = builder.body(Body::from(body)).unwrap();
        let resp = self.router.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let json: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, json)
    }
}

async fn wait_for_pending_approval(
    broker: &Broker,
    watch: &mut tokio::sync::watch::Receiver<u64>,
) -> ApprovalInfo {
    tokio::time::timeout(WAIT_TIMEOUT, async {
        loop {
            if let Some(info) = broker.owner_approvals_list().unwrap().into_iter().next() {
                return info;
            }
            watch.changed().await.unwrap();
        }
    })
    .await
    .expect("timed out waiting for pending approval")
}

#[tokio::test]
async fn vault_routes_require_token() {
    let harness = VaultRouteHarness::new(false).await;
    for (method, uri, body) in [
        ("POST", "/api/v1/vault/use", b"{}".to_vec()),
        ("GET", "/api/v1/vault/approvals", Vec::new()),
        ("POST", "/api/v1/vault/approvals/answer", b"{}".to_vec()),
        ("POST", "/api/v1/vault/approver", b"{}".to_vec()),
    ] {
        let (status, _) = harness.send(method, uri, None, body).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}");
    }
}

#[tokio::test]
async fn vault_routes_reject_view_only_device() {
    let harness = VaultRouteHarness::new(false).await;
    let (token, _) = harness.issue_token(DevicePermission::View, DeviceAccessScope::Mirror);

    let (status, body) = harness
        .send("POST", "/api/v1/vault/use", Some(&token), b"{}".to_vec())
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "MACHINE_ACCESS_REQUIRED");

    for (method, uri, payload) in [
        ("GET", "/api/v1/vault/approvals", Vec::new()),
        ("POST", "/api/v1/vault/approvals/answer", b"{}".to_vec()),
        ("POST", "/api/v1/vault/approver", b"{}".to_vec()),
    ] {
        let (status, body) = harness.send(method, uri, Some(&token), payload).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}");
        assert_eq!(body["error"]["code"], "CONTROL_REQUIRED", "{method} {uri}");
    }
}

#[tokio::test]
async fn vault_use_rejects_device_without_machine_scope() {
    let harness = VaultRouteHarness::new(false).await;
    let (token, _) = harness.issue_token(DevicePermission::Control, DeviceAccessScope::Mirror);
    let (status, body) = harness
        .send("POST", "/api/v1/vault/use", Some(&token), b"{}".to_vec())
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "MACHINE_ACCESS_REQUIRED");
}

#[tokio::test]
async fn vault_routes_return_broker_unavailable_when_no_broker() {
    let harness = VaultRouteHarness::new(false).await;
    let (token, _) = harness.issue_token(DevicePermission::Control, DeviceAccessScope::Machine);

    let use_body = serde_json::to_vec(&json!({
        "principal": "pane-1",
        "method": "use.http",
        "params": {}
    }))
    .unwrap();
    let (status, body) = harness
        .send("POST", "/api/v1/vault/use", Some(&token), use_body)
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["error"]["code"], "BROKER_UNAVAILABLE");

    for (method, uri, payload) in [
        ("GET", "/api/v1/vault/approvals", Vec::new()),
        ("POST", "/api/v1/vault/approvals/answer", b"{}".to_vec()),
        ("POST", "/api/v1/vault/approver", b"{}".to_vec()),
    ] {
        let (status, body) = harness.send(method, uri, Some(&token), payload).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{method} {uri}");
        assert_eq!(
            body["error"]["code"], "BROKER_UNAVAILABLE",
            "{method} {uri}"
        );
    }
}

#[tokio::test]
async fn vault_routes_reject_oversized_and_unknown_field_bodies() {
    let harness = VaultRouteHarness::new(true).await;
    let (token, _) = harness.issue_token(DevicePermission::Control, DeviceAccessScope::Machine);

    let oversized_use = vec![b' '; VAULT_USE_MAX_REQUEST_BYTES + 1];
    let (status, _) = harness
        .send("POST", "/api/v1/vault/use", Some(&token), oversized_use)
        .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);

    let unknown_use = serde_json::to_vec(&json!({
        "principal": "pane-1",
        "method": "use.http",
        "params": {},
        "extraField": true
    }))
    .unwrap();
    let (status, body) = harness
        .send("POST", "/api/v1/vault/use", Some(&token), unknown_use)
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "INVALID_REQUEST");

    let oversized_answer = vec![b' '; VAULT_ANSWER_MAX_BYTES + 1];
    for uri in ["/api/v1/vault/approvals/answer", "/api/v1/vault/approver"] {
        let (status, _) = harness
            .send("POST", uri, Some(&token), oversized_answer.clone())
            .await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{uri}");
    }

    let unknown_answer = serde_json::to_vec(&json!({
        "approvalId": uuid::Uuid::new_v4(),
        "unknown": 1
    }))
    .unwrap();
    let (status, body) = harness
        .send(
            "POST",
            "/api/v1/vault/approvals/answer",
            Some(&token),
            unknown_answer,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "INVALID_REQUEST");

    let unknown_approver = serde_json::to_vec(&json!({
        "id": DeviceId::new().to_string(),
        "label": "phone",
        "publicKey": URL_SAFE_NO_PAD.encode([1u8; 32]),
        "extra": 1
    }))
    .unwrap();
    let (status, body) = harness
        .send(
            "POST",
            "/api/v1/vault/approver",
            Some(&token),
            unknown_approver,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "INVALID_REQUEST");
}

#[tokio::test]
async fn vault_use_binds_principal_to_device_id_even_when_body_claims_another_machine() {
    let harness = Arc::new(VaultRouteHarness::new(true).await);
    let (token, device_id) =
        harness.issue_token(DevicePermission::Control, DeviceAccessScope::Machine);
    let item_id = harness.seed_canary_item("api-key");
    let broker = harness.broker();
    let mut watch = broker.subscribe_approvals();

    let claimed = "machine:other-machine/pane-1";
    let body = serde_json::to_vec(&json!({
        "principal": claimed,
        "method": "use.http",
        "params": {
            "item": item_id,
            "method": "GET",
            "url": "https://api.example.test/ping"
        }
    }))
    .unwrap();

    let h = Arc::clone(&harness);
    let tok = token.clone();
    let use_task =
        tokio::spawn(async move { h.send("POST", "/api/v1/vault/use", Some(&tok), body).await });

    let info = wait_for_pending_approval(&broker, &mut watch).await;
    assert_eq!(info.principal, format!("machine:{device_id}/{claimed}"));

    // Refuse so the spawned task completes cleanly.
    let refuse_body = serde_json::to_vec(&json!({
        "approvalId": info.id,
        "attestation": null
    }))
    .unwrap();
    let (status, _) = harness
        .send(
            "POST",
            "/api/v1/vault/approvals/answer",
            Some(&token),
            refuse_body,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let _ = use_task.await.unwrap();
}

#[tokio::test]
async fn vault_use_run_reply_carries_only_sealed_value_never_plain() {
    let harness = Arc::new(VaultRouteHarness::new(true).await);
    let attach_secret = x25519_dalek::StaticSecret::random_from_rng(rand::rngs::OsRng);
    let attach_public = x25519_dalek::PublicKey::from(&attach_secret);
    let (token, _) = harness.issue_token_with_attach(
        DevicePermission::Control,
        DeviceAccessScope::Machine,
        Some(STANDARD.encode(attach_public.as_bytes())),
    );

    let item_id = harness.seed_canary_item("run-secret");
    let broker = harness.broker();
    let mut watch = broker.subscribe_approvals();

    let body = serde_json::to_vec(&json!({
        "principal": "pane-run",
        "method": "use.run",
        "params": {
            "item": item_id,
            // The real client sends a canonical path, which the lease signer requires.
            "program": std::fs::canonicalize(std::env::current_exe().unwrap()).unwrap(),
            "program_sha256": vec![7u8; 32],
            "args": ["ok"],
            "env": "TEST_SECRET"
        }
    }))
    .unwrap();

    let h = Arc::clone(&harness);
    let tok = token.clone();
    let use_task =
        tokio::spawn(async move { h.send("POST", "/api/v1/vault/use", Some(&tok), body).await });

    let info = wait_for_pending_approval(&broker, &mut watch).await;
    broker
        .owner_decide(info.id, true, None, false)
        .await
        .expect("approve use.run");

    let (status, reply) = use_task.await.unwrap();
    assert_eq!(status, StatusCode::OK);
    let serialized = serde_json::to_string(&reply).unwrap();
    assert!(
        !serialized.contains(CANARY),
        "plaintext canary leaked in reply: {serialized}"
    );
    assert!(
        reply["result"]["sealed"].as_str().is_some(),
        "expected sealed value in run reply: {reply}"
    );
}

#[tokio::test]
async fn vault_answer_refusing_needs_no_signature_and_attestation_checks_enforce_key_digest_and_replay(
) {
    let harness = Arc::new(VaultRouteHarness::new(true).await);
    let (token, _) = harness.issue_token(DevicePermission::Control, DeviceAccessScope::Machine);
    let item_id = harness.seed_canary_item("attested-secret");
    let broker = harness.broker();

    let new_signer = || load_for_broker(&MemoryStore::default(), DeviceId::new()).unwrap();
    let phone = new_signer();
    let stranger = new_signer();
    broker
        .owner_approver_add(
            &phone.device_id().to_string(),
            "test-phone",
            phone.verifying_key().to_bytes(),
        )
        .expect("accept phone approver");

    // Verify GET /api/v1/vault/approvals lists the accepted approver and seeded item.
    let (status, listing) = harness
        .send("GET", "/api/v1/vault/approvals", Some(&token), Vec::new())
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(listing["approvers"].as_array().unwrap().len() == 1);
    assert!(listing["items"].as_array().unwrap().len() == 1);

    // 1. Refusing needs no signature.
    let mut watch = broker.subscribe_approvals();
    let body_1 = serde_json::to_vec(&json!({
        "principal": "pane-1",
        "method": "use.http",
        "params": {
            "item": item_id,
            "method": "GET",
            "url": "https://api.example.test/1"
        }
    }))
    .unwrap();
    let h = Arc::clone(&harness);
    let tok = token.clone();
    let task_1 = tokio::spawn(async move {
        h.send("POST", "/api/v1/vault/use", Some(&tok), body_1)
            .await
    });
    let info_1 = wait_for_pending_approval(&broker, &mut watch).await;
    let (status, _) = harness
        .send(
            "POST",
            "/api/v1/vault/approvals/answer",
            Some(&token),
            serde_json::to_vec(&json!({ "approvalId": info_1.id })).unwrap(),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (_, reply_1) = task_1.await.unwrap();
    assert!(reply_1["error"].is_object());

    // 2. Approving with unaccepted key, wrong digest, correct signature, and replay.
    let body_2 = serde_json::to_vec(&json!({
        "principal": "pane-2",
        "method": "use.http",
        "params": {
            "item": item_id,
            "method": "GET",
            "url": "https://api.example.test/2"
        }
    }))
    .unwrap();
    let h = Arc::clone(&harness);
    let tok = token.clone();
    let task_2 = tokio::spawn(async move {
        h.send("POST", "/api/v1/vault/use", Some(&tok), body_2)
            .await
    });
    let info_2 = wait_for_pending_approval(&broker, &mut watch).await;
    let digest_2 = approval_request_digest(&info_2);

    // Unaccepted key fails and leaves approval pending.
    let stranger_att = RemoteAttestation::sign(&stranger, info_2.id, digest_2, false, Some(60));
    let (status, _) = harness
        .send(
            "POST",
            "/api/v1/vault/approvals/answer",
            Some(&token),
            serde_json::to_vec(&json!({
                "approvalId": info_2.id,
                "attestation": stranger_att,
            }))
            .unwrap(),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(broker.owner_approvals_list().unwrap().len(), 1);

    // Wrong digest fails and leaves approval pending.
    let mut bad_digest = digest_2;
    bad_digest[0] ^= 1;
    let wrong_digest_att = RemoteAttestation::sign(&phone, info_2.id, bad_digest, false, Some(60));
    let (status, _) = harness
        .send(
            "POST",
            "/api/v1/vault/approvals/answer",
            Some(&token),
            serde_json::to_vec(&json!({
                "approvalId": info_2.id,
                "attestation": wrong_digest_att,
            }))
            .unwrap(),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(broker.owner_approvals_list().unwrap().len(), 1);

    // Correct signature approves.
    let valid_att = RemoteAttestation::sign(&phone, info_2.id, digest_2, false, Some(60));
    let (status, answer_ok) = harness
        .send(
            "POST",
            "/api/v1/vault/approvals/answer",
            Some(&token),
            serde_json::to_vec(&json!({
                "approvalId": info_2.id,
                "attestation": valid_att,
            }))
            .unwrap(),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(answer_ok["ok"], true);
    let _ = task_2.await.unwrap();

    // Replayed attestation fails and leaves nothing approved.
    let (status, _) = harness
        .send(
            "POST",
            "/api/v1/vault/approvals/answer",
            Some(&token),
            serde_json::to_vec(&json!({
                "approvalId": info_2.id,
                "attestation": valid_att,
            }))
            .unwrap(),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn vault_approver_request_returns_code() {
    let harness = VaultRouteHarness::new(true).await;
    let (token, _) = harness.issue_token(DevicePermission::Control, DeviceAccessScope::Machine);
    let req = ApproverRequest {
        id: DeviceId::new().to_string(),
        label: "My Phone".to_owned(),
        public_key: URL_SAFE_NO_PAD.encode([7u8; 32]),
    };
    let expected_code = req.code();
    let (status, body) = harness
        .send(
            "POST",
            "/api/v1/vault/approver",
            Some(&token),
            serde_json::to_vec(&req).unwrap(),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["code"], expected_code);
}
