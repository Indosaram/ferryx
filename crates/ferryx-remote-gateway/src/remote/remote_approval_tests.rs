//! Security, verification, hook, and route tests for remote-attested approvals (plan todo 13).

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use keyferryx_core::identity::{load_for_broker, DeviceId, Identity, MemoryStore};
use keyferryx_core::presence::{Presence, PresenceError, PresenceMethod};
use keyferryx_core::service::agent;
use keyferryx_core::service::owner::ItemInput;
use keyferryx_core::service::protocol::{Envelope, Principal};
use keyferryx_core::service::Broker;
use keyferryx_core::store::{Device, ItemKind, UnixSeconds};
use serde_json::{json, Value};
use tokio::sync::oneshot;
use uuid::Uuid;

use crate::remote::auth::{DeviceAccessScope, DevicePermission};
use crate::remote::browser_agent_ws::{
    ForwardedController, RemoteBrowserApprovalDecision, RemoteBrowserApprovalHook,
    RemoteBrowserApprovalRequest,
};
use crate::remote::machine_protocol::ErrorEnvelope;
use crate::remote::remote_approval::*;
use crate::remote::server::create_remote_router;
use crate::remote::state::RemoteGatewayState;
use crate::terminal::TerminalService;
use crate::worktree::WorkspaceRegistry;
use ferryx_vault::broker_host::{VaultBrokerHost, VaultBrokerSlot};

/// Deterministic presence boundary counting every `confirm` call.
struct CountingPresence {
    calls: AtomicUsize,
    remaining_approvals: AtomicUsize,
}

impl CountingPresence {
    fn new(approvals: usize) -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            remaining_approvals: AtomicUsize::new(approvals),
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl Presence for CountingPresence {
    fn confirm(&self, reason: &str, timeout: Duration) -> Result<PresenceMethod, PresenceError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if timeout.is_zero() {
            return Err(PresenceError::Timeout);
        }
        if reason.trim().is_empty() {
            return Err(PresenceError::Failed("empty reason".into()));
        }
        let prev = self
            .remaining_approvals
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1));
        match prev {
            Ok(_) => Ok(PresenceMethod::Scripted),
            Err(_) => Err(PresenceError::Denied),
        }
    }
}

fn make_tempdir() -> tempfile::TempDir {
    #[cfg(unix)]
    {
        tempfile::Builder::new()
            .prefix("fxra-")
            .tempdir_in("/tmp")
            .expect("short unix tempdir")
    }
    #[cfg(not(unix))]
    {
        tempfile::tempdir().expect("tempdir")
    }
}

struct TargetFixture {
    _dir: tempfile::TempDir,
    #[cfg_attr(not(unix), allow(dead_code))]
    runtime: std::path::PathBuf,
    state: Arc<RemoteGatewayState>,
    vault: Arc<VaultBrokerSlot>,
    broker: Arc<Broker>,
    target_presence: Arc<CountingPresence>,
    target_identity: Identity,
    clock: Arc<AtomicU64>,
    base: String,
    http: reqwest::Client,
    machine_control_token: String,
    stop: Option<oneshot::Sender<()>>,
    server_handle: Option<tokio::task::JoinHandle<()>>,
}

impl TargetFixture {
    async fn start() -> Self {
        let dir = make_tempdir();
        let vault_home = dir.path().join("vault");
        let runtime = dir.path().join("rt");
        std::fs::create_dir_all(&vault_home).expect("vault dir");
        std::fs::create_dir_all(&runtime).expect("runtime dir");

        let clock = Arc::new(AtomicU64::new(1_760_000_000));
        let target_presence = CountingPresence::new(1); // 1 approval only, for item setup
        let mem_store = Arc::new(MemoryStore::default());
        let host = VaultBrokerHost::start_in_with_identity(
            vault_home.clone(),
            runtime.clone(),
            Arc::clone(&target_presence) as Arc<dyn Presence>,
            Duration::ZERO,
            Arc::clone(&mem_store)
                as Arc<dyn keyferryx_core::identity::IdentityStore + Send + Sync>,
        )
        .await;
        assert!(host.status().ready, "target broker must start ready");
        let vault = Arc::new(VaultBrokerSlot::new());
        let state = Arc::new(RemoteGatewayState::new_with_paths(
            Arc::new(TerminalService::default()),
            WorkspaceRegistry::new(),
            None,
            Some(dir.path().join("auth.json")),
        ));
        vault.set_remote_approvals(state.remote_approvals());
        vault.publish(host).await;
        state.set_vault_broker(Arc::clone(&vault));
        let remote_approvals = state.remote_approvals();
        remote_approvals.set_target_machine_name("headless-build-box");
        let clock_ref = Arc::clone(&clock);
        remote_approvals.set_clock(Arc::new(move || clock_ref.load(Ordering::SeqCst)));

        let broker = vault.broker().await.expect("live broker");
        let target_identity = vault
            .load_identity_async()
            .await
            .expect("load target identity");

        let pin = state
            .auth_manager
            .issue_test_grant(DevicePermission::Control, DeviceAccessScope::Machine)
            .expect("issue machine control grant");
        let (machine_control_token, _) = state
            .auth_manager
            .exchange_pairing_code(&pin, "approver-desktop")
            .expect("exchange machine control grant");

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let base = format!("http://{addr}");
        let (stop, stop_rx) = oneshot::channel();
        let router = create_remote_router(Arc::clone(&state));
        let server_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, router)
                .with_graceful_shutdown(async {
                    let _ = stop_rx.await;
                })
                .await;
        });
        let http = reqwest::Client::builder()
            .no_proxy()
            .pool_max_idle_per_host(0)
            .timeout(Duration::from_secs(10))
            .build()
            .expect("http client");

        Self {
            _dir: dir,
            runtime,
            state,
            vault,
            broker,
            target_presence,
            target_identity,
            clock,
            base,
            http,
            machine_control_token,
            stop: Some(stop),
            server_handle: Some(server_handle),
        }
    }

    fn now(&self) -> u64 {
        self.clock.load(Ordering::SeqCst)
    }

    fn advance_secs(&self, delta: u64) {
        self.clock.fetch_add(delta, Ordering::SeqCst);
    }

    fn enroll_device(&self, identity: &Identity, name: &str) {
        let mut store = self.broker.store_for_test().expect("store");
        store
            .add_device(&Device {
                device_id: identity.device_id(),
                x25519_recipient: identity.recipient(),
                ed25519_pub: identity.verifying_key().to_bytes(),
                name: name.to_owned(),
                added_at: UnixSeconds::new(1),
                revoked_at: None,
            })
            .expect("add device");
    }

    fn revoke_device(&self, identity: &Identity, name: &str) {
        let mut store = self.broker.store_for_test().expect("store");
        store
            .update_device(&Device {
                device_id: identity.device_id(),
                x25519_recipient: identity.recipient(),
                ed25519_pub: identity.verifying_key().to_bytes(),
                name: name.to_owned(),
                added_at: UnixSeconds::new(1),
                revoked_at: Some(UnixSeconds::new(10)),
            })
            .expect("revoke device");
    }

    fn add_test_item(&self, title: &str) -> String {
        let id = self
            .broker
            .owner_item_add(&ItemInput {
                id: None,
                kind: ItemKind::ApiKey,
                title: title.to_owned(),
                username: None,
                secret: "super-secret-value-never-logged".to_owned(),
                origin: Some("https://api.stripe.com".to_owned()),
                tags: vec!["billing".to_owned()],
            })
            .expect("add item");
        id.to_string()
    }

    /// Spawns an agent `request_lease` task that parks in `Broker.approvals` and waits
    /// deterministically (no sleep) until the pending approval is visible.
    async fn spawn_pending_vault_lease(
        &self,
        item_id: &str,
        principal_name: &str,
    ) -> (
        RemoteApprovalOffer,
        tokio::task::JoinHandle<Result<Value, keyferryx_core::service::BrokerError>>,
    ) {
        let mut watch = self.broker.subscribe_approvals();
        let before_ids: std::collections::HashSet<Uuid> = self
            .broker
            .owner_approvals_list()
            .expect("list approvals")
            .into_iter()
            .map(|a| a.id)
            .collect();
        let broker = Arc::clone(&self.broker);
        let item = item_id.to_owned();
        let agent_name = principal_name.to_owned();
        let task = tokio::spawn(async move {
            let mut principal = Principal::Agent {
                name: agent_name,
                capability: "cap-token".to_owned(),
            };
            let request = Envelope {
                id: "req-lease-1".to_owned(),
                method: "request_lease".to_owned(),
                params: json!({
                    "item": item,
                    "purpose": {
                        "kind": "http",
                        "host_allow": ["api.stripe.com"],
                        "header_name": "Authorization",
                    },
                    "reason": "create customer invoice",
                }),
            };
            agent::dispatch(&broker, &mut principal, &request, None).await
        });

        // Deterministic wait on broker's approval watch channel.
        let new_id = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let current = self.broker.owner_approvals_list().expect("list approvals");
                if let Some(found) = current.into_iter().find(|a| !before_ids.contains(&a.id)) {
                    return found.id;
                }
                watch.changed().await.expect("approvals watch open");
            }
        })
        .await
        .expect("pending vault approval appeared");

        let offers = self.fetch_pending_offers().await;
        let offer = offers
            .into_iter()
            .find(|o| o.approval_id == new_id)
            .expect("offer listed via HTTP pending endpoint");
        (offer, task)
    }

    async fn fetch_pending_offers(&self) -> Vec<RemoteApprovalOffer> {
        let resp = self
            .http
            .get(format!("{}/api/v1/vault/approvals/pending", self.base))
            .bearer_auth(&self.machine_control_token)
            .send()
            .await
            .expect("GET pending");
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.headers()["cache-control"], "no-store");
        let body: Value = resp.json().await.expect("pending json");
        serde_json::from_value(body["approvals"].clone()).expect("decode approvals array")
    }

    async fn post_decision(
        &self,
        approval_id: Uuid,
        envelope: &RemoteApprovalDecisionEnvelope,
    ) -> (u16, Vec<u8>) {
        let resp = self
            .http
            .post(format!(
                "{}/api/v1/vault/approvals/{approval_id}/decide",
                self.base
            ))
            .bearer_auth(&self.machine_control_token)
            .json(envelope)
            .send()
            .await
            .expect("POST decide");
        let status = resp.status().as_u16();
        let bytes = resp.bytes().await.expect("body").to_vec();
        (status, bytes)
    }

    fn issue_token(&self, permission: DevicePermission, scope: DeviceAccessScope) -> String {
        let pin = self
            .state
            .auth_manager
            .issue_test_grant(permission, scope)
            .expect("grant");
        self.state
            .auth_manager
            .exchange_pairing_code(&pin, "test-peer")
            .expect("exchange")
            .0
    }

    fn assert_audited_code(&self, expected_code: &str) {
        let entries = self.state.remote_approvals().audit_entries();
        assert!(
            entries
                .iter()
                .any(|e| e.code.as_deref() == Some(expected_code)),
            "expected `{expected_code}` in remote approval audit ring, got {entries:?}"
        );
        self.broker
            .owner_audit_verify()
            .expect("broker signed audit chain must verify");
        let tail = self.broker.owner_audit_tail(100).expect("audit tail");
        assert!(
            tail.iter().any(|line| line.contains(expected_code)),
            "expected `{expected_code}` in broker signed audit chain, got {tail:?}"
        );
    }

    async fn teardown(mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(handle) = self.server_handle.take() {
            let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
        }
        self.vault.stop().await;
    }
}

fn new_ephemeral_identity() -> Identity {
    load_for_broker(&MemoryStore::default(), DeviceId::new()).expect("ephemeral identity")
}

#[tokio::test]
async fn happy_path_headless_vault_approval_decided_remotely_with_attested_presence_and_audited() {
    let fixture = TargetFixture::start().await;
    let approver = new_ephemeral_identity();
    fixture.enroll_device(&approver, "approver-mac");
    let item_id = fixture.add_test_item("Stripe API key");
    assert_eq!(fixture.target_presence.calls(), 1);

    let mut resolved_rx = fixture.state.remote_approvals().subscribe_resolved();
    let (offer, lease_task) = fixture
        .spawn_pending_vault_lease(&item_id, "agent:claude:001")
        .await;

    assert_eq!(offer.kind, RemoteApprovalKind::Vault);
    assert_eq!(offer.target_machine_name, "headless-build-box");
    assert_eq!(
        offer.target_device_id,
        fixture.broker.device_id().to_string()
    );
    assert_eq!(offer.agent_label, "agent:claude:001");
    assert_eq!(offer.item_title, "Stripe API key");
    assert_eq!(offer.operation, "vault.http");
    assert!(offer.use_summary.contains("Authorization"));
    assert_eq!(BASE64.decode(&offer.nonce_b64).unwrap().len(), 32);
    assert_eq!(BASE64.decode(&offer.request_digest_b64).unwrap().len(), 32);
    assert_eq!(offer.expires_at, fixture.now() + REMOTE_APPROVAL_TTL_SECS);

    // Approving machine runs its own local OS presence, then signs the envelope + RemoteAttestation.
    let approver_presence = CountingPresence::new(1);
    let method = approver_presence
        .confirm("approve remote request", Duration::from_secs(30))
        .expect("approver presence succeeds");
    assert_eq!(method, PresenceMethod::Scripted);
    assert_eq!(approver_presence.calls(), 1);

    let envelope = RemoteApprovalDecisionEnvelope::sign_approve(
        &approver,
        &offer,
        false,
        Some(900),
        fixture.now(),
    )
    .expect("sign approve");
    assert!(envelope.vault_attestation.is_some());

    let (status, bytes) = fixture.post_decision(offer.approval_id, &envelope).await;
    assert_eq!(status, 200, "body: {}", String::from_utf8_lossy(&bytes));
    let reply: RemoteApprovalDecisionResponse = serde_json::from_slice(&bytes).unwrap();
    assert!(reply.ok);
    assert_eq!(reply.approval_id, offer.approval_id);
    assert_eq!(reply.decision, RemoteApprovalDecisionKind::Approve);
    assert_eq!(
        reply.resolved_by_device_id,
        approver.device_id().to_string()
    );
    assert_eq!(reply.presence_method.as_deref(), Some("remote_attested"));

    // Headless target ran ZERO local presence prompts for this approval.
    assert_eq!(fixture.target_presence.calls(), 1);

    // The waiting agent receives its issued lease grant.
    let lease_val = tokio::time::timeout(Duration::from_secs(5), lease_task)
        .await
        .expect("lease task completes")
        .expect("join")
        .expect("lease issued");
    assert!(lease_val.get("lease_id").is_some());
    assert!(lease_val.get("token").is_some());

    // Other machines receive `remoteApprovalResolved` immediately.
    let resolved = tokio::time::timeout(Duration::from_secs(5), resolved_rx.recv())
        .await
        .expect("resolved event")
        .expect("recv");
    assert_eq!(resolved.approval_id, offer.approval_id);
    assert_eq!(resolved.target_device_id, offer.target_device_id);

    // Signed audit chain verifies and records both RemoteAttested and the approver device id.
    fixture
        .broker
        .owner_audit_verify()
        .expect("audit chain verifies");
    let tail = fixture.broker.owner_audit_tail(50).expect("audit tail");
    assert!(
        tail.iter().any(|line| line.contains("remote_attested")),
        "expected remote_attested in broker audit log: {tail:?}"
    );
    let expected_approver = format!("remote_attested:{}", approver.device_id());
    assert!(
        tail.iter().any(|line| line.contains(&expected_approver)),
        "expected approver `{expected_approver}` in broker audit log: {tail:?}"
    );
    // Secret value must NEVER appear in audit log or offer.
    for line in &tail {
        assert!(!line.contains("super-secret-value-never-logged"));
    }

    fixture.teardown().await;
}

/// The runtime's only blocking worker is held, so the host name lookup is certainly still pending
/// when the name is set.
#[test]
fn a_machine_name_set_during_the_host_name_lookup_is_the_one_offered() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        let service = RemoteApprovalService::new();
        service.set_online_app_peers_override(Some(true));
        service.set_target_device_id_override("target-device");
        let mut offered = service.subscribe_offered();
        let (release, held) = std::sync::mpsc::channel::<()>();
        let worker = tokio::task::spawn_blocking(move || held.recv());

        let authorize = service.authorize(RemoteBrowserApprovalRequest {
            tool: "cookies".to_owned(),
            browser_id: None,
            target_origin: None,
            file_path: None,
            device_id: "peer-1".to_owned(),
            controller: None,
            target_is_headless: true,
        });
        let offer = async {
            service.set_target_machine_name("headless-build-box");
            release.send(()).expect("the worker is held");
            tokio::time::timeout(Duration::from_secs(5), offered.recv())
                .await
                .expect("the approval is offered")
                .expect("recv")
        };
        // Biased: `authorize` starts its lookup before the name is set.
        let offer = tokio::select! {
            biased;
            _ = authorize => panic!("nobody decided the approval"),
            offer = offer => offer,
        };
        assert_eq!(offer.target_machine_name, "headless-build-box");
        worker.await.unwrap().unwrap();
    });
}

#[tokio::test]
async fn happy_path_headless_browser_approval_hook_resolves_remotely_and_denies_without_presence() {
    let fixture = TargetFixture::start().await;
    let approver = new_ephemeral_identity();
    fixture.enroll_device(&approver, "approver-mac");
    let service = fixture.state.remote_approvals();

    // 1. With no online same-account app machine available, headless browser hook answers NeedsApp.
    service.set_online_app_peers_override(Some(false));
    let no_app_decision = service
        .authorize(RemoteBrowserApprovalRequest {
            tool: "cookies".to_owned(),
            browser_id: Some("headless-1".to_owned()),
            target_origin: Some("https://bank.example".to_owned()),
            file_path: None,
            device_id: "peer-1".to_owned(),
            controller: Some(ForwardedController {
                controller_id: "ctrl-1".to_owned(),
                label: "codex-agent".to_owned(),
                granted_scopes: vec!["cookies".to_owned()],
                source_machine_id: Some("remote-1".to_owned()),
            }),
            target_is_headless: true,
        })
        .await;
    assert!(matches!(
        no_app_decision,
        RemoteBrowserApprovalDecision::NeedsApp { .. }
    ));

    // 2. With an online app peer available: Approve path (requires approver presence).
    service.set_online_app_peers_override(Some(true));
    let mut offered_rx = service.subscribe_offered();
    let mut resolved_rx = service.subscribe_resolved();
    let hook_approve = Arc::clone(&service);
    let approve_task = tokio::spawn(async move {
        hook_approve
            .authorize(RemoteBrowserApprovalRequest {
                tool: "cookies".to_owned(),
                browser_id: Some("headless-1".to_owned()),
                target_origin: Some("https://bank.example".to_owned()),
                file_path: None,
                device_id: "peer-1".to_owned(),
                controller: Some(ForwardedController {
                    controller_id: "ctrl-1".to_owned(),
                    label: "codex-agent".to_owned(),
                    granted_scopes: vec!["cookies".to_owned()],
                    source_machine_id: Some("remote-1".to_owned()),
                }),
                target_is_headless: true,
            })
            .await
    });

    let offer = tokio::time::timeout(Duration::from_secs(5), offered_rx.recv())
        .await
        .expect("browser offer")
        .expect("recv offer");
    assert_eq!(offer.kind, RemoteApprovalKind::Browser);
    assert_eq!(offer.agent_label, "codex-agent");
    assert_eq!(offer.item_title, "cookies on https://bank.example");
    assert_eq!(offer.origin.as_deref(), Some("https://bank.example"));

    let approver_presence = CountingPresence::new(1);
    approver_presence
        .confirm("approve browser cookies", Duration::from_secs(30))
        .expect("presence confirmed");
    assert_eq!(approver_presence.calls(), 1);

    let approve_env =
        RemoteApprovalDecisionEnvelope::sign_approve(&approver, &offer, false, None, fixture.now())
            .expect("sign approve");
    assert!(approve_env.vault_attestation.is_none());
    let (status, _) = fixture.post_decision(offer.approval_id, &approve_env).await;
    assert_eq!(status, 200);

    let decision = tokio::time::timeout(Duration::from_secs(5), approve_task)
        .await
        .expect("approve task")
        .expect("join");
    assert_eq!(decision, RemoteBrowserApprovalDecision::Approved);
    let resolved = tokio::time::timeout(Duration::from_secs(5), resolved_rx.recv())
        .await
        .expect("resolved")
        .expect("recv");
    assert_eq!(resolved.approval_id, offer.approval_id);

    // 3. Deny path: skips OS presence completely on approving machine!
    let hook_deny = Arc::clone(&service);
    let deny_task = tokio::spawn(async move {
        hook_deny
            .authorize(RemoteBrowserApprovalRequest {
                tool: "state_export".to_owned(),
                browser_id: Some("headless-2".to_owned()),
                target_origin: Some("https://mail.example".to_owned()),
                file_path: None,
                device_id: "peer-1".to_owned(),
                controller: Some(ForwardedController {
                    controller_id: "ctrl-2".to_owned(),
                    label: "claude-agent".to_owned(),
                    granted_scopes: vec!["state_export".to_owned()],
                    source_machine_id: Some("remote-1".to_owned()),
                }),
                target_is_headless: true,
            })
            .await
    });

    let deny_offer = tokio::time::timeout(Duration::from_secs(5), offered_rx.recv())
        .await
        .expect("deny offer")
        .expect("recv");
    // Do NOT invoke `approver_presence.confirm(...)` — deny needs NO presence!
    let deny_env = RemoteApprovalDecisionEnvelope::sign_deny(&approver, &deny_offer, fixture.now())
        .expect("sign deny");
    let (status, bytes) = fixture
        .post_decision(deny_offer.approval_id, &deny_env)
        .await;
    assert_eq!(status, 200);
    let reply: RemoteApprovalDecisionResponse = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(reply.decision, RemoteApprovalDecisionKind::Deny);
    assert_eq!(reply.presence_method, None);
    assert_eq!(
        approver_presence.calls(),
        1,
        "deny must never invoke OS presence"
    );

    let denied = tokio::time::timeout(Duration::from_secs(5), deny_task)
        .await
        .expect("deny task")
        .expect("join");
    assert!(matches!(
        denied,
        RemoteBrowserApprovalDecision::Denied { .. }
    ));

    let tail = fixture.broker.owner_audit_tail(50).expect("audit tail");
    let expected_denied = format!("remote_denied:{}", approver.device_id());
    assert!(tail.iter().any(|line| line.contains(&expected_denied)));

    fixture.teardown().await;
}

#[tokio::test]
async fn replayed_nonce_is_refused_with_typed_code_and_audited() {
    let fixture = TargetFixture::start().await;
    let approver = new_ephemeral_identity();
    fixture.enroll_device(&approver, "approver-mac");
    let item_id = fixture.add_test_item("GitHub Token");

    let (offer1, task1) = fixture.spawn_pending_vault_lease(&item_id, "agent-1").await;
    let env1 = RemoteApprovalDecisionEnvelope::sign_approve(
        &approver,
        &offer1,
        false,
        Some(300),
        fixture.now(),
    )
    .expect("sign");
    let (status, _) = fixture.post_decision(offer1.approval_id, &env1).await;
    assert_eq!(status, 200);
    let _ = task1.await;

    // Replay 1: exact captured signed envelope sent again.
    let (replay_status, replay_body) = fixture.post_decision(offer1.approval_id, &env1).await;
    assert_eq!(replay_status, 409);
    let err: ErrorEnvelope = serde_json::from_slice(&replay_body).unwrap();
    assert_eq!(err.error.code, APPROVAL_NONCE_REPLAYED);
    fixture.assert_audited_code(APPROVAL_NONCE_REPLAYED);

    // Replay 2: reusing the consumed 32-byte nonce against a brand-new pending approval.
    let (offer2, task2) = fixture.spawn_pending_vault_lease(&item_id, "agent-2").await;
    let reused_nonce: [u8; 32] = BASE64
        .decode(&offer1.nonce_b64)
        .unwrap()
        .try_into()
        .unwrap();
    let digest2: [u8; 32] = BASE64
        .decode(&offer2.request_digest_b64)
        .unwrap()
        .try_into()
        .unwrap();
    let reused_env = RemoteApprovalDecisionEnvelope::sign_raw(
        &approver,
        RawEnvelopeSignInput {
            target_device_id: &offer2.target_device_id,
            approval_id: offer2.approval_id,
            request_digest: digest2,
            nonce: reused_nonce,
            decision: RemoteApprovalDecisionKind::Approve,
            interpreter_approved: false,
            ttl: Some(300),
            expires_at: fixture.now() + REMOTE_APPROVAL_TTL_SECS,
            action: None,
            include_vault_attestation: true,
        },
    );
    let (reuse_status, reuse_body) = fixture.post_decision(offer2.approval_id, &reused_env).await;
    assert_eq!(reuse_status, 409);
    let reuse_err: ErrorEnvelope = serde_json::from_slice(&reuse_body).unwrap();
    assert_eq!(reuse_err.error.code, APPROVAL_NONCE_REPLAYED);
    // Second pending approval remains pending (not approved!).
    assert_eq!(fixture.fetch_pending_offers().await.len(), 1);
    task2.abort();

    fixture.teardown().await;
}

#[tokio::test]
async fn wrong_target_device_id_is_refused_with_typed_code_and_audited() {
    let fixture = TargetFixture::start().await;
    let approver = new_ephemeral_identity();
    fixture.enroll_device(&approver, "approver-mac");
    let item_id = fixture.add_test_item("AWS Key");
    let (offer, task) = fixture.spawn_pending_vault_lease(&item_id, "agent-1").await;

    let mut wrong_offer = offer.clone();
    wrong_offer.target_device_id = DeviceId::new().to_string();
    let envelope = RemoteApprovalDecisionEnvelope::sign_approve(
        &approver,
        &wrong_offer,
        false,
        Some(300),
        fixture.now(),
    )
    .expect("sign");

    let (status, body) = fixture.post_decision(offer.approval_id, &envelope).await;
    assert_eq!(status, 403);
    let err: ErrorEnvelope = serde_json::from_slice(&body).unwrap();
    assert_eq!(err.error.code, APPROVAL_WRONG_TARGET);
    fixture.assert_audited_code(APPROVAL_WRONG_TARGET);
    assert_eq!(fixture.fetch_pending_offers().await.len(), 1);
    task.abort();

    fixture.teardown().await;
}

#[tokio::test]
async fn altered_request_digest_is_refused_with_typed_code_and_audited() {
    let fixture = TargetFixture::start().await;
    let approver = new_ephemeral_identity();
    fixture.enroll_device(&approver, "approver-mac");
    let item_id = fixture.add_test_item("Linear API Key");
    let (offer, task) = fixture.spawn_pending_vault_lease(&item_id, "agent-1").await;

    let mut tampered = offer.clone();
    let mut bad_digest: [u8; 32] = BASE64
        .decode(&offer.request_digest_b64)
        .unwrap()
        .try_into()
        .unwrap();
    bad_digest[0] ^= 0xff;
    tampered.request_digest_b64 = BASE64.encode(bad_digest);

    let envelope = RemoteApprovalDecisionEnvelope::sign_approve(
        &approver,
        &tampered,
        false,
        Some(300),
        fixture.now(),
    )
    .expect("sign");

    let (status, body) = fixture.post_decision(offer.approval_id, &envelope).await;
    assert_eq!(status, 403);
    let err: ErrorEnvelope = serde_json::from_slice(&body).unwrap();
    assert_eq!(err.error.code, APPROVAL_DIGEST_MISMATCH);
    fixture.assert_audited_code(APPROVAL_DIGEST_MISMATCH);
    assert_eq!(fixture.fetch_pending_offers().await.len(), 1);
    task.abort();

    fixture.teardown().await;
}

#[tokio::test]
async fn revoked_signer_is_refused_with_typed_code_and_audited() {
    let fixture = TargetFixture::start().await;
    let approver = new_ephemeral_identity();
    fixture.enroll_device(&approver, "revoked-laptop");
    fixture.revoke_device(&approver, "revoked-laptop");

    let item_id = fixture.add_test_item("Prod DB Password");
    let (offer, task) = fixture.spawn_pending_vault_lease(&item_id, "agent-1").await;

    let envelope = RemoteApprovalDecisionEnvelope::sign_approve(
        &approver,
        &offer,
        false,
        Some(300),
        fixture.now(),
    )
    .expect("sign");

    let (status, body) = fixture.post_decision(offer.approval_id, &envelope).await;
    assert_eq!(status, 403);
    let err: ErrorEnvelope = serde_json::from_slice(&body).unwrap();
    assert_eq!(err.error.code, APPROVAL_SIGNER_REVOKED);
    fixture.assert_audited_code(APPROVAL_SIGNER_REVOKED);
    assert_eq!(fixture.fetch_pending_offers().await.len(), 1);
    task.abort();

    fixture.teardown().await;
}

#[tokio::test]
async fn expired_attestation_is_refused_with_typed_code_and_audited() {
    let fixture = TargetFixture::start().await;
    let approver = new_ephemeral_identity();
    fixture.enroll_device(&approver, "approver-mac");
    let item_id = fixture.add_test_item("OpenAI Key");
    let (offer, task) = fixture.spawn_pending_vault_lease(&item_id, "agent-1").await;

    let envelope = RemoteApprovalDecisionEnvelope::sign_approve(
        &approver,
        &offer,
        false,
        Some(300),
        fixture.now(),
    )
    .expect("sign");

    // Deterministically advance target clock past the 120s window (zero sleep!).
    fixture.advance_secs(REMOTE_APPROVAL_TTL_SECS + 1);

    let (status, body) = fixture.post_decision(offer.approval_id, &envelope).await;
    assert_eq!(status, 410);
    let err: ErrorEnvelope = serde_json::from_slice(&body).unwrap();
    assert_eq!(err.error.code, APPROVAL_EXPIRED);
    fixture.assert_audited_code(APPROVAL_EXPIRED);
    task.abort();

    fixture.teardown().await;
}

#[tokio::test]
async fn self_signed_attestation_is_refused_with_typed_code_and_audited() {
    let fixture = TargetFixture::start().await;
    let item_id = fixture.add_test_item("Self-Sign Canary");
    let (offer, task) = fixture.spawn_pending_vault_lease(&item_id, "agent-1").await;

    // Target attempts to sign an attestation for its own pending approval.
    let self_envelope = RemoteApprovalDecisionEnvelope::sign_approve(
        &fixture.target_identity,
        &offer,
        false,
        Some(300),
        fixture.now(),
    )
    .expect("sign with target key");

    let (status, body) = fixture
        .post_decision(offer.approval_id, &self_envelope)
        .await;
    assert_eq!(status, 403);
    let err: ErrorEnvelope = serde_json::from_slice(&body).unwrap();
    assert_eq!(err.error.code, APPROVAL_SELF_SIGNED);
    fixture.assert_audited_code(APPROVAL_SELF_SIGNED);
    assert_eq!(fixture.fetch_pending_offers().await.len(), 1);
    task.abort();

    fixture.teardown().await;
}

#[tokio::test]
async fn double_decision_first_wins_second_refused_and_other_cards_close() {
    let fixture = TargetFixture::start().await;
    let approver_b = new_ephemeral_identity();
    let approver_c = new_ephemeral_identity();
    fixture.enroll_device(&approver_b, "laptop-b");
    fixture.enroll_device(&approver_c, "desktop-c");

    let item_id = fixture.add_test_item("Deploy Token");
    let mut resolved_rx_b = fixture.state.remote_approvals().subscribe_resolved();
    let mut resolved_rx_c = fixture.state.remote_approvals().subscribe_resolved();

    let (offer, lease_task) = fixture.spawn_pending_vault_lease(&item_id, "agent-1").await;

    let env_b = RemoteApprovalDecisionEnvelope::sign_approve(
        &approver_b,
        &offer,
        false,
        Some(300),
        fixture.now(),
    )
    .expect("sign b");
    let env_c = RemoteApprovalDecisionEnvelope::sign_approve(
        &approver_c,
        &offer,
        false,
        Some(300),
        fixture.now(),
    )
    .expect("sign c");

    // First valid decision (B) wins!
    let (status_b, body_b) = fixture.post_decision(offer.approval_id, &env_b).await;
    assert_eq!(status_b, 200);
    let reply_b: RemoteApprovalDecisionResponse = serde_json::from_slice(&body_b).unwrap();
    assert_eq!(
        reply_b.resolved_by_device_id,
        approver_b.device_id().to_string()
    );
    assert!(lease_task.await.expect("join").is_ok());

    // Both cards receive `remoteApprovalResolved` so C's card closes immediately.
    let closed_b = tokio::time::timeout(Duration::from_secs(5), resolved_rx_b.recv())
        .await
        .expect("resolved b")
        .expect("recv");
    let closed_c = tokio::time::timeout(Duration::from_secs(5), resolved_rx_c.recv())
        .await
        .expect("resolved c")
        .expect("recv");
    assert_eq!(closed_b.approval_id, offer.approval_id);
    assert_eq!(closed_c.approval_id, offer.approval_id);

    // Second decision (C) is refused with APPROVAL_ALREADY_DECIDED and audited.
    let (status_c, body_c) = fixture.post_decision(offer.approval_id, &env_c).await;
    assert_eq!(status_c, 409);
    let err_c: ErrorEnvelope = serde_json::from_slice(&body_c).unwrap();
    assert_eq!(err_c.error.code, APPROVAL_ALREADY_DECIDED);
    fixture.assert_audited_code(APPROVAL_ALREADY_DECIDED);

    fixture.teardown().await;
}

#[tokio::test]
async fn local_only_actions_reveal_export_device_approval_policy_removal_never_accept_remote_attestation(
) {
    let fixture = TargetFixture::start().await;
    let approver = new_ephemeral_identity();
    fixture.enroll_device(&approver, "approver-mac");
    let target_device_id = fixture.broker.device_id().to_string();

    for action in [
        "reveal",
        "export",
        "device_approval",
        "device.approve",
        "policy.apply",
        "policy_change",
        "remove_device",
        "device.remove",
    ] {
        assert!(
            is_local_only_action(action),
            "{action} must be classified as local-only"
        );
        let approval_id = Uuid::new_v4();
        let envelope = RemoteApprovalDecisionEnvelope::sign_raw(
            &approver,
            RawEnvelopeSignInput {
                target_device_id: &target_device_id,
                approval_id,
                request_digest: [7_u8; 32],
                nonce: [9_u8; 32],
                decision: RemoteApprovalDecisionKind::Approve,
                interpreter_approved: false,
                ttl: None,
                expires_at: fixture.now() + REMOTE_APPROVAL_TTL_SECS,
                action: Some(action.to_owned()),
                include_vault_attestation: false,
            },
        );
        let (status, body) = fixture.post_decision(approval_id, &envelope).await;
        assert_eq!(status, 403, "action `{action}` must be refused with 403");
        let err: ErrorEnvelope = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            err.error.code, APPROVAL_ACTION_LOCAL_ONLY,
            "action `{action}` must return {APPROVAL_ACTION_LOCAL_ONLY}"
        );
    }
    fixture.assert_audited_code(APPROVAL_ACTION_LOCAL_ONLY);

    // Local-only browser hook tool name also refused.
    let hook_res = fixture
        .state
        .remote_approvals()
        .authorize(RemoteBrowserApprovalRequest {
            tool: "reveal".to_owned(),
            browser_id: None,
            target_origin: None,
            file_path: None,
            device_id: "peer-1".to_owned(),
            controller: None,
            target_is_headless: true,
        })
        .await;
    assert!(matches!(
        hook_res,
        RemoteBrowserApprovalDecision::Denied { ref code, .. }
            if code == APPROVAL_ACTION_LOCAL_ONLY
    ));

    // Local `reveal` still insists on local OS presence on the target itself.
    let item_id = fixture.add_test_item("Local Reveal Item");
    assert_eq!(fixture.target_presence.calls(), 1);
    let parsed_id = keyferryx_core::store::ItemId::try_from(item_id).expect("item id");
    let reveal_err = fixture
        .broker
        .owner_reveal(&parsed_id)
        .expect_err("reveal must require local presence");
    assert!(matches!(
        reveal_err,
        keyferryx_core::service::BrokerError::Presence(PresenceError::Denied)
    ));
    assert_eq!(fixture.target_presence.calls(), 2);

    fixture.teardown().await;
}

#[tokio::test]
async fn agent_socket_and_non_control_machine_refused_with_403() {
    let fixture = TargetFixture::start().await;
    let approver = new_ephemeral_identity();
    fixture.enroll_device(&approver, "approver-mac");
    let item_id = fixture.add_test_item("Transport Guard Item");
    let (offer, task) = fixture.spawn_pending_vault_lease(&item_id, "agent-1").await;

    let valid_envelope = RemoteApprovalDecisionEnvelope::sign_approve(
        &approver,
        &offer,
        false,
        Some(300),
        fixture.now(),
    )
    .expect("sign");

    // 1. Agent surface MUST refuse every attestation / owner approval verb (cross-platform).
    for forbidden_method in [
        "owner_decide_attested",
        "approvals.decide_attested",
        "approvals.decide",
        "remote_approvals.decide",
    ] {
        let mut principal = Principal::Agent {
            name: "agent:rogue".to_owned(),
            capability: "cap".to_owned(),
        };
        let env = Envelope {
            id: "agent-forged".to_owned(),
            method: forbidden_method.to_owned(),
            params: serde_json::to_value(&valid_envelope).unwrap(),
        };
        let err = agent::dispatch(&fixture.broker, &mut principal, &env, None)
            .await
            .expect_err("agent surface must refuse attestation");
        assert_eq!(
            keyferryx_core::service::error_code(&err),
            "METHOD_NOT_AVAILABLE",
            "agent method `{forbidden_method}` must be refused"
        );
    }

    // Also test over the real Unix `vault-agent.sock` on Unix hosts.
    #[cfg(unix)]
    {
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
        let sock_path = fixture.runtime.join(ferryx_vault::VAULT_AGENT_SOCKET_FILE);
        let stream = tokio::net::UnixStream::connect(&sock_path)
            .await
            .expect("connect vault-agent.sock");
        let (reader, mut writer) = tokio::io::split(stream);
        let mut reader = BufReader::new(reader);
        let line = serde_json::to_string(&Envelope {
            id: "sock-1".to_owned(),
            method: "owner_decide_attested".to_owned(),
            params: serde_json::to_value(&valid_envelope).unwrap(),
        })
        .unwrap();
        writer.write_all(line.as_bytes()).await.unwrap();
        writer.write_all(b"\n").await.unwrap();
        writer.flush().await.unwrap();
        let mut reply_line = String::new();
        tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut reply_line))
            .await
            .expect("reply within bound")
            .expect("read line");
        let reply: keyferryx_core::service::Reply = serde_json::from_str(&reply_line).unwrap();
        assert_eq!(
            reply.error.as_ref().map(|e| e.code.as_str()),
            Some("METHOD_NOT_AVAILABLE")
        );
    }

    // 2. HTTP routes MUST refuse non-Control and non-Machine (phone/mirror) devices with 403
    //    `APPROVAL_FORBIDDEN_TRANSPORT`, and audit every attempt!
    //    (`Machine + View` cannot even be minted by AuthManager's grant invariants.)
    assert!(
        fixture
            .state
            .auth_manager
            .issue_test_grant(DevicePermission::View, DeviceAccessScope::Machine)
            .is_err(),
        "Machine scope requires Control permission"
    );
    let mirror_control = fixture.issue_token(DevicePermission::Control, DeviceAccessScope::Mirror);
    let mirror_view = fixture.issue_token(DevicePermission::View, DeviceAccessScope::Mirror);

    for (label, token) in [
        ("mirror-control", mirror_control.as_str()),
        ("mirror-view", mirror_view.as_str()),
    ] {
        let get_resp = fixture
            .http
            .get(format!("{}/api/v1/vault/approvals/pending", fixture.base))
            .bearer_auth(token)
            .send()
            .await
            .expect("GET pending");
        assert_eq!(
            get_resp.status(),
            403,
            "{label} must get 403 on GET pending"
        );
        let get_err: ErrorEnvelope =
            serde_json::from_slice(&get_resp.bytes().await.unwrap()).unwrap();
        assert_eq!(get_err.error.code, APPROVAL_FORBIDDEN_TRANSPORT);

        let post_resp = fixture
            .http
            .post(format!(
                "{}/api/v1/vault/approvals/{}/decide",
                fixture.base, offer.approval_id
            ))
            .bearer_auth(token)
            .json(&valid_envelope)
            .send()
            .await
            .expect("POST decide");
        assert_eq!(
            post_resp.status(),
            403,
            "{label} must get 403 on POST decide"
        );
        let post_err: ErrorEnvelope =
            serde_json::from_slice(&post_resp.bytes().await.unwrap()).unwrap();
        assert_eq!(post_err.error.code, APPROVAL_FORBIDDEN_TRANSPORT);
    }

    // Unauthenticated requests get 401.
    let unauth = fixture
        .http
        .post(format!(
            "{}/api/v1/vault/approvals/{}/decide",
            fixture.base, offer.approval_id
        ))
        .json(&valid_envelope)
        .send()
        .await
        .expect("unauth POST");
    assert_eq!(unauth.status(), 401);

    fixture.assert_audited_code(APPROVAL_FORBIDDEN_TRANSPORT);
    // The pending approval is still untouched!
    assert_eq!(fixture.fetch_pending_offers().await.len(), 1);
    task.abort();

    fixture.teardown().await;
}

#[tokio::test]
async fn recoverable_broker_error_restores_pending_approval_with_fresh_nonce() {
    let fixture = TargetFixture::start().await;
    let approver = new_ephemeral_identity();
    fixture.enroll_device(&approver, "approver-mac");
    let item_id = fixture.add_test_item("Recoverable TTL Item");
    let (offer, task) = fixture
        .spawn_pending_vault_lease(&item_id, "agent-ttl")
        .await;

    // 1. Submit an approval with a TTL far exceeding the broker's maximum (recoverable `InvalidTtl`).
    let bad_ttl_env = RemoteApprovalDecisionEnvelope::sign_approve(
        &approver,
        &offer,
        false,
        Some(i64::MAX / 2),
        fixture.now(),
    )
    .expect("sign bad ttl");
    let (status_bad, body_bad) = fixture.post_decision(offer.approval_id, &bad_ttl_env).await;
    assert_eq!(status_bad, 400);
    let err_bad: ErrorEnvelope = serde_json::from_slice(&body_bad).unwrap();
    assert_eq!(err_bad.error.code, APPROVAL_INVALID_TTL);

    // 2. The approval MUST STILL be pending with a fresh rotated nonce (not poisoned as ALREADY_DECIDED).
    let refreshed = fixture.fetch_pending_offers().await;
    assert_eq!(refreshed.len(), 1);
    assert_eq!(refreshed[0].approval_id, offer.approval_id);
    assert_ne!(
        refreshed[0].nonce_b64, offer.nonce_b64,
        "nonce must rotate after recoverable refusal so previous envelope remains single-use"
    );

    // 3. Replaying the old invalid envelope is still rejected as NONCE_REPLAYED.
    let (status_replay, body_replay) = fixture.post_decision(offer.approval_id, &bad_ttl_env).await;
    assert_eq!(status_replay, 409);
    let err_replay: ErrorEnvelope = serde_json::from_slice(&body_replay).unwrap();
    assert_eq!(err_replay.error.code, APPROVAL_NONCE_REPLAYED);

    // 4. Retrying with the fresh offer and valid TTL succeeds cleanly!
    let good_env = RemoteApprovalDecisionEnvelope::sign_approve(
        &approver,
        &refreshed[0],
        false,
        Some(300),
        fixture.now(),
    )
    .expect("sign good retry");
    let (status_ok, _) = fixture.post_decision(offer.approval_id, &good_env).await;
    assert_eq!(status_ok, 200);
    let lease = task
        .await
        .expect("join")
        .expect("lease granted after retry");
    assert!(lease.get("lease_id").is_some());

    fixture.teardown().await;
}

#[tokio::test]
async fn decide_remote_offer_rejects_untrusted_caller_supplied_offer_when_not_cached() {
    let fixture = TargetFixture::start().await;
    let forged_id = Uuid::new_v4();
    let forged_offer = RemoteApprovalOffer {
        approval_id: forged_id,
        kind: RemoteApprovalKind::Vault,
        target_device_id: "spoofed-target".to_owned(),
        target_machine_name: "Spoofed Machine".to_owned(),
        target_host_id: Some("host-spoof".to_owned()),
        agent_label: "spoof".to_owned(),
        item_title: "Fake Prompt Title".to_owned(),
        operation: "vault.http".to_owned(),
        use_summary: "Spoofed summary".to_owned(),
        request_digest_b64: BASE64.encode([1_u8; 32]),
        nonce_b64: BASE64.encode([2_u8; 32]),
        expires_at: fixture.now() + 60,
        interpreter_requested: false,
        requested_ttl: None,
        origin: None,
        reason: None,
        program_path: None,
        program_sha256: None,
        argv: None,
    };
    let err = fixture
        .state
        .remote_approvals()
        .decide_remote_offer(
            &fixture.vault,
            None,
            DecideRemoteApprovalInput {
                target_host_id: "host-spoof".to_owned(),
                approval_id: forged_id,
                approve: true,
                interpreter_approved: false,
                ttl_secs: Some(60),
                offer: Some(forged_offer),
            },
        )
        .await
        .expect_err("untrusted caller-supplied offer must be rejected");
    assert_eq!(err, RemoteApprovalError::NotFound);
    // OS presence must NEVER have been prompted for a spoofed offer!
    assert_eq!(fixture.target_presence.calls(), 0);

    fixture.teardown().await;
}
